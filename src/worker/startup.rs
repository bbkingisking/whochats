use super::*;
use crate::state::CacheIdentity;
use std::path::Path;

/// Move the same journal and open database into the worker after the hub starts.
/// The preview is never used as the worker's authenticated view.
pub(super) struct Startup {
    pub local: ClientState,
    pub store: store::Store,
    pub restored: Option<store::Restored>,
    pub stale_avatars: Vec<ImageKey>,
    pub images: Arc<HashMap<ImageKey, ImageLoad>>,
}

impl Startup {
    pub fn load(state: &Path, root: Option<PathBuf>) -> anyhow::Result<Self> {
        Ok(Self {
            local: ClientState::load(state)?,
            store: store::Store::new(root),
            restored: None,
            stale_avatars: Vec::new(),
            images: Default::default(),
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
    pub fn preview(&mut self, directory: &Path) -> Option<Snapshot> {
        if !self.local.signed_out && self.local.account.is_some() {
            let identity = self
                .local
                .cache_identity
                .as_ref()
                .filter(|id| id.matches(directory))?;
            let namespace = identity.namespace.clone();
            self.restore(&namespace);
        }
        let view = Snapshot {
            local: self.local.clone(),
            ..Default::default()
        };
        Some(view.presentation(self.restored.as_ref()))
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
            self.local.own_username = None;
            anyhow::bail!("Backend identity changed during startup. Restart Whochats.");
        }
        let identity = CacheIdentity::read(directory, namespace);
        if self.local.cache_identity != identity {
            self.local.own_username = None;
        }
        self.local.cache_identity = identity;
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
    let mut preview = startup.preview(&paths.directory);
    let published = preview.is_some();
    let previous = startup.local.cache_identity.clone();
    let result = thread::scope(|scope| {
        // Only this scope owns the sender. UI snapshots hold weak handles,
        // so opening the hub closes the queue even if the UI is hidden.
        let mut requests = None;
        if let Some(mut view) = preview.take() {
            if view.cached_startup
                && let Some(root) = &paths.cache
            {
                let (sender, receiver) = mpsc::sync_channel(128);
                let sender = Arc::new(sender);
                view.startup_images = Some(Arc::downgrade(&sender));
                requests = Some(sender);
                let _ = tx.send(view.clone());
                let images = &mut startup.images;
                let stale = &mut startup.stale_avatars;
                scope.spawn(move || {
                    read_images(root, &mut view, receiver, tx, stale);
                    *images = view.sticker_images;
                });
            } else {
                let _ = tx.send(view);
            }
        }
        log::debug!(
            "Local launch ready (published={published}, cached={}, elapsed_us={})",
            startup.restored.is_some(),
            started.elapsed().as_micros()
        );
        let result = open();
        drop(requests);
        result
    })
    .and_then(|(settings, owner)| {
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

fn read_images(
    root: &Path,
    view: &mut Snapshot,
    rx: Receiver<ImageKey>,
    tx: &updates::Sender,
    stale: &mut Vec<ImageKey>,
) {
    let (Some(identity), Some(account)) = (&view.local.cache_identity, &view.local.account) else {
        return;
    };
    let namespace = identity.namespace.clone();
    let account = account.clone();
    let mut cache = stickers::MediaCache::default();
    while let Ok(first) = rx.recv() {
        let mut changed = false;
        for key in std::iter::once(first).chain(rx.try_iter()).take(8) {
            if key.account != account || view.sticker_images.contains_key(&key) {
                continue;
            }
            if let Some(hit) = cache.display_pixels(root, &namespace, &key) {
                if hit.stale {
                    stale.push(key.clone());
                }
                view.store_image(key, Ok(hit.pixels));
                changed = true;
            }
        }
        if changed && tx.send(view.clone()).is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fixture(root: &Path, namespace: &str) -> LocalPaths {
        let paths = LocalPaths {
            state: root.join("client.json"),
            directory: root.to_owned(),
            cache: Some(root.join("cache")),
        };
        fs::write(root.join("registry.sqlite"), []).unwrap();
        ClientState {
            account: Some("account".into()),
            cache_identity: CacheIdentity::read(root, namespace),
            own_username: Some("me".into()),
            selected: Some("thread".into()),
            ..Default::default()
        }
        .save(&paths.state)
        .unwrap();
        let mut store = store::Store::new(paths.cache.clone());
        let chats = vec![serde_json::from_value(serde_json::json!({"id":"thread"})).unwrap()];
        store.sync(namespace, "account", &[], &chats, "41").unwrap();
        paths
    }

    #[test]
    fn cached_view_arrives_before_blocked_hub_and_edits_survive_failure() {
        let root = tempfile::tempdir().unwrap();
        let paths = fixture(root.path(), "previous");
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
    fn visible_images_load_before_the_hub_and_survive_handoff() {
        use stickers::ImageTarget;
        let root = tempfile::tempdir().unwrap();
        let paths = fixture(root.path(), "test");
        let key = |target, animated| ImageKey {
            account: "account".into(),
            target,
            animated,
        };
        let images = [
            key(ImageTarget::Avatar("me".into()), false),
            key(ImageTarget::Avatar("peer".into()), false),
            key(ImageTarget::VideoThumbnail("video".into()), false),
            key(
                ImageTarget::ConversationSticker(stickers::StickerSource::Saved {
                    sticker_id: "one".into(),
                }),
                true,
            ),
        ];
        let mut cache = stickers::MediaCache::default();
        for key in &images {
            cache.seed_display_pixels(paths.cache.as_deref().unwrap(), key);
        }
        drop(cache);
        let (tx, updates) = updates::channel(8);
        let missing = key(ImageTarget::Avatar("missing".into()), false);
        let mut foreign = missing.clone();
        foreign.account = "another".into();
        let ready = initialize(
            Some(&paths),
            || {
                let preview = updates.try_recv().unwrap();
                assert_eq!(
                    preview.account.as_ref().unwrap().own_username.as_deref(),
                    Some("me")
                );
                for key in [&missing, &foreign].into_iter().chain(&images) {
                    assert!(preview.request_startup_image(key));
                }
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(async {
                    tokio::time::timeout(Duration::from_secs(5), async {
                        loop {
                            let view = updates.recv().await.unwrap();
                            if images
                                .iter()
                                .all(|key| view.sticker_images.contains_key(key))
                            {
                                break;
                            }
                        }
                    })
                    .await
                    .unwrap()
                });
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
        )
        .unwrap();
        assert_eq!(ready.startup.images.len(), images.len());
        for key in &images {
            let ImageLoad::Ready(image) = &ready.startup.images[key] else {
                panic!("missing cached image")
            };
            assert_eq!(image.frames.len(), if key.animated { 2 } else { 1 });
        }
        assert!(!ready.startup.images.contains_key(&missing));
        assert!(!ready.startup.images.contains_key(&foreign));
    }

    #[test]
    fn replaced_registry_never_previews_the_previous_store() {
        let root = tempfile::tempdir().unwrap();
        let paths = fixture(root.path(), "previous");
        let registry = root.path().join("registry.sqlite");
        fs::rename(&registry, root.path().join("old")).unwrap();
        fs::write(&registry, []).unwrap();
        let mut startup = Startup::load(&paths.state, paths.cache).unwrap();
        assert!(startup.preview(&paths.directory).is_none());
        assert!(startup.restored.is_none());
    }

    #[test]
    fn changed_server_id_aborts_before_replaying_any_cached_cursor() {
        let root = tempfile::tempdir().unwrap();
        let paths = fixture(root.path(), "previous");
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
