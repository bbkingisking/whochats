//! Synchronous worker-facing adapter to the embedded asynchronous WeChat core.
use crate::{state::SendContent, stickers::StickerSource};
mod error;
pub use error::{Error, Result};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{
    future::Future,
    io::{Cursor, Read},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::runtime::{Handle, Runtime};
use wechat_core::{CatalogQuery, Core, StickerId, StickerPackId};

#[cfg(feature = "simulator")]
#[path = "simulator.rs"]
mod simulator;

pub fn has_code(error: &(dyn std::error::Error + 'static), code: &str) -> bool {
    let mut cause = Some(error);
    while let Some(error) = cause {
        if error.to_string() == code {
            return true;
        }
        cause = error.source();
    }
    false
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
        Self::start(|| Ok(Core::new(Arc::new(wechat_store::Store::open(path)?), None)?))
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
                return Err(error.into());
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
    Ok(crate::paths::data_dir()?.join("backend"))
}

fn convert<T: DeserializeOwned>(value: impl serde::Serialize) -> Result<T> {
    Ok(serde_json::from_value(serde_json::to_value(value)?)?)
}
#[cfg(test)]
type TestStub = dyn Fn(&str, Value) -> anyhow::Result<Value> + Send + Sync;
macro_rules! test_reply {
    ($self:ident, $name:literal, $args:expr) => {
        #[cfg(test)]
        if let Some(stub) = &$self.stub {
            return convert(stub($name, $args)?);
        }
    };
}
impl Backend {
    pub(crate) fn cache_namespace(&self) -> &str {
        &self.core.store.server_id
    }

    #[cfg(test)]
    pub(crate) fn stub(
        handler: impl Fn(&str, Value) -> anyhow::Result<Value> + Send + Sync + 'static,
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
        if self
            .core
            .stopping
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(Error::ShuttingDown);
        }
        Ok(())
    }
    fn run<T, E: Into<Error>>(
        &self,
        future: impl Future<Output = std::result::Result<T, E>>,
    ) -> Result<T> {
        self.active()?;
        self.runtime.block_on(future).map_err(Into::into)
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
            .collect::<anyhow::Result<Vec<_>>>()?;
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
                if has_code(error.as_ref(), "operation_expired")
                    || error
                        .downcast_ref::<rusqlite::Error>()
                        .is_some_and(|e| matches!(e, rusqlite::Error::QueryReturnedNoRows)) =>
            {
                Ok(None)
            }
            Err(error) => Err(error.into()),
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
        self.active()?;
        // Login owns the account gate until the phone responds. Challenge reads
        // must remain available during that wait. Refresh is manual: each new
        // request has its own operation ID, and generations are checked on both
        // sides of the read to reject a superseded challenge.
        let check_generation = || -> Result<()> {
            if let Some(expected) = generation
                && self.core.store.operation(account, id)?.result["qrGeneration"].as_u64()
                    != Some(expected)
            {
                return Err(Error::LoginChallengeSuperseded);
            }
            Ok(())
        };
        check_generation()?;
        let bytes = self.core.qr(account, id)?;
        check_generation()?;
        Ok(bytes)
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
        if key.is_empty()
            || key.len() > 200
            || !key.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
        {
            return Err(Error::InvalidSendKey);
        }
        self.run(async {
            match content {
                SendContent::Text { text } => Ok::<_, Error>(serde_json::to_value(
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
                SendContent::Image { .. } | SendContent::Video { .. } => {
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
                convert(self.core.media(account).job_by_key(key)?)
            }
            Err(error) => Err(error.into()),
        }
    }
    pub fn job<T: DeserializeOwned>(&self, account: &str, id: &str) -> Result<T> {
        test_reply!(self, "job", json!({"account":account,"id":id}));
        self.active()?;
        let _entered = self.runtime.enter();
        convert(self.core.media(account).job(id)?)
    }
    pub fn upload_video(&self, account: &str, path: &std::path::Path) -> Result<Value> {
        test_reply!(self, "upload_video", json!({"account":account,"path":path}));
        let mut file = std::fs::File::open(path).map_err(|source| Error::OpenVideo {
            path: path.into(),
            source,
        })?;
        if !file.metadata()?.is_file() {
            return Err(Error::NotVideoFile);
        }
        let length = file.metadata()?.len();
        if length > 512 * 1024 * 1024 {
            return Err(Error::VideoTooLarge);
        }
        let mime =
            wechat_media::inspect_video_reader(&mut file, length).map_err(Error::InvalidVideo)?;
        use std::io::{Seek, SeekFrom};
        file.seek(SeekFrom::Start(0))?;
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        convert(self.run(self.core.media(account).upload(&name, mime, file))?)
    }
    pub fn upload_image(&self, account: &str, bytes: Vec<u8>, mime: &str) -> Result<Value> {
        test_reply!(
            self,
            "upload_image",
            json!({"account":account,"bytes":bytes,"mime":mime})
        );
        convert(
            self.run(
                self.core
                    .media(account)
                    .upload("photo", mime, Cursor::new(bytes)),
            )?,
        )
    }
    pub fn collections<T: DeserializeOwned>(&self, account: &str) -> Result<T> {
        test_reply!(self, "collections", json!({"account":account}));
        self.run(async { convert(self.core.stickers(account)?.collections().await?) })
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
                            .ok_or(Error::StickerNotFound)?,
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
            Ok::<_, Error>(serde_json::to_value(job)?)
        })
    }
    pub fn download_preview(&self, account: &str, asset: &str) -> Result<Value> {
        test_reply!(
            self,
            "download_preview",
            json!({"account":account,"asset":asset})
        );
        self.run(async {
            Ok::<_, Error>(serde_json::to_value(
                self.core
                    .stickers(account)?
                    .acquire_preview(&uuid::Uuid::new_v4().to_string(), asset)
                    .await?,
            )?)
        })
    }
    pub fn media_asset<T: DeserializeOwned>(&self, account: &str, id: &str) -> Result<T> {
        test_reply!(self, "media_asset", json!({"account":account,"id":id}));
        convert(self.run(self.core.media(account).asset(id))?)
    }
    pub fn message_media<T: DeserializeOwned>(&self, account: &str, id: &str) -> Result<T> {
        test_reply!(self, "message_media", json!({"account":account,"id":id}));
        let rows = self.run(self.core.media(account).assets(vec![id.to_owned()]))?;
        let (_, assets) = rows.into_iter().next().ok_or(Error::MissingMessageMedia)?;
        convert(json!({"items":assets?}))
    }
    pub fn download_message_media(&self, account: &str, id: &str, quality: &str) -> Result<Value> {
        test_reply!(
            self,
            "download_message_media",
            json!({"account":account,"id":id,"quality":quality})
        );
        let request = serde_json::from_value(json!({"messageId":id,"quality":quality}))?;
        convert(self.run(self.core.media(account).transfer(request))?)
    }
    pub fn avatar(&self, account: &str, id: &str) -> Result<Vec<u8>> {
        test_reply!(self, "avatar", json!({"account":account,"id":id}));
        self.run(async {
            let contacts = self.core.contact_account(account);
            match contacts.avatar(id).await {
                Ok(cached) => return Ok::<_, Error>(cached.bytes),
                Err(error) if has_code(error.as_ref(), "requested bytes are not cached") => {}
                Err(error) => return Err(error.into()),
            }
            // Reading an avatar only consults the profile cache. Populate it through
            // the normal metadata operation before asking the reader again.
            let operation = contacts.refresh_avatar(id.to_owned(), None)?;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                let current =
                    serde_json::to_value(self.core.store.operation(account, &operation.id)?)?;
                match current["state"].as_str() {
                    Some("succeeded") => return Ok(contacts.avatar(id).await?.bytes),
                    Some("failed" | "expired" | "rejected" | "cancelled" | "needs_login") => {
                        return Err(Error::AvatarRefresh(current["result"].clone()));
                    }
                    _ => {}
                }
                if std::time::Instant::now() >= deadline {
                    return Err(Error::AvatarTimeout);
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
    }
    pub fn copy_media(&self, account: &str, id: &str, mut file: std::fs::File) -> Result<()> {
        #[cfg(test)]
        if self.stub.is_some() {
            use std::io::Write;
            file.write_all(&self.media_content(account, id, false)?)?;
            return Ok(());
        }
        self.run(async {
            let (mut content, _) = self.core.media(account).content(id, |_, _| None).await?;
            tokio::task::spawn_blocking(move || {
                std::io::copy(&mut content.body, &mut file)?;
                Ok::<_, std::io::Error>(())
            })
            .await??;
            Ok::<_, Error>(())
        })
    }
    pub fn media_content(&self, account: &str, id: &str, preview: bool) -> Result<Vec<u8>> {
        test_reply!(
            self,
            "media_content",
            json!({"account":account,"id":id,"preview":preview})
        );
        self.run(async {
            let media = self.core.media(account);
            if preview {
                return Ok::<_, Error>(media.preview(id).await?.0.bytes);
            }
            let (mut content, _) = media.content(id, |_, _| None).await?;
            tokio::task::spawn_blocking(move || {
                let mut bytes = Vec::new();
                content.body.read_to_end(&mut bytes)?;
                Ok::<_, std::io::Error>(bytes)
            })
            .await?
            .map_err(Error::Io)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_send_keys_are_rejected_before_accessing_an_account() {
        let directory = tempfile::tempdir().unwrap();
        let engine = Engine::open(&directory.path().join("backend")).unwrap();
        let backend = engine.backend();
        let content = SendContent::Text {
            text: "hello".into(),
        };
        for key in [String::new(), "x".repeat(201), "bad\nkey".into()] {
            assert!(matches!(
                backend.send("missing", "thread", &content, &key),
                Err(Error::InvalidSendKey)
            ));
        }
        let accounts: Value = backend.accounts().unwrap();
        assert_eq!(accounts["items"], json!([]));
    }

    #[test]
    fn upstream_error_codes_survive_typed_worker_wrapping() {
        let source = anyhow::anyhow!("event_cursor_expired").context("Could not read events");
        let error = crate::worker::Error::from(Error::Upstream(source));
        assert!(has_code(&error, "event_cursor_expired"));
        assert!(!has_code(&error, "pagination_cursor_expired"));
    }

    #[test]
    fn embedded_engine_preserves_registry_and_exclusive_ownership_without_http_credentials() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("backend");
        let cache_namespace;
        {
            let engine = Engine::open(&path).unwrap();
            let backend = engine.backend();
            cache_namespace = backend.cache_namespace().to_owned();
            let other = Engine::open(&directory.path().join("other-backend")).unwrap();
            assert_ne!(other.backend().cache_namespace(), cache_namespace);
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
        assert_eq!(engine.backend().cache_namespace(), cache_namespace);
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
        assert!(matches!(error, Error::LoginChallengeSuperseded));
    }

    #[test]
    fn qr_remains_readable_while_login_holds_the_account_gate() {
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
                result: json!({"qrGeneration":1}),
                created_at: "2026-12-01T10:00:00Z".into(),
                updated_at: "2026-12-01T10:00:00Z".into(),
            })
            .unwrap();
        let guard = engine
            .runtime
            .block_on(backend.core.lock_account("fixture"))
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let _ = tx.send(backend.qr("fixture", "login", Some(1)));
        });
        let result = rx.recv_timeout(std::time::Duration::from_secs(2));
        drop(guard);
        reader.join().unwrap();
        let error = result.expect("QR read blocked behind login").unwrap_err();
        assert!(has_code(&error, "login_challenge_unavailable"));
    }

    #[test]
    fn video_upload_validates_container_and_streams_into_owned_store() {
        let directory = tempfile::tempdir().unwrap();
        let engine = Engine::open(&directory.path().join("backend")).unwrap();
        let backend = engine.backend();
        backend.create_account("fixture").unwrap();
        let path = directory.path().join("movie.mp4");
        std::fs::write(&path, b"invalid").unwrap();
        assert!(backend.upload_video("fixture", &path).is_err());
        let mut bytes = Vec::new();
        for (kind, body) in [
            (b"ftyp", b"isom\0\0\0\0".as_slice()),
            (b"moov", b"metadata".as_slice()),
            (b"mdat", b"media".as_slice()),
        ] {
            bytes.extend_from_slice(&((body.len() + 8) as u32).to_be_bytes());
            bytes.extend_from_slice(kind);
            bytes.extend_from_slice(body);
        }
        std::fs::write(&path, &bytes).unwrap();
        let source = backend.upload_video("fixture", &path).unwrap();
        assert!(source["id"].as_str().is_some_and(|id| !id.is_empty()));
        assert_eq!(source["mediaType"], "video/mp4");
        assert!(
            backend
                .core
                .store
                .queued_sends("fixture")
                .unwrap()
                .is_empty()
        );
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
