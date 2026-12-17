//! Rebuildable frontend storage. Never put credentials, drafts or send state here.
mod keys;
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

const MIB: u64 = 1024 * 1024;
const TOTAL: u64 = 500 * MIB;
const HISTORY: u64 = 64 * MIB;

#[derive(Clone, Copy, Debug)]
pub(crate) enum Kind {
    Conversations,
    Media,
}
impl Kind {
    fn settings(self) -> (&'static str, u64, i64) {
        match self {
            Self::Conversations => ("conversations.sqlite3", HISTORY, 3),
            Self::Media => ("media.sqlite3", TOTAL - HISTORY, 1),
        }
    }
}

pub(crate) fn root() -> Option<PathBuf> {
    // Tests that need a cache pass their own temporary root; nothing else
    // may read or write the user's real cache.
    if cfg!(test) {
        return None;
    }
    let absolute = |key| {
        std::env::var_os(key)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    absolute("XDG_CACHE_HOME")
        .or_else(|| absolute("HOME").map(|home| home.join(".cache")))
        .map(|p| p.join("whochats"))
}

pub(crate) fn profile(store: &str, account: &str) -> String {
    let mut digest = Sha256::new();
    digest.update((store.len() as u64).to_le_bytes());
    digest.update(store);
    digest.update(account);
    format!("{:x}", digest.finalize())
}

#[derive(Clone, Copy)]
pub(crate) enum Protection {
    Profile,
    #[cfg(test)]
    Test(Option<fn(&str) -> Result<[u8; 32]>>),
}
#[cfg(test)]
pub(crate) const PLAINTEXT: Protection = Protection::Test(None);

pub(crate) struct Database {
    pub conn: Connection,
    pub limit: u64,
    pub page_size: u64,
    path: PathBuf,
}

#[derive(Debug, thiserror::Error)]
#[error("cache needs rebuilding ({0})")]
struct Rebuild(&'static str);

fn sqlite_code(error: &anyhow::Error) -> Option<rusqlite::ErrorCode> {
    error
        .chain()
        .find_map(|e| match e.downcast_ref::<rusqlite::Error>()? {
            rusqlite::Error::SqliteFailure(failure, _) => Some(failure.code),
            _ => None,
        })
}

/// Storage damage seen on an open database whose key already worked.
pub(crate) fn damaged(error: &anyhow::Error) -> bool {
    matches!(
        sqlite_code(error),
        Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase)
    )
}

fn rebuildable(error: &anyhow::Error, plaintext: bool) -> bool {
    error.downcast_ref::<Rebuild>().is_some()
        || match sqlite_code(error) {
            Some(rusqlite::ErrorCode::DatabaseCorrupt) => true,
            Some(rusqlite::ErrorCode::NotADatabase) => plaintext,
            _ => false,
        }
}

fn plaintext_file(path: &Path) -> bool {
    use std::io::Read;
    let mut header = [0; 16];
    if !fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) {
        return false;
    }
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    match file.read(&mut header) {
        Ok(0) => true,
        Ok(16) => &header == b"SQLite format 3\0",
        _ => false,
    }
}

fn reason(error: &anyhow::Error) -> &'static str {
    match error.downcast_ref::<Rebuild>() {
        Some(Rebuild(reason)) => reason,
        None => "damaged",
    }
}

/// Journals first: a crash mid-removal must not leave an old WAL to be
/// replayed into a new, empty database.
fn remove(path: &Path) -> Result<()> {
    let name = path
        .file_name()
        .context("Invalid cache path")?
        .to_string_lossy();
    for suffix in ["-wal", "-shm", ""] {
        match fs::remove_file(path.with_file_name(format!("{name}{suffix}"))) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    Ok(())
}

fn private_dir(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    ensure!(
        fs::symlink_metadata(path)?.is_dir(),
        "Invalid cache directory"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

impl Database {
    pub fn open(
        root: &Path,
        scope: &str,
        kind: Kind,
        protection: Protection,
        schema: &str,
    ) -> Result<Self> {
        ensure!(
            scope.len() == 64 && scope.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid cache scope"
        );
        let (name, limit, version) = kind.settings();

        // The two media workers may race to create the very first WAL.
        // Serialize opening only, never ordinary queries or backend work.
        static OPEN: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _opening = OPEN.lock().unwrap_or_else(|e| e.into_inner());
        private_dir(root)?;
        // NOFOLLOW rejects symlinks anywhere in the path, including the
        // user's own (/var on macOS, a dotfile-managed ~/.cache). Trust the
        // root's ancestry; the profile directory and files stay link-free.
        let dir = fs::canonicalize(root)?.join(scope);
        private_dir(&dir)?;
        let lock = fs::File::open(&dir)?;
        lock.lock()?;
        let key = match protection {
            Protection::Profile => Some(keys::database(&dir, scope, kind)?),
            #[cfg(test)]
            Protection::Test(provider) => provider
                .map(|f| f(scope).map(zeroize::Zeroizing::new))
                .transpose()?,
        };
        let path = dir.join(name);
        // A disposable copy that is damaged, over budget or from another
        // schema is rebuilt once. NOTADB is also what a missing or wrong key
        // reports, so it counts as damage only for a file
        // that is empty or still carries SQLite's plaintext header. A file
        // that may be encrypted is never wiped without a working key.
        let attempt = || Self::attempt(&path, kind, key.as_deref(), limit, version, schema);
        match attempt() {
            Err(error) if rebuildable(&error, plaintext_file(&path)) => {
                log::info!("cache rebuilding kind={kind:?} reason={}", reason(&error));
                remove(&path)?;
                attempt()
            }
            result => result,
        }
    }

    fn attempt(
        path: &Path,
        kind: Kind,
        key: Option<&[u8; 32]>,
        limit: u64,
        version: i64,
        schema: &str,
    ) -> Result<Self> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(path) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let meta = fs::symlink_metadata(path)?;
                ensure!(meta.is_file(), "Invalid cache file");
                #[cfg(unix)]
                {
                    use std::os::unix::fs::{MetadataExt, PermissionsExt};
                    ensure!(meta.nlink() == 1, "Unexpected cache hard link");
                    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
                }
            }
            Err(e) => return Err(e.into()),
        }
        let mut conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        conn.busy_timeout(Duration::from_millis(250))?;
        if let Some(key) = key {
            use std::fmt::Write;
            let mut encoded = zeroize::Zeroizing::new(String::with_capacity(67));
            encoded.push_str("x'");
            for byte in key {
                write!(&mut *encoded, "{byte:02x}")?;
            }
            encoded.push('\'');
            conn.pragma_update(None, "key", encoded.as_str())
                .map_err(|_| anyhow::anyhow!("Cache key rejected"))?;
            conn.query_row("PRAGMA cipher_version", [], |row| row.get::<_, String>(0))
                .context("SQLCipher unavailable")?;
        }
        let existing: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if existing != 0 && existing != version {
            return Err(Rebuild("schema").into());
        }
        if existing == 0 {
            conn.execute_batch("PRAGMA auto_vacuum=INCREMENTAL;")?;
        }
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;
            PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;
            PRAGMA wal_autocheckpoint=256; PRAGMA journal_size_limit=1048576;",
        )?;
        // SQLCipher reports cipher_page_size as text, SQLite returns an integer.
        let page_size: u64 = if key.is_some() {
            conn.query_row("PRAGMA cipher_page_size", [], |r| r.get::<_, String>(0))?
                .parse()?
        } else {
            conn.query_row("PRAGMA page_size", [], |r| r.get(0))?
        };
        ensure!(
            page_size.is_power_of_two() && (512..=65536).contains(&page_size),
            "Invalid SQLite page size"
        );
        let pages = limit / page_size;
        let actual: u64 =
            conn.query_row(&format!("PRAGMA max_page_count={pages}"), [], |r| r.get(0))?;
        if actual > pages {
            return Err(Rebuild("over budget").into());
        }
        if existing == 0 {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(schema)?;
            tx.pragma_update(None, "user_version", version)?;
            tx.commit()?;
        }
        let db = Self {
            conn,
            limit,
            page_size,
            path: path.to_owned(),
        };
        log::debug!(
            "cache opened kind={kind:?} used_bytes={} limit_bytes={limit}",
            db.used()?
        );
        Ok(db)
    }

    /// Close and delete a copy found damaged while in use. The next open
    /// starts empty instead of failing on the same pages every launch.
    pub fn discard(self) {
        let Self { conn, path, .. } = self;
        drop(conn);
        if remove(&path).is_err() {
            log::warn!("Could not remove damaged cache");
        }
    }
    pub fn used(&self) -> Result<u64> {
        Self::usage(&self.conn, self.page_size)
    }

    pub fn usage(conn: &Connection, page_size: u64) -> Result<u64> {
        Ok(conn.query_row(
            "SELECT (page_count-freelist_count)*?1 FROM pragma_page_count,pragma_freelist_count",
            params![page_size],
            |r| r.get(0),
        )?)
    }
}
