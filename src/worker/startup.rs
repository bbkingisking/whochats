use super::*;
use crate::state::CacheIdentity;
use std::path::Path;

/// Move the same journal and open database into the worker after the hub starts.
/// The preview is never used as the worker's authenticated view.
pub(super) struct Startup {
    pub local: ClientState,
    pub store: store::Store,
    pub restored: Option<store::Restored>,
}

impl Startup {
    pub fn load(state: &Path, root: Option<PathBuf>) -> anyhow::Result<Self> {
        Ok(Self {
            local: ClientState::load(state)?,
            store: store::Store::new(root),
            restored: None,
        })
    }

    pub fn restore(&mut self, namespace: &str) {
        if !self.local.signed_out
            && let Some(id) = &self.local.account
        {
            self.restored = self
                .store
                .restore(namespace, id)
                .filter(|cache| !cache.chats.is_empty());
        }
    }

    /// Older journals need the hub's namespace once before they can take this path.
    pub fn publish(&mut self, directory: &Path, tx: &updates::Sender) -> bool {
        if !self.local.signed_out && self.local.account.is_some() {
            let Some(identity) = self
                .local
                .cache_identity
                .as_ref()
                .filter(|id| id.matches(directory))
            else {
                return false;
            };
            let namespace = identity.namespace.clone();
            self.restore(&namespace);
        }
        let view = Snapshot {
            local: self.local.clone(),
            ..Default::default()
        };
        let _ = tx.send(view.presentation(self.restored.as_ref()));
        true
    }

    pub fn verify(&mut self, directory: &Path, namespace: &str) -> anyhow::Result<()> {
        if self.restored.is_some()
            && self
                .local
                .cache_identity
                .as_ref()
                .is_none_or(|id| id.namespace != namespace)
        {
            self.local.cache_identity = None;
            anyhow::bail!("Backend identity changed during startup. Restart Whochats.");
        }
        self.local.cache_identity = CacheIdentity::read(directory, namespace);
        Ok(())
    }
}

pub(super) struct LocalPaths {
    pub directory: PathBuf,
    pub state: PathBuf,
    pub cache: Option<PathBuf>,
}

pub(super) struct Ready<G> {
    pub settings: Settings,
    pub owner: G,
    pub _lease: std::fs::File,
    pub startup: Startup,
    pub published: bool,
}

pub(super) fn initialize<G>(
    paths: Option<&LocalPaths>,
    open: impl FnOnce() -> anyhow::Result<(Settings, G)>,
    tx: &updates::Sender,
    inbox: &crate::drafts::Mailbox,
) -> anyhow::Result<Ready<G>> {
    let Some(paths) = paths else {
        // Temporary simulator workspaces only have a state path after creation.
        let (settings, owner) = open()?;
        return Ok(Ready {
            _lease: crate::state::lease(&settings.state_file)?,
            startup: Startup::load(&settings.state_file, crate::cache::root())?,
            settings,
            owner,
            published: false,
        });
    };
    let started = Instant::now();
    let lease = crate::state::lease(&paths.state)?;
    let mut startup = Startup::load(&paths.state, paths.cache.clone())?;
    let published = startup.publish(&paths.directory, tx);
    log::debug!(
        "Local launch ready (published={published}, cached={}, elapsed_us={})",
        startup.restored.is_some(),
        started.elapsed().as_micros()
    );

    let previous = startup.local.cache_identity.clone();
    let result = open().and_then(|(settings, owner)| {
        startup.verify(&paths.directory, settings.backend.cache_namespace())?;
        Ok((settings, owner))
    });
    // The user can type while the hub starts. Preserve those edits even if
    // opening the hub fails, and never retry a rejected cache identity.
    let edited = result.is_err() && inbox.drain_into(&mut startup.local)?;
    if edited || previous != startup.local.cache_identity {
        startup.local.save(&paths.state)?;
    }
    let (settings, owner) = result?;
    Ok(Ready {
        settings,
        owner,
        _lease: lease,
        startup,
        published,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fixture(root: &Path) -> LocalPaths {
        let paths = LocalPaths {
            state: root.join("client.json"),
            directory: root.to_owned(),
            cache: Some(root.join("cache")),
        };
        fs::write(root.join("registry.sqlite"), []).unwrap();
        ClientState {
            account: Some("account".into()),
            cache_identity: CacheIdentity::read(root, "previous"),
            selected: Some("thread".into()),
            ..Default::default()
        }
        .save(&paths.state)
        .unwrap();
        let mut store = store::Store::new(paths.cache.clone());
        let chats = vec![serde_json::from_value(serde_json::json!({"id":"thread"})).unwrap()];
        store
            .sync("previous", "account", &[], &chats, "41")
            .unwrap();
        paths
    }

    #[test]
    fn cached_view_arrives_before_blocked_hub_and_edits_survive_failure() {
        let root = tempfile::tempdir().unwrap();
        let paths = fixture(root.path());
        let (release, wait) = mpsc::channel();
        let (connection, session) = start_inner(
            Some(paths),
            move || {
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
                anyhow::bail!("hub failed")
            },
            |_: &mut ()| None,
        )
        .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let preview = runtime.block_on(connection.updates.recv()).unwrap();
        assert!(preview.cached_startup);
        assert_eq!(preview.chats[0].id, "thread");
        assert!(!preview.account.unwrap().authenticated);
        connection
            .drafts
            .push(crate::drafts::Update::Text {
                thread: "thread".into(),
                text: "while opening".into(),
            })
            .unwrap();
        release.send(()).unwrap();
        let failure = runtime.block_on(connection.updates.recv()).unwrap();
        assert!(failure.error.unwrap().contains("hub failed"));
        drop(session);
        let local = ClientState::load(&root.path().join("client.json")).unwrap();
        assert_eq!(local.drafts["thread"], "while opening");
    }

    #[test]
    fn replaced_registry_never_previews_the_previous_store() {
        let root = tempfile::tempdir().unwrap();
        let paths = fixture(root.path());
        let registry = root.path().join("registry.sqlite");
        fs::rename(&registry, root.path().join("old")).unwrap();
        fs::write(&registry, []).unwrap();
        let mut startup = Startup::load(&paths.state, paths.cache).unwrap();
        let (tx, updates) = updates::channel(8);
        assert!(!startup.publish(&paths.directory, &tx));
        assert!(updates.try_recv().is_err());
        assert!(startup.restored.is_none());
    }

    #[test]
    fn changed_server_id_aborts_before_replaying_any_cached_cursor() {
        let root = tempfile::tempdir().unwrap();
        let paths = fixture(root.path());
        let (tx, _updates) = updates::channel(8);
        let result = initialize(
            Some(&paths),
            || {
                Ok((
                    Settings {
                        backend: Backend::stub(|_, _| unreachable!()),
                        state_file: paths.state.clone(),
                    },
                    (),
                ))
            },
            &tx,
            &Default::default(),
        );
        assert!(result.is_err());
        assert!(
            ClientState::load(&paths.state)
                .unwrap()
                .cache_identity
                .is_none()
        );
    }
}
