use super::{Kind, plaintext_file, private_dir};
use anyhow::{Result, ensure};
use std::{fs, path::Path};
use zeroize::Zeroizing;

type Key = Zeroizing<[u8; 32]>;

fn generate(dir: &Path) -> Result<Key> {
    // A missing entry can also mean a different key store or a lost key.
    for kind in [Kind::Conversations, Kind::Media] {
        let path = dir.join(kind.settings().0);
        if path.try_exists()? {
            ensure!(
                fs::symlink_metadata(&path)?.is_file() && plaintext_file(&path),
                "Existing cache requires its original key"
            );
        }
    }
    let mut key = Key::default();
    getrandom::fill(&mut *key).map_err(|_| anyhow::anyhow!("Cache key generation failed"))?;
    Ok(key)
}

#[cfg(any(test, not(all(target_os = "linux", feature = "secret-service"))))]
fn master(dir: &Path, scope: &str) -> Result<Key> {
    use std::{
        io::{Read, Write},
        os::unix::fs::{MetadataExt, OpenOptionsExt},
    };
    #[cfg(test)]
    let keys = dir.parent().unwrap().join("test-keys");
    #[cfg(not(test))]
    let keys = crate::paths::data_dir()?.join("cache-keys");
    private_dir(&keys)?;
    let path = keys.join(scope);
    match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(mut file) => {
            let meta = file.metadata()?;
            ensure!(
                meta.is_file()
                    && meta.nlink() == 1
                    && meta.mode() & 0o777 == 0o600
                    && meta.len() == 32,
                "Invalid cache key file"
            );
            let mut key = Key::default();
            file.read_exact(&mut *key)?;
            Ok(key)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let key = generate(dir)?;
            let mut tmp = tempfile::NamedTempFile::new_in(&keys)?;
            tmp.write_all(&*key)?;
            tmp.as_file().sync_all()?;
            tmp.persist_noclobber(path)?;
            fs::File::open(keys)?.sync_all()?;
            Ok(key)
        }
        Err(e) => Err(e.into()),
    }
}

#[cfg(all(not(test), target_os = "linux", feature = "secret-service"))]
fn master(dir: &Path, scope: &str) -> Result<Key> {
    let entry = keyring::Entry::new("whochats", scope)?;
    match entry.get_secret() {
        Ok(bytes) => {
            let bytes = Zeroizing::new(bytes);
            ensure!(bytes.len() == 32, "Invalid cache key");
            let mut key = Key::default();
            key.copy_from_slice(&bytes);
            Ok(key)
        }
        Err(keyring::Error::NoEntry) => {
            let key = generate(dir)?;
            entry.set_secret(&*key)?;
            Ok(key)
        }
        Err(e) => Err(e.into()),
    }
}

pub(super) fn database(dir: &Path, scope: &str, kind: Kind) -> Result<Key> {
    let master = master(dir, scope)?;
    let mut key = Key::default();
    hkdf::Hkdf::<sha2::Sha256>::new(Some(scope.as_bytes()), &*master)
        .expand(kind.settings().0.as_bytes(), &mut *key)
        .expect("32-byte HKDF output");
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::{Database, PLAINTEXT, Protection, profile};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn upgrade_private_keys_and_recovery() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let scope = profile("store", "alice");
        let dir = root.join(&scope);
        let open = |kind, mode| {
            Database::open(root, &scope, kind, mode, "CREATE TABLE sample(value TEXT);")
        };
        for kind in [Kind::Conversations, Kind::Media] {
            open(kind, PLAINTEXT)?
                .conn
                .execute("INSERT INTO sample VALUES ('old')", [])?;
            let db = open(kind, Protection::Profile)?;
            assert_eq!(
                db.conn
                    .query_row("SELECT count(*) FROM sample", [], |row| row
                        .get::<_, i64>(0))?,
                0
            );
            db.conn.execute("INSERT INTO sample VALUES ('new')", [])?;
            assert!(!plaintext_file(&dir.join(kind.settings().0)));
        }
        let keys = root.join("test-keys");
        let path = keys.join(&scope);
        assert_eq!(keys.metadata()?.permissions().mode() & 0o777, 0o700);
        assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
        assert_ne!(
            *database(&dir, &scope, Kind::Media)?,
            *database(&dir, &scope, Kind::Conversations)?
        );
        let saved = keys.join("saved");
        fs::rename(&path, &saved)?;
        assert!(open(Kind::Conversations, Protection::Profile).is_err());
        assert!(!path.exists());
        fs::write(&path, [0; 32])?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        assert!(open(Kind::Media, Protection::Profile).is_err());
        fs::rename(saved, &path)?;
        for kind in [Kind::Conversations, Kind::Media] {
            let db = open(kind, Protection::Profile)?;
            assert_eq!(
                db.conn.query_row("SELECT value FROM sample", [], |row| row
                    .get::<_, String>(0))?,
                "new"
            );
        }
        Ok(())
    }
}
