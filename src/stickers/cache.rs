use crate::cache::{self, Database, Kind, Protection};
use anyhow::{Result, ensure};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::path::Path;

// Index fixed-size digests only. UNIQUE(bytes) builds a second copy of every
// payload in the index. References and payloads share one eviction boundary.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS objects(
    id INTEGER PRIMARY KEY, digest BLOB NOT NULL UNIQUE, bytes BLOB NOT NULL,
    touched INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS oldest ON objects(touched);
CREATE TABLE IF NOT EXISTS refs(
    key BLOB PRIMARY KEY, object INTEGER NOT NULL REFERENCES objects(id) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS aliases ON refs(object);";

/// The flag records storage damage seen by any query; the owner then
/// discards the file and reopens an empty copy.
pub(super) struct Cache(Database, std::cell::Cell<bool>);

#[derive(Default)]
pub(crate) struct Local {
    current: Option<(String, Option<Cache>)>,
}

impl Local {
    pub(super) fn for_request(
        &mut self,
        backend: &crate::backend::Backend,
        account: &str,
    ) -> Option<&mut Cache> {
        self.for_profile(
            cache::root().as_deref()?,
            backend.cache_namespace(),
            account,
        )
    }

    pub(super) fn for_profile(
        &mut self,
        root: &Path,
        namespace: &str,
        account: &str,
    ) -> Option<&mut Cache> {
        let scope = cache::profile(namespace, account);
        if let Some((_, slot)) = &mut self.current
            && slot.as_ref().is_some_and(|c| c.1.get())
        {
            log::warn!("Media cache damaged, rebuilding");
            slot.take().unwrap().0.discard();
            self.current = None;
        }
        if self.current.as_ref().is_none_or(|(id, _)| id != &scope) {
            let opened = Cache::profile(root, &scope, Protection::Profile)
                .map_err(|_| log::warn!("Media cache unavailable"))
                .ok();
            self.current = Some((scope, opened));
        }
        self.current.as_mut()?.1.as_mut()
    }
}

impl Cache {
    #[cfg(test)]
    pub(super) fn used(&self) -> u64 {
        self.0.used().unwrap()
    }
    #[cfg(test)]
    pub(super) fn make_read_only(&self) {
        self.0.conn.execute_batch("PRAGMA query_only=ON;").unwrap();
    }
    fn profile(root: &Path, scope: &str, protection: Protection) -> Result<Self> {
        Ok(Self(
            Database::open(root, scope, Kind::Media, protection, SCHEMA)?,
            Default::default(),
        ))
    }
    #[cfg(test)]
    pub(super) fn open(root: &Path) -> Result<Self> {
        Self::profile(root, &cache::profile("test", "fixture"), cache::PLAINTEXT)
    }
    pub(super) fn read(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let Some((bytes, digest)) = self.object(key, self.0.limit)? else {
            return Ok(None);
        };
        Ok((digest == <[u8; 32]>::from(Sha256::digest(&bytes))).then_some(bytes))
    }

    // Filter oversized records in SQLite, before allocating the Rust buffer.
    // Display records carry a fast checksum and can reuse the stored digest.
    pub(super) fn object(&self, key: &str, max_bytes: u64) -> Result<Option<(Vec<u8>, [u8; 32])>> {
        self.watch(self.lookup(key, max_bytes))
    }
    pub(super) fn write(&mut self, key: &str, bytes: &[u8]) -> Result<[u8; 32]> {
        let result = self.store(key, bytes);
        self.watch(result)
    }
    fn watch<T>(&self, result: Result<T>) -> Result<T> {
        if let Err(error) = &result
            && cache::damaged(error)
        {
            self.1.set(true);
        }
        result
    }

    fn lookup(&self, key: &str, max_bytes: u64) -> Result<Option<(Vec<u8>, [u8; 32])>> {
        let hash: [u8; 32] = Sha256::digest(key).into();
        let mut stmt = self.0.conn.prepare_cached(
            "SELECT id,bytes,digest,touched < unixepoch()-300
             FROM objects JOIN refs ON object=id WHERE key=?1 AND length(bytes)<=?2",
        )?;
        let found = stmt
            .query_row(params![hash, max_bytes], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Vec<u8>>(1)?,
                    r.get::<_, [u8; 32]>(2)?,
                    r.get::<_, bool>(3)?,
                ))
            })
            .optional()?;
        let Some((id, bytes, digest, stale)) = found else {
            return Ok(None);
        };
        if stale {
            let _ = self.0.conn.execute(
                "UPDATE objects SET touched=unixepoch() WHERE id=?1 AND digest=?2",
                params![id, digest],
            );
        }
        Ok(Some((bytes, digest)))
    }
    fn store(&mut self, key: &str, bytes: &[u8]) -> Result<[u8; 32]> {
        let hash: [u8; 32] = Sha256::digest(key).into();
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        let db = &mut self.0;
        let reserve = bytes.len() as u64 + db.page_size * 8;
        ensure!(reserve < db.limit, "Oversized cache entry");
        let tx = db
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let used = || Database::usage(&tx, db.page_size);
        let mut removed = 0;
        if used()? + reserve > db.limit {
            while used()? + reserve > db.limit * 85 / 100 {
                let n = tx.execute(
                    "DELETE FROM objects WHERE id IN
                     (SELECT id FROM objects ORDER BY touched,id LIMIT 16)",
                    [],
                )?;
                if n == 0 {
                    break;
                }
                removed += n;
            }
        }
        let old: Option<i64> = tx
            .query_row("SELECT object FROM refs WHERE key=?1", [hash], |r| r.get(0))
            .optional()?;
        tx.execute(
            "INSERT INTO objects(digest,bytes,touched) VALUES(?1,?2,unixepoch())
            ON CONFLICT(digest) DO UPDATE SET touched=unixepoch(),bytes=excluded.bytes",
            params![digest, bytes],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO refs(key,object) SELECT ?1,id FROM objects WHERE digest=?2",
            params![hash, digest],
        )?;
        if let Some(old) = old {
            tx.execute(
                "DELETE FROM objects WHERE id=?1
                 AND NOT EXISTS(SELECT 1 FROM refs WHERE object=?1)",
                [old],
            )?;
        }
        tx.commit()?;
        if removed > 0 {
            let _ = db.conn.execute_batch("PRAGMA incremental_vacuum(256);");
            log::debug!(
                "media cache eviction objects={removed} used_bytes={}",
                db.used()?
            );
        }
        Ok(digest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    #[test]
    fn scoped_references_deduplicate_rebind_and_survive_reopen() {
        let dir = tempdir().unwrap();
        let first = cache::profile("store", "a");
        let open = |scope: &str| Cache::profile(dir.path(), scope, cache::PLAINTEXT).unwrap();
        let mut c = open(&first);
        let bytes = vec![42u8; 256 * 1024];
        c.write("a", &bytes).unwrap();
        c.write("alias", &bytes).unwrap();
        assert!(c.0.used().unwrap() < 350 * 1024);
        c.write("a", b"new").unwrap();
        drop(c);
        let mut c = open(&first);
        assert_eq!(c.read("a").unwrap().unwrap(), b"new");
        assert_eq!(c.read("alias").unwrap().unwrap(), bytes);
        c.write("alias", b"new").unwrap();
        assert_eq!(
            c.0.conn
                .query_row("SELECT count(*) FROM objects", [], |row| row
                    .get::<_, usize>(0))
                .unwrap(),
            1
        );
        for scope in [cache::profile("store", "b"), cache::profile("other", "a")] {
            assert!(open(&scope).read("a").unwrap().is_none());
        }
    }

    #[test]
    fn encrypted_database_survives_wrong_locked_and_missing_key() {
        let dir = tempdir().unwrap();
        let scope = cache::profile("store", "alice");
        let open = |mode: Protection| Cache::profile(dir.path(), &scope, mode);
        let mode = Protection::Test(Some(|_| Ok([23; 32])));
        let mut db = open(mode).unwrap();
        db.write("route", b"private payload").unwrap();
        drop(db);
        let file = dir.path().join(&scope).join("media.sqlite3");
        assert!(
            !std::fs::read(&file)
                .unwrap()
                .starts_with(b"SQLite format 3")
        );
        assert!(open(Protection::Test(Some(|_| anyhow::bail!("locked")))).is_err());
        assert!(open(Protection::Test(Some(|_| Ok([1; 32])))).is_err());
        assert!(open(cache::PLAINTEXT).is_err());
        assert_eq!(
            open(mode).unwrap().read("route").unwrap().unwrap(),
            b"private payload"
        );
    }

    #[test]
    fn damaged_plaintext_rebuilds_but_a_possibly_encrypted_file_is_never_wiped() {
        let dir = tempdir().unwrap();
        let scope = cache::profile("store", "a");
        let file = dir.path().join(&scope).join("media.sqlite3");
        let open = || Cache::profile(dir.path(), &scope, cache::PLAINTEXT);
        open().unwrap().write("k", b"v").unwrap();
        // Damaged plaintext: SQLite's header survives, the rest does not.
        let mut bytes = b"SQLite format 3\0".to_vec();
        bytes.resize(8192, 0xA5);
        std::fs::write(&file, &bytes).unwrap();
        std::fs::write(file.with_extension("sqlite3-wal"), b"stale journal").unwrap();
        let mut rebuilt = open().unwrap();
        assert!(rebuilt.read("k").unwrap().is_none());
        rebuilt.write("k", b"fresh").unwrap();
        assert_eq!(rebuilt.read("k").unwrap().unwrap(), b"fresh");
        drop(rebuilt);
        // No plaintext header: possibly another build's encrypted copy.
        std::fs::write(&file, vec![0x5A; 8192]).unwrap();
        assert!(open().is_err());
        assert_eq!(std::fs::read(&file).unwrap(), vec![0x5A; 8192]);
    }

    #[test]
    fn evict_cold_objects_with_all_aliases_but_keep_recent_reads() {
        let dir = tempdir().unwrap();
        let mut c = Cache::open(dir.path()).unwrap();
        for n in 0..40u8 {
            c.write(&n.to_string(), &vec![n; 8192]).unwrap();
        }
        c.write("alias", &vec![1; 8192]).unwrap();
        c.0.conn
            .execute("UPDATE objects SET touched=0", [])
            .unwrap();
        assert!(c.read("0").unwrap().is_some());
        c.0.limit = c.0.used().unwrap() + c.0.page_size * 8;
        c.write("trigger", &[4; 8192]).unwrap();
        assert!(c.read("0").unwrap().is_some());
        assert!(c.read("alias").unwrap().is_none());
        assert!(c.read("1").unwrap().is_none());
        assert!(c.0.used().unwrap() < c.0.limit * 85 / 100);
        assert!(c.write("too big", &vec![0; c.0.limit as usize]).is_err());
        assert!(c.read("trigger").unwrap().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn private_files_and_independent_databases() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let dir = tempdir().unwrap();
        let scope = cache::profile("store", "a");
        let open = || Cache::profile(dir.path(), &scope, cache::PLAINTEXT);
        let db = open().unwrap();
        let path = dir.path().join(&scope);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o700
        );
        for file in fs::read_dir(&path).unwrap() {
            assert_eq!(
                file.unwrap().metadata().unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let history = Database::open(
            dir.path(),
            &scope,
            Kind::Conversations,
            cache::PLAINTEXT,
            "CREATE TABLE test(id INTEGER)",
        )
        .unwrap();
        assert_eq!(history.limit + db.0.limit, 500 * 1024 * 1024);
        let mut db = db;
        db.write("kept until rebuild", b"x").unwrap();
        db.0.conn.pragma_update(None, "user_version", 999).unwrap();
        drop(db);
        // Another schema version is rebuilt empty rather than disabling the cache.
        let db = open().unwrap();
        assert!(db.read("kept until rebuild").unwrap().is_none());
        history
            .conn
            .execute("INSERT INTO test VALUES(1)", [])
            .unwrap();
    }
}
