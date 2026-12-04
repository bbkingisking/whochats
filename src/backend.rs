//! Synchronous worker-facing adapter to the embedded asynchronous WeChat core.
use crate::{state::SendContent, stickers::StickerSource};
use anyhow::{Context, Result, ensure};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::runtime::{Handle, Runtime};
use wechat_core::{CatalogQuery, Core, StickerId, StickerPackId};

#[cfg(feature = "simulator")]
#[path = "simulator.rs"]
mod simulator;

pub fn has_code(error: &anyhow::Error, code: &str) -> bool {
    error.chain().any(|cause| cause.to_string() == code)
}

/// The application owns the runtime until all UI workers have stopped.
pub struct Engine {
    runtime: Runtime,
    backend: Backend,
    #[cfg(feature = "simulator")]
    _simulator_lease: Option<std::fs::File>,
    #[cfg(feature = "simulator")]
    preview: Option<simulator::Session>,
}
#[derive(Clone)]
pub struct Backend {
    #[cfg(test)]
    stub: Option<Arc<TestStub>>,
    core: Arc<Core>,
    runtime: Handle,
}
impl Engine {
    pub fn open(path: &Path) -> Result<Self> {
        Self::start(|| Core::new(Arc::new(wechat_store::Store::open(path)?), None))
    }

    /// Connect the embedded core to an externally managed synthetic upstream.
    /// The workspace owns both the marked backend store and the frontend journal.
    #[cfg(feature = "simulator")]
    pub fn open_simulator(
        directory: &Path,
        address: std::net::SocketAddr,
        token_file: &Path,
    ) -> Result<Self> {
        use wechat_simulator::{adapter::SimulatorUpstream, workspace};
        let token =
            std::fs::read_to_string(token_file).context("Could not read simulator token file")?;
        let upstream = Arc::new(SimulatorUpstream::new(address, token.trim().to_owned())?);
        let root = workspace::prepare(directory)?;
        let lease = workspace::lease(&root, "hub")?;
        let path = workspace::hub_directory(&root)?;
        let mut engine = Self::start(|| {
            let core =
                Core::with_upstream(Arc::new(wechat_store::Store::open(&path)?), None, upstream)?;
            // Synthetic profiles use the simulator's fixture encryption key.
            core.configure_profile_format_key(&[9; 16])?;
            Ok(core)
        })?;
        engine._simulator_lease = Some(lease);
        Ok(engine)
    }

    fn start(create: impl FnOnce() -> Result<Arc<Core>>) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("whochats-core")
            .build()?;
        let core = {
            let _entered = runtime.enter();
            create()?
        };
        {
            let _entered = runtime.enter();
            if let Err(error) = core.start_workers() {
                runtime.block_on(core.shutdown_gracefully());
                return Err(error);
            }
        }
        let backend = Backend {
            #[cfg(test)]
            stub: None,
            core,
            runtime: runtime.handle().clone(),
        };
        Ok(Self {
            runtime,
            backend,
            #[cfg(feature = "simulator")]
            _simulator_lease: None,
            #[cfg(feature = "simulator")]
            preview: None,
        })
    }
    pub fn backend(&self) -> Backend {
        self.backend.clone()
    }
}
impl Drop for Engine {
    fn drop(&mut self) {
        self.runtime
            .block_on(self.backend.core.shutdown_gracefully());
    }
}
pub fn default_data_dir() -> Result<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME").context("HOME is required")?);
    let legacy = home.join(".local/share/io.github.thisnick.agent-wechat/hub");
    Ok(if legacy.join("registry.sqlite").is_file() {
        legacy
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share"))
            .join("whochats/backend")
    })
}
fn convert<T: DeserializeOwned>(value: impl serde::Serialize) -> Result<T> {
    Ok(serde_json::from_value(serde_json::to_value(value)?)?)
}
#[cfg(test)]
type TestStub = dyn Fn(&str, Value) -> Result<Value> + Send + Sync;
macro_rules! test_reply {
    ($self:ident, $name:literal, $args:expr) => {
        #[cfg(test)]
        if let Some(stub) = &$self.stub {
            return convert(stub($name, $args)?);
        }
    };
}
impl Backend {
    #[cfg(test)]
    pub(crate) fn stub(
        handler: impl Fn(&str, Value) -> Result<Value> + Send + Sync + 'static,
    ) -> Self {
        static ENGINE: std::sync::OnceLock<Engine> = std::sync::OnceLock::new();
        let engine = ENGINE.get_or_init(|| {
            let path = std::env::temp_dir().join(format!("whochats-stub-{}", uuid::Uuid::new_v4()));
            Engine::open(&path).unwrap()
        });
        let mut backend = engine.backend();
        backend.stub = Some(Arc::new(handler));
        backend
    }
    fn active(&self) -> Result<()> {
        ensure!(
            !self
                .core
                .stopping
                .load(std::sync::atomic::Ordering::Acquire),
            "Backend is shutting down"
        );
        Ok(())
    }
    fn run<T>(&self, future: impl Future<Output = Result<T>>) -> Result<T> {
        self.active()?;
        self.runtime.block_on(future)
    }
    pub fn accounts<T: DeserializeOwned>(&self) -> Result<T> {
        test_reply!(self, "accounts", json!({}));
        self.active()?;
        let _entered = self.runtime.enter();
        let items = self
            .core
            .store
            .accounts()?
            .iter()
            .map(|a| self.core.account_status(&a.id))
            .collect::<Result<Vec<_>>>()?;
        convert(json!({"items":items}))
    }
    pub fn create_account(&self, id: &str) -> Result<()> {
        test_reply!(self, "create_account", json!({"id":id}));
        self.active()?;
        let _entered = self.runtime.enter();
        self.core.create_account(id)?;
        Ok(())
    }
    pub fn catalog<T: DeserializeOwned>(
        &self,
        account: &str,
        kind: &'static str,
        subject: Option<&str>,
        query: CatalogQuery,
    ) -> Result<T> {
        test_reply!(
            self,
            "catalog",
            json!({"account":account,"kind":kind,"subject":subject,"limit":query.limit,"cursor":query.cursor})
        );
        let a = account.to_owned();
        let subject = subject.map(str::to_owned);
        convert(self.run(self.core.read(account, move |core| {
            core.catalog_page(&a, kind, subject.as_deref(), &query)
        }))?)
    }
    pub fn message<T: DeserializeOwned>(&self, account: &str, id: &str) -> Result<T> {
        test_reply!(self, "message", json!({"account":account,"id":id}));
        let a = account.to_owned();
        let id = id.to_owned();
        convert(self.run(self.core.read(account, move |core| core.message(&a, &id)))?)
    }
    pub fn events<T: DeserializeOwned>(
        &self,
        account: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<T> {
        test_reply!(
            self,
            "events",
            json!({"account":account,"after":after,"limit":limit})
        );
        self.active()?;
        let _entered = self.runtime.enter();
        let items = match after {
            Some(after) => self.core.store.events(account, after.parse()?, limit)?,
            None => self.core.store.newest_events(account, limit)?,
        };
        let next = items
            .last()
            .map(|e| e.cursor.clone())
            .unwrap_or_else(|| after.unwrap_or("0").into());
        convert(json!({"items":items,"nextCursor":next}))
    }
    pub fn operation<T: DeserializeOwned>(&self, account: &str, id: &str) -> Result<Option<T>> {
        test_reply!(self, "operation", json!({"account":account,"id":id}));
        self.active()?;
        let _entered = self.runtime.enter();
        match self.core.store.operation(account, id) {
            Ok(op) => Ok(Some(convert(op)?)),
            Err(error)
                if has_code(&error, "operation_expired")
                    || error
                        .downcast_ref::<rusqlite::Error>()
                        .is_some_and(|e| matches!(e, rusqlite::Error::QueryReturnedNoRows)) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
    pub fn cancel_login(&self, account: &str, id: &str) -> Result<()> {
        test_reply!(self, "cancel_login", json!({"account":account,"id":id}));
        self.active()?;
        let _entered = self.runtime.enter();
        self.core.cancel_operation(account, id)?;
        Ok(())
    }
    pub fn login<T: DeserializeOwned>(&self, account: &str, qr: bool, key: &str) -> Result<T> {
        test_reply!(self, "login", json!({"account":account,"qr":qr,"key":key}));
        let request = serde_json::from_value(json!({"strategy":if qr {"qr"} else {"auto"},
            "qrRefresh":{"mode":"manual","maxRefreshes":0},"timeoutSeconds":300}))?;
        convert(self.run(self.core.login_keyed(account, request, Some(key)))?)
    }
    pub fn qr(&self, account: &str, id: &str, generation: Option<u64>) -> Result<Vec<u8>> {
        test_reply!(
            self,
            "qr",
            json!({"account":account,"id":id,"generation":generation})
        );
        // Hold the same account gate as the login worker while checking and reading the challenge.
        self.run(async {
            let _guard = self.core.lock_account(account).await?;
            if let Some(expected) = generation {
                ensure!(
                    self.core.store.operation(account, id)?.result["qrGeneration"].as_u64()
                        == Some(expected),
                    "login_challenge_superseded"
                );
            }
            self.core.qr(account, id)
        })
    }
    pub fn mark_read(&self, account: &str, thread: &str, version: &str) -> Result<()> {
        test_reply!(
            self,
            "mark_read",
            json!({"account":account,"thread":thread,"version":version})
        );
        self.run(self.core.mark_thread_read(account, thread, version))?;
        Ok(())
    }
    pub fn send(
        &self,
        account: &str,
        thread: &str,
        content: &SendContent,
        key: &str,
    ) -> Result<Value> {
        test_reply!(
            self,
            "send",
            json!({"account":account,"thread":thread,"body":content.body(thread),"key":key})
        );
        ensure!(
            !key.is_empty()
                && key.len() <= 200
                && key.bytes().all(|b| b.is_ascii_graphic() || b == b' '),
            "invalid_idempotency_key"
        );
        self.run(async {
            match content {
                SendContent::Text { text } => Ok(serde_json::to_value(
                    self.core.send_text(account, key, thread, text).await?,
                )?),
                SendContent::Reply { text, draft } => {
                    let reference = wechat_core::QuoteSendReference {
                        message_id: draft.reference.message_id.clone(),
                        server_id: draft.reference.server_id.clone(),
                    };
                    Ok(serde_json::to_value(
                        self.core
                            .send_quoted_text(account, key, thread, text, reference)
                            .await?,
                    )?)
                }
                SendContent::Sticker { .. } => {
                    let request = serde_json::from_value(content.body(thread))?;
                    let stickers = self.core.stickers(account)?;
                    Ok(serde_json::to_value(stickers.send(key, request).await?)?)
                }
                SendContent::Image { .. } => {
                    let request = serde_json::from_value(content.body(thread))?;
                    Ok(serde_json::to_value(
                        self.core.send_media(account, key, request)?,
                    )?)
                }
            }
        })
    }
    pub fn send_by_key<T: DeserializeOwned>(&self, account: &str, key: &str) -> Result<T> {
        test_reply!(self, "send_by_key", json!({"account":account,"key":key}));
        self.active()?;
        let _entered = self.runtime.enter();
        match self.core.store.send_by_key(account, key) {
            Ok(send) => convert(send),
            Err(error)
                if error
                    .downcast_ref::<rusqlite::Error>()
                    .is_some_and(|e| matches!(e, rusqlite::Error::QueryReturnedNoRows)) =>
            {
                convert(self.core.media_job_by_key(account, key)?)
            }
            Err(error) => Err(error),
        }
    }
    pub fn job<T: DeserializeOwned>(&self, account: &str, id: &str) -> Result<T> {
        test_reply!(self, "job", json!({"account":account,"id":id}));
        self.active()?;
        let _entered = self.runtime.enter();
        convert(self.core.media_job(account, id)?)
    }
    pub fn upload_image(&self, account: &str, bytes: Vec<u8>, mime: &str) -> Result<Value> {
        test_reply!(
            self,
            "upload_image",
            json!({"account":account,"bytes":bytes,"mime":mime})
        );
        self.active()?;
        let _entered = self.runtime.enter();
        let _entered = self.runtime.enter();
        Ok(serde_json::to_value(
            self.core.upload_source(account, "photo", mime, &bytes)?,
        )?)
    }
    pub fn collections<T: DeserializeOwned>(&self, account: &str) -> Result<T> {
        test_reply!(self, "collections", json!({"account":account}));
        let a = account.to_owned();
        convert(
            self.run(
                self.core
                    .read(account, move |core| core.sticker_collections(&a)),
            )?,
        )
    }
    pub fn sticker_items<T: DeserializeOwned>(
        &self,
        account: &str,
        pack: Option<&str>,
    ) -> Result<T> {
        test_reply!(
            self,
            "sticker_items",
            json!({"account":account,"pack":pack})
        );
        self.run(async {
            let stickers = self.core.stickers(account)?;
            match pack {
                Some(pack) => convert(stickers.items(&StickerPackId::parse(pack)?, "en").await?),
                None => convert(stickers.list().await?),
            }
        })
    }
    pub fn sticker<T: DeserializeOwned>(&self, account: &str, source: &StickerSource) -> Result<T> {
        test_reply!(self, "sticker", json!({"account":account,"source":source}));
        self.run(async {
            let stickers = self.core.stickers(account)?;
            match source {
                StickerSource::Saved { sticker_id } => {
                    convert(stickers.get(&StickerId::parse(sticker_id)?).await?)
                }
                StickerSource::Pack {
                    pack_id,
                    sticker_id,
                } => {
                    let items = stickers
                        .items(&StickerPackId::parse(pack_id)?, "en")
                        .await?;
                    convert(
                        items
                            .items
                            .into_iter()
                            .find(|i| i.id == *sticker_id)
                            .context("sticker_pack_item_not_found")?,
                    )
                }
            }
        })
    }
    pub fn download_sticker(&self, account: &str, source: &StickerSource) -> Result<Value> {
        test_reply!(
            self,
            "download_sticker",
            json!({"account":account,"source":source})
        );
        self.run(async {
            let stickers = self.core.stickers(account)?;
            let key = uuid::Uuid::new_v4().to_string();
            let job = match source {
                StickerSource::Saved { sticker_id } => {
                    stickers
                        .acquire(&key, &StickerId::parse(sticker_id)?)
                        .await?
                }
                StickerSource::Pack {
                    pack_id,
                    sticker_id,
                } => {
                    stickers
                        .acquire_pack(
                            &key,
                            &StickerPackId::parse(pack_id)?,
                            Some(&StickerId::parse(sticker_id)?),
                        )
                        .await?
                }
            };
            Ok(serde_json::to_value(job)?)
        })
    }
    pub fn download_preview(&self, account: &str, asset: &str) -> Result<Value> {
        test_reply!(
            self,
            "download_preview",
            json!({"account":account,"asset":asset})
        );
        self.run(async {
            Ok(serde_json::to_value(
                self.core
                    .stickers(account)?
                    .acquire_preview(&uuid::Uuid::new_v4().to_string(), asset)
                    .await?,
            )?)
        })
    }
    pub fn media_asset<T: DeserializeOwned>(&self, account: &str, id: &str) -> Result<T> {
        test_reply!(self, "media_asset", json!({"account":account,"id":id}));
        let a = account.to_owned();
        let id = id.to_owned();
        convert(
            self.run(
                self.core
                    .read(account, move |core| core.media_asset(&a, &id)),
            )?,
        )
    }
    pub fn message_media<T: DeserializeOwned>(&self, account: &str, id: &str) -> Result<T> {
        test_reply!(self, "message_media", json!({"account":account,"id":id}));
        let rows = self.run(
            self.core
                .media_assets_concurrent(account, vec![id.to_owned()]),
        )?;
        let (_, assets) = rows.into_iter().next().context("Missing message media")?;
        convert(json!({"items":assets?}))
    }
    pub fn download_message_media(&self, account: &str, id: &str, quality: &str) -> Result<Value> {
        test_reply!(
            self,
            "download_message_media",
            json!({"account":account,"id":id,"quality":quality})
        );
        let request = serde_json::from_value(json!({"messageId":id,"quality":quality}))?;
        self.run(async {
            let _guard = self.core.lock_account(account).await?;
            let core = self.core.clone();
            let a = account.to_owned();
            convert(
                tokio::task::spawn_blocking(move || core.start_media_transfer(&a, request))
                    .await??,
            )
        })
    }
    pub fn media_content(&self, account: &str, id: &str, preview: bool) -> Result<Vec<u8>> {
        test_reply!(
            self,
            "media_content",
            json!({"account":account,"id":id,"preview":preview})
        );
        self.run(async {
            let _guard = self.core.lock_account(account).await?;
            let core = self.core.clone();
            let a = account.to_owned();
            let id = id.to_owned();
            Ok(tokio::task::spawn_blocking(move || {
                if preview {
                    core.media_preview_content(&a, &id)
                } else {
                    core.media_content(&a, &id)
                }
            })
            .await??
            .bytes)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_engine_preserves_registry_and_exclusive_ownership_without_http_credentials() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("backend");
        {
            let engine = Engine::open(&path).unwrap();
            let backend = engine.backend();
            let accounts: Value = backend.accounts().unwrap();
            assert_eq!(accounts["items"], json!([]));
            backend.create_account("fixture").unwrap();
            let accounts: Value = backend.accounts().unwrap();
            assert_eq!(accounts["items"][0]["id"], "fixture");
            assert_eq!(accounts["items"][0]["authenticated"], false);
            assert!(!path.join("api-token").exists());
            assert!(Engine::open(&path).is_err());
            assert!(
                backend
                    .operation::<Value>("fixture", "missing")
                    .unwrap()
                    .is_none()
            );
        }
        let engine = Engine::open(&path).unwrap();
        let accounts: Value = engine.backend().accounts().unwrap();
        assert_eq!(accounts["items"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn qr_generation_is_checked_before_reading_challenge_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let engine = Engine::open(&directory.path().join("backend")).unwrap();
        let backend = engine.backend();
        backend.create_account("fixture").unwrap();
        backend
            .core
            .store
            .save_operation(&wechat_store::Operation {
                id: "login".into(),
                account_id: "fixture".into(),
                kind: "login".into(),
                state: "awaiting_scan".into(),
                result: json!({"qrGeneration":2}),
                created_at: "2026-12-01T10:00:00Z".into(),
                updated_at: "2026-12-01T10:00:00Z".into(),
            })
            .unwrap();
        let error = backend.qr("fixture", "login", Some(1)).unwrap_err();
        assert!(has_code(&error, "login_challenge_superseded"));
    }

    #[test]
    fn image_upload_is_staged_directly_in_the_owned_store() {
        let directory = tempfile::tempdir().unwrap();
        let engine = Engine::open(&directory.path().join("backend")).unwrap();
        let backend = engine.backend();
        backend.create_account("fixture").unwrap();
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(2, 2)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        let source = backend
            .upload_image("fixture", bytes.into_inner(), "image/png")
            .unwrap();
        assert!(source["id"].as_str().is_some_and(|id| !id.is_empty()));
        assert!(
            backend
                .core
                .store
                .queued_sends("fixture")
                .unwrap()
                .is_empty()
        );
    }
}
