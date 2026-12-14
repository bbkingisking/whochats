//! Rebuildable frontend storage. Never put credentials, drafts or send state here.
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
            Self::Conversations => ("conversations.sqlite3", HISTORY, 2),
            Self::Media => ("media.sqlite3", TOTAL - HISTORY, 1),
        }
    }
}

pub(crate) fn root() -> Option<PathBuf> {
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

// Select plaintext explicitly. A locked provider returns an error, never a
// plaintext key or permission to replace a file we cannot decrypt.
pub(crate) type KeyProvider<'a> = dyn Fn(&str) -> Result<[u8; 32]> + 'a;
pub(crate) type Protection<'a> = Option<&'a KeyProvider<'a>>;
pub(crate) const PLAINTEXT: Protection<'static> = None;

pub(crate) struct Database {
    pub conn: Connection,
    pub limit: u64,
    pub page_size: u64,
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
        protection: Protection<'_>,
        schema: &str,
    ) -> Result<Self> {
        ensure!(
            scope.len() == 64 && scope.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid cache scope"
        );
        let (name, limit, version) = kind.settings();
        let key = protection.map(|provider| provider(scope)).transpose()?;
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
        let path = dir.join(name);
        // A disposable cache with another schema version is rebuilt. A key
        // that cannot read the file fails the version query and never wipes.
        let mut wiped = false;
        let (mut conn, existing) = loop {
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&path) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let meta = fs::symlink_metadata(&path)?;
                    ensure!(meta.is_file(), "Invalid cache file");
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::{MetadataExt, PermissionsExt};
                        ensure!(meta.nlink() == 1, "Unexpected cache hard link");
                        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
                    }
                }
                Err(e) => return Err(e.into()),
            }
            let conn = Connection::open_with_flags(
                &path,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )?;
            conn.busy_timeout(Duration::from_millis(250))?;
            if let Some(key) = key {
                let encoded: String = key.iter().map(|b| format!("{b:02x}")).collect();
                conn.pragma_update(None, "key", format!("x'{encoded}'"))
                    .map_err(|_| anyhow::anyhow!("Cache key rejected"))?;
                conn.query_row("PRAGMA cipher_version", [], |row| row.get::<_, String>(0))
                    .context("SQLCipher unavailable")?;
            }
            let existing: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            if existing == 0 || existing == version {
                break (conn, existing);
            }
            ensure!(!wiped, "Unsupported cache version");
            drop(conn);
            log::info!(
                "cache schema changed kind={kind:?} from={existing} to={version}, rebuilding"
            );
            for suffix in ["", "-wal", "-shm"] {
                let file = dir.join(format!("{name}{suffix}"));
                match fs::remove_file(&file) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                    _ => {}
                }
            }
            wiped = true;
        };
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
        ensure!(actual <= pages, "Cache exceeds page budget");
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
        };
        log::debug!(
            "cache opened kind={kind:?} used_bytes={} limit_bytes={limit}",
            db.used()?
        );
        Ok(db)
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
