use super::Engine;
use crate::{cache, state::ClientState};
use anyhow::{Context, Result, ensure};
use std::{fs, path::Path};

fn remove_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => Ok(result?),
    }
}

fn check_profile(directory: &Path, account: &str) -> Result<()> {
    let accounts = directory.join("accounts");
    ensure!(
        fs::symlink_metadata(directory)?.is_dir() && fs::symlink_metadata(&accounts)?.is_dir(),
        "Invalid account storage"
    );
    let mut entries = fs::read_dir(accounts)?;
    let entry = entries.next().context("Missing account directory")??;
    ensure!(
        entry.file_name() == account && entry.file_type()?.is_dir() && entries.next().is_none(),
        "Cannot clear storage shared with another profile"
    );
    Ok(())
}

impl Engine {
    // Hub account removal only unregisters the profile. Whochats owns a
    // single-account store, so retire its registry and keys under the owner lock.
    pub(crate) fn erase_account(
        &mut self,
        state: &Path,
        local: &ClientState,
        account: &str,
    ) -> Result<()> {
        ensure!(
            local.account.as_deref() == Some(account) && local.signed_out,
            "Account changed during logout"
        );
        let page: crate::model::Page<crate::model::Account> = self.backend.accounts()?;
        ensure!(
            page.items.len() == 1
                && page.next_cursor.is_none()
                && page.items[0].id == account
                && !page.items[0].authenticated,
            "Expected one signed-out account"
        );
        check_profile(&self.directory, account)?;
        let scope = cache::profile(self.backend.cache_namespace(), account);
        self.stop_services()?;
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.directory.join("owner.lock"))?;
        lock.try_lock().context("Backend storage is busy")?;
        check_profile(&self.directory, account)?;
        #[cfg(not(test))]
        clear_frontend(
            &crate::paths::data_dir()?,
            cache::root().as_deref(),
            &scope,
            local,
        )?;
        #[cfg(test)]
        clear_frontend(state.parent().unwrap(), None, &scope, local)?;
        ClientState {
            signed_out: true,
            ..Default::default()
        }
        .save(state)?;
        fs::remove_dir_all(self.directory.join("accounts").join(account))?;
        for file in [
            "registry.sqlite-wal",
            "registry.sqlite-shm",
            "registry.sqlite-journal",
            "registry.sqlite",
            "storage-key",
            "cursor-key",
        ] {
            remove_file(&self.directory.join(file))?;
        }
        drop(lock);
        #[cfg(feature = "simulator")]
        if self.simulator_directory().is_some() {
            return self.restart_preview();
        }
        *self = Self::open(&self.directory)?;
        Ok(())
    }
}

fn clear_frontend(
    data: &Path,
    root: Option<&Path>,
    scope: &str,
    local: &ClientState,
) -> Result<()> {
    ensure!(
        scope.len() == 64 && scope.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid cache scope"
    );
    if let Some(root) = root {
        let path = root.join(scope);
        if path.try_exists()? {
            ensure!(
                fs::symlink_metadata(&path)?.is_dir(),
                "Invalid cache directory"
            );
            fs::remove_dir_all(path)?;
        }
    }
    remove_file(&data.join("cache-keys").join(scope))?;
    #[cfg(all(not(test), target_os = "linux", feature = "secret-service"))]
    match keyring::Entry::new("whochats", scope)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => {}
        Err(error) => return Err(error.into()),
    }
    remove_staged(local, &data.join("pasted-images"))
}

fn remove_staged(local: &ClientState, directory: &Path) -> Result<()> {
    for path in local
        .outbox
        .iter()
        .filter_map(|send| send.staged_image.as_deref())
    {
        if path.parent() == Some(directory)
            && path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("Screenshot-") && n.ends_with(".png"))
        {
            remove_file(path)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{PendingSend, SendContent};

    #[test]
    fn deletion_reopens_an_empty_hub_and_preserves_unrelated_files() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("backend");
        let state = temp.path().join("client.json");
        let mut engine = Engine::open(&root)?;
        let backend = engine.backend();
        backend.create_account("fixture")?;
        let mut local = ClientState {
            account: Some("fixture".into()),
            signed_out: true,
            ..Default::default()
        };
        local.drafts.insert("peer".into(), "private".into());
        local.save(&state)?;
        let settings = temp.path().join("settings.yaml");
        fs::write(&settings, "keep")?;
        let other = root.join("accounts/other");
        fs::create_dir(&other)?;
        assert!(engine.erase_account(&state, &local, "fixture").is_err());
        assert_eq!(ClientState::load(&state)?.drafts, local.drafts);
        fs::remove_dir(other)?;
        engine.erase_account(&state, &local, "fixture")?;
        assert!(!root.join("accounts/fixture").exists());
        assert_eq!(fs::read_to_string(settings)?, "keep");
        let clean = ClientState::load(&state)?;
        assert!(clean.signed_out && clean.account.is_none() && clean.drafts.is_empty());
        let next = engine.backend();
        let accounts: serde_json::Value = next.accounts()?;
        assert_eq!(accounts["items"], serde_json::json!([]));
        assert_ne!(backend.cache_namespace(), next.cache_namespace());
        next.create_account("fresh")?;
        Ok(())
    }

    #[test]
    fn cache_removal_is_scoped_to_the_hub_and_account() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("cache");
        let keys = temp.path().join("cache-keys");
        fs::create_dir(&keys)?;
        let scope = cache::profile("hub", "account");
        let other = cache::profile("other", "account");
        for id in [&scope, &other] {
            fs::create_dir_all(root.join(id))?;
            fs::write(root.join(id).join("media.sqlite3"), "cached")?;
            fs::write(keys.join(id), "secret")?;
        }
        clear_frontend(temp.path(), Some(&root), &scope, &ClientState::default())?;
        assert!(!root.join(scope.clone()).exists() && !keys.join(scope).exists());
        assert!(root.join(&other).is_dir() && keys.join(other).is_file());
        Ok(())
    }

    #[test]
    fn deletion_only_removes_owned_staging_files() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let images = temp.path().join("pasted-images");
        fs::create_dir(&images)?;
        let mut local = ClientState::default();
        for path in [
            images.join("Screenshot-abc.png"),
            temp.path().join("Screenshot-original.png"),
            images.join("other.png"),
        ] {
            fs::write(&path, "image")?;
            let mut send = PendingSend::new(
                "fixture",
                "peer",
                SendContent::Text { text: "".into() },
                "key".into(),
            );
            send.staged_image = Some(path);
            local.outbox.push(send);
        }
        remove_staged(&local, &images)?;
        assert!(!images.join("Screenshot-abc.png").exists());
        assert!(temp.path().join("Screenshot-original.png").exists());
        assert!(images.join("other.png").exists());
        Ok(())
    }
}
