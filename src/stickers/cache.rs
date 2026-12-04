use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use std::path::{Path, PathBuf};

pub(super) fn default_path() -> Option<PathBuf> {
    let root = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|path| path.join(".cache"))
        })?;
    Some(root.join("whochats/images-v1.sqlite3"))
}

// Store compressed originals once, independently of picker size, animation,
// message identity, or account. References remain scoped to their account.
// This is disposable cache data: failures must never prevent displaying media.
pub(super) struct Cache(Connection);
impl Cache {
    pub(super) fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(path)?;
        let connection = Connection::open(path)?;
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        connection.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS images (id INTEGER PRIMARY KEY, bytes BLOB NOT NULL UNIQUE);
             CREATE TABLE IF NOT EXISTS refs (key TEXT PRIMARY KEY, image INTEGER NOT NULL REFERENCES images(id));",
        )?;
        Ok(Self(connection))
    }

    pub(super) fn read(&self, key: &str) -> Result<Option<Vec<u8>>> {
        Ok(self
            .0
            .query_row(
                "SELECT bytes FROM images JOIN refs ON images.id = refs.image WHERE refs.key = ?1",
                [key],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub(super) fn write(&mut self, key: &str, bytes: &[u8]) -> Result<()> {
        let tx = self.0.transaction()?;
        tx.execute("INSERT OR IGNORE INTO images(bytes) VALUES (?1)", [bytes])?;
        tx.execute(
            "INSERT OR REPLACE INTO refs(key, image) SELECT ?1, id FROM images WHERE bytes = ?2",
            params![key, bytes],
        )?;
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persists_and_deduplicates_across_identities() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache/images.sqlite3");
        let mut cache = Cache::open(&path).unwrap();
        cache.write("picker", b"original").unwrap();
        cache.write("message", b"original").unwrap();
        assert_eq!(
            cache
                .0
                .query_row("SELECT count(*) FROM images", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
        drop(cache);
        let cache = Cache::open(&path).unwrap();
        assert_eq!(cache.read("message").unwrap().unwrap(), b"original");
        assert!(cache.read("other account").unwrap().is_none());
    }
}
