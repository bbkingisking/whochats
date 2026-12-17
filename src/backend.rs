//! HTTP adapters for worker requests, streamed events, and the media pool.
use crate::{state::SendContent, stickers::StickerSource};
mod erase;
mod error;
mod events;
pub use error::{Error, Result};
pub(crate) use events::EventStream;
use reqwest::{
    Method,
    blocking::{Client, RequestBuilder, Response, multipart},
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::runtime::Runtime;

#[cfg(feature = "simulator")]
#[path = "simulator.rs"]
mod simulator;

#[derive(Clone, Default, serde::Serialize)]
pub struct CatalogQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

pub fn has_code(error: &(dyn std::error::Error + 'static), code: &str) -> bool {
    let mut cause = Some(error);
    while let Some(error) = cause {
        if let Some(Error::Api { code: actual, .. }) = error.downcast_ref::<Error>() {
            return actual == code;
        }
        // Local validation errors and test doubles also carry machine codes.
        if error.to_string() == code {
            return true;
        }
        cause = error.source();
    }
    false
}

/// Retained by the worker until requests and local edits have drained.
pub struct Engine {
    directory: PathBuf,
    runtime: Runtime,
    hub: Option<wechat_hub::Hub>,
    backend: Backend,
    #[cfg(feature = "simulator")]
    preview: Option<simulator::Session>,
}
#[derive(Clone)]
pub struct Backend {
    #[cfg(test)]
    stub: Option<Arc<TestStub>>,
    connection: Arc<Connection>,
    background: bool,
}
struct Connection {
    #[cfg(all(feature = "simulator", test))]
    requests: std::sync::atomic::AtomicUsize,
    client: Client,
    endpoint: url::Url,
    token: String,
    server_id: String,
    stopping: AtomicBool,
}
impl Connection {
    fn request(&self, method: Method, parts: &[&str]) -> RequestBuilder {
        #[cfg(all(feature = "simulator", test))]
        self.requests.fetch_add(1, Ordering::Relaxed);
        let mut url = self.endpoint.clone();
        url.path_segments_mut()
            .expect("HTTP base URL")
            .clear()
            .extend(parts);
        self.client.request(method, url).bearer_auth(&self.token)
    }
}
impl Engine {
    pub fn open(path: &Path) -> Result<Self> {
        let started = Instant::now();
        let runtime = Self::runtime()?;
        let hub = runtime.block_on(wechat_hub::start(wechat_hub::Options::new(path)))?;
        let backend =
            match Backend::connect(hub.address(), hub.token().into(), hub.server_id().into()) {
                Ok(backend) => backend,
                Err(error) => {
                    if let Err(shutdown) = runtime.block_on(hub.shutdown()) {
                        eprintln!(
                            "Could not shut down backend after startup failure: {shutdown:#}"
                        );
                    }
                    return Err(error);
                }
            };
        log::debug!(
            "Embedded backend ready elapsed_us={}",
            started.elapsed().as_micros()
        );
        Ok(Self {
            runtime,
            directory: path.to_owned(),
            hub: Some(hub),
            backend,
            #[cfg(feature = "simulator")]
            preview: None,
        })
    }
    fn runtime() -> Result<Runtime> {
        Ok(tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?)
    }
    pub fn backend(&self) -> Backend {
        self.backend.clone()
    }
    pub fn shutdown(&mut self) -> Result<()> {
        self.stop_services()?;
        #[cfg(feature = "simulator")]
        self.preview.take();
        Ok(())
    }
    fn stop_services(&mut self) -> Result<()> {
        log::debug!("Shutting down embedded backend");
        self.backend
            .connection
            .stopping
            .store(true, Ordering::Release);
        if let Some(hub) = self.hub.take() {
            self.runtime.block_on(hub.shutdown())?;
        }
        #[cfg(feature = "simulator")]
        if let Some(preview) = self.preview.as_mut() {
            preview.shutdown()?;
        }
        Ok(())
    }
}
impl Drop for Engine {
    fn drop(&mut self) {
        if let Err(error) = self.shutdown() {
            eprintln!("Could not shut down WeChat backend: {error:#}");
        }
    }
}
pub fn default_data_dir() -> Result<PathBuf> {
    Ok(crate::paths::data_dir()?.join("backend"))
}

#[cfg(test)]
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
fn diagnostic_route(url: &url::Url) -> String {
    url.path_segments().into_iter().flatten().enumerate().fold(
        String::new(),
        |mut route, (index, segment)| {
            route.push('/');
            route.push_str(if index == 2 {
                ":account"
            } else {
                match segment {
                    "v1"
                    | "accounts"
                    | "threads"
                    | "messages"
                    | "events"
                    | "account-operations"
                    | "auth"
                    | "login"
                    | "qr"
                    | "read-state"
                    | "sends"
                    | "by-idempotency-key"
                    | "media-jobs"
                    | "uploads"
                    | "sticker-collections"
                    | "sticker-packs"
                    | "stickers"
                    | "custom-stickers"
                    | "sticker-downloads"
                    | "media"
                    | "media-transfers"
                    | "avatars"
                    | "refresh"
                    | "content" => segment,
                    _ => ":id",
                }
            });
            route
        },
    )
}

impl Backend {
    fn connect(address: std::net::SocketAddr, token: String, server_id: String) -> Result<Self> {
        if !address.ip().is_loopback() {
            return Err(Error::NonLoopback);
        }
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(60))
            .build()?;
        Ok(Self {
            #[cfg(test)]
            stub: None,
            background: false,
            connection: Arc::new(Connection {
                #[cfg(all(feature = "simulator", test))]
                requests: Default::default(),
                client,
                endpoint: url::Url::parse(&format!("http://{address}/"))
                    .expect("socket address URL"),
                token,
                server_id,
                stopping: AtomicBool::new(false),
            }),
        })
    }
    pub(crate) fn is_background(&self) -> bool {
        self.background
    }
    pub(crate) fn background(&self) -> Self {
        let mut backend = self.clone();
        backend.background = true;
        backend
    }
    pub(crate) fn thumbnail_bytes(&self, account: &str, id: &str) -> Result<Vec<u8>> {
        use std::io::Read;
        let response = Self::response(
            self.account(Method::GET, account, &["media", id, "content"])?
                .query(&[("representation", "original")]),
        )?;
        let mut bytes = Vec::new();
        response.take(2 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > 2 * 1024 * 1024 {
            return Err(Error::Io(std::io::Error::other(
                "Thumbnail exceeds prefetch byte limit",
            )));
        }
        Ok(bytes)
    }
    #[cfg(all(feature = "simulator", test))]
    pub(crate) fn request_count(&self) -> usize {
        self.connection.requests.load(Ordering::Relaxed)
    }

    pub(crate) fn cache_namespace(&self) -> &str {
        &self.connection.server_id
    }
    #[cfg(test)]
    pub(crate) fn stub(
        handler: impl Fn(&str, Value) -> anyhow::Result<Value> + Send + Sync + 'static,
    ) -> Self {
        let mut backend = Self::connect(
            "127.0.0.1:1".parse().unwrap(),
            "unused".into(),
            "test".into(),
        )
        .unwrap();
        backend.stub = Some(Arc::new(handler));
        backend
    }
    fn request(&self, method: Method, parts: &[&str]) -> Result<RequestBuilder> {
        if self.connection.stopping.load(Ordering::Acquire) {
            return Err(Error::ShuttingDown);
        }
        let request = self.connection.request(method, parts);
        Ok(if self.background {
            request.timeout(Duration::from_millis(750))
        } else {
            request
        })
    }
    fn account(&self, method: Method, account: &str, parts: &[&str]) -> Result<RequestBuilder> {
        let mut path = vec!["v1", "accounts", account];
        path.extend_from_slice(parts);
        self.request(method, &path)
    }
    fn response(request: RequestBuilder) -> Result<Response> {
        // Never log headers, bodies, query strings, or resource identities.
        static REQUESTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let sequence = REQUESTS.fetch_add(1, Ordering::Relaxed);
        let (client, request) = request.build_split();
        let request = request.map_err(reqwest::Error::without_url)?;
        let route = diagnostic_route(request.url());
        let method = request.method().clone();
        let started = Instant::now();
        log::debug!("HTTP #{sequence} {method} {route} started");
        let response = client.execute(request).map_err(|error| {
            log::warn!(
                "HTTP #{sequence} {method} {route} failed after {} ms (timeout={}, connect={})",
                started.elapsed().as_millis(),
                error.is_timeout(),
                error.is_connect()
            );
            error.without_url()
        })?;
        let status = response.status();
        log::debug!(
            "HTTP #{sequence} {method} {route}: status={} elapsed_ms={}",
            status.as_u16(),
            started.elapsed().as_millis()
        );
        if status.is_success() {
            return Ok(response);
        }
        let body: Value = response.json().map_err(|_| Error::InvalidErrorResponse {
            status: status.as_u16(),
        })?;
        let code = body["error"]["code"]
            .as_str()
            .ok_or(Error::InvalidErrorResponse {
                status: status.as_u16(),
            })?;
        log::debug!(
            "HTTP #{sequence} API error: status={} code={code:?}",
            status.as_u16()
        );
        Err(Error::Api {
            status: status.as_u16(),
            code: code.into(),
        })
    }
    fn json<T: DeserializeOwned>(request: RequestBuilder) -> Result<T> {
        Ok(Self::response(request)?
            .json()
            .map_err(reqwest::Error::without_url)?)
    }
    fn bytes(request: RequestBuilder) -> Result<Vec<u8>> {
        Ok(Self::response(request)?
            .bytes()
            .map_err(reqwest::Error::without_url)?
            .to_vec())
    }
    fn discard(request: RequestBuilder) -> Result<()> {
        // Consume small JSON receipts so the pooled connection can be reused.
        Self::response(request)?.bytes()?;
        Ok(())
    }
    pub(crate) fn profile_name(&self, account: &str, username: &str) -> Result<Option<String>> {
        let reply: serde_json::Value = Self::json(
            self.account(Method::POST, account, &["contacts", "lookup"])?
                .json(&json!({"ids": [username]})),
        )?;
        let contact = &reply["items"][0];
        Ok(contact["displayName"]
            .as_str()
            .filter(|name| contact["id"] == username && !name.trim().is_empty())
            .map(str::to_owned))
    }

    pub fn accounts<T: DeserializeOwned>(&self) -> Result<T> {
        test_reply!(self, "accounts", json!({}));
        Self::json(self.request(Method::GET, &["v1", "accounts"])?)
    }
    pub fn create_account(&self, id: &str) -> Result<()> {
        test_reply!(self, "create_account", json!({"id":id}));
        Self::discard(
            self.request(Method::POST, &["v1", "accounts"])?
                .json(&json!({"id":id})),
        )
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
        let path = match (kind, subject) {
            ("threads", None) => vec!["threads"],
            ("messages", Some(thread)) => vec!["threads", thread, "messages"],
            ("messages", None) => vec!["messages"],
            _ => return Err(Error::InvalidCatalog),
        };
        let started = Instant::now();
        let result = Self::json(self.account(Method::GET, account, &path)?.query(&query));
        log::debug!(
            "catalog kind={kind} continuation={} ok={} elapsed_us={}",
            query.cursor.is_some(),
            result.is_ok(),
            started.elapsed().as_micros()
        );
        result
    }
    pub fn message<T: DeserializeOwned>(&self, account: &str, id: &str) -> Result<T> {
        test_reply!(self, "message", json!({"account":account,"id":id}));
        let started = Instant::now();
        let result = Self::json(self.account(Method::GET, account, &["messages", id])?);
        log::debug!(
            "message lookup ok={} elapsed_us={}",
            result.is_ok(),
            started.elapsed().as_micros()
        );
        result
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
        let request = self
            .account(Method::GET, account, &["events"])?
            .query(&[("limit", limit)]);
        let request = match after {
            Some(cursor) => request.query(&[("after", cursor)]),
            None => request.query(&[("newest", true)]),
        };
        Self::json(request)
    }
    pub fn operation<T: DeserializeOwned>(&self, account: &str, id: &str) -> Result<Option<T>> {
        test_reply!(self, "operation", json!({"account":account,"id":id}));
        match Self::json(self.account(Method::GET, account, &["account-operations", id])?) {
            Ok(operation) => Ok(Some(operation)),
            Err(error)
                if has_code(&error, "operation_expired") || has_code(&error, "not_found") =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
    pub(crate) fn logout(&self, account: &str) -> Result<crate::login::Operation> {
        test_reply!(self, "logout", json!({"account":account}));
        Self::json(
            self.account(Method::POST, account, &["logout"])?
                .header("Idempotency-Key", uuid::Uuid::new_v4().to_string()),
        )
    }
    pub fn cancel_login(&self, account: &str, id: &str) -> Result<()> {
        test_reply!(self, "cancel_login", json!({"account":account,"id":id}));
        Self::discard(self.account(Method::DELETE, account, &["account-operations", id])?)
    }
    pub fn login<T: DeserializeOwned>(&self, account: &str, qr: bool, key: &str) -> Result<T> {
        test_reply!(self, "login", json!({"account":account,"qr":qr,"key":key}));
        Self::json(self.account(Method::POST, account, &["auth", "login"])?
            .header("Idempotency-Key", key)
            .json(&json!({"strategy":if qr {"qr"} else {"auto"}, "qrRefresh":{"mode":"manual","maxRefreshes":0},"timeoutSeconds":300})))
    }
    pub fn qr(&self, account: &str, id: &str, generation: Option<u64>) -> Result<Vec<u8>> {
        test_reply!(
            self,
            "qr",
            json!({"account":account,"id":id,"generation":generation})
        );
        let mut request = self.account(Method::GET, account, &["account-operations", id, "qr"])?;
        if let Some(generation) = generation {
            request = request.query(&[("generation", generation)]);
        }
        Self::bytes(request)
    }
    pub fn mark_read(&self, account: &str, thread: &str, version: &str) -> Result<()> {
        test_reply!(
            self,
            "mark_read",
            json!({"account":account,"thread":thread,"version":version})
        );
        Self::discard(
            self.account(Method::POST, account, &["threads", thread, "read-state"])?
                .json(&json!({"expectedVersion":version})),
        )
    }
    pub fn send(
        &self,
        account: &str,
        thread: &str,
        content: &SendContent,
        key: &str,
    ) -> Result<Value> {
        if !content.text_fits() {
            return Err(Error::MessageTooLong);
        }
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
        Self::json(
            self.account(Method::POST, account, &["sends"])?
                .header("Idempotency-Key", key)
                .json(&content.body(thread)),
        )
    }
    pub fn send_by_key<T: DeserializeOwned>(&self, account: &str, key: &str) -> Result<T> {
        test_reply!(self, "send_by_key", json!({"account":account,"key":key}));
        Self::json(
            self.account(Method::GET, account, &["sends", "by-idempotency-key"])?
                .query(&[("key", key)]),
        )
    }
    pub fn job<T: DeserializeOwned>(&self, account: &str, id: &str) -> Result<T> {
        test_reply!(self, "job", json!({"account":account,"id":id}));
        Self::json(self.account(Method::GET, account, &["media-jobs", id])?)
    }
    pub fn upload_video(&self, account: &str, path: &Path) -> Result<Value> {
        test_reply!(self, "upload_video", json!({"account":account,"path":path}));
        let mime = crate::attachments::video_mime(path).map_err(Error::InvalidVideo)?;
        let file = std::fs::File::open(path)?;
        let length = file.metadata()?.len();
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let part = multipart::Part::reader_with_length(file, length)
            .file_name(name)
            .mime_str(mime)?;
        self.upload(account, part)
    }
    fn upload(&self, account: &str, part: multipart::Part) -> Result<Value> {
        Self::json(
            self.account(Method::POST, account, &["uploads"])?
                .timeout(Duration::from_secs(300))
                .multipart(multipart::Form::new().part("file", part)),
        )
    }
    pub fn upload_image(&self, account: &str, bytes: Vec<u8>, mime: &str) -> Result<Value> {
        test_reply!(
            self,
            "upload_image",
            json!({"account":account,"bytes":bytes,"mime":mime})
        );
        self.upload(
            account,
            multipart::Part::bytes(bytes)
                .file_name("photo")
                .mime_str(mime)?,
        )
    }
    pub fn collections<T: DeserializeOwned>(&self, account: &str) -> Result<T> {
        test_reply!(self, "collections", json!({"account":account}));
        Self::json(self.account(Method::GET, account, &["sticker-collections"])?)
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
        let path = match pack {
            Some(pack) => vec!["sticker-packs", pack, "stickers"],
            None => vec!["custom-stickers"],
        };
        Self::json(self.account(Method::GET, account, &path)?)
    }
    pub fn sticker<T: DeserializeOwned>(&self, account: &str, source: &StickerSource) -> Result<T> {
        test_reply!(self, "sticker", json!({"account":account,"source":source}));
        let path = match source {
            StickerSource::Saved { sticker_id } => vec!["custom-stickers", sticker_id],
            StickerSource::Pack {
                pack_id,
                sticker_id,
            } => vec!["sticker-packs", pack_id, "stickers", sticker_id],
        };
        Self::json(self.account(Method::GET, account, &path)?)
    }
    pub fn download_sticker(&self, account: &str, source: &StickerSource) -> Result<Value> {
        test_reply!(
            self,
            "download_sticker",
            json!({"account":account,"source":source})
        );
        let body = match source {
            StickerSource::Saved { sticker_id } => json!({"stickerId":sticker_id}),
            StickerSource::Pack {
                pack_id,
                sticker_id,
            } => json!({"packId":pack_id,"stickerId":sticker_id}),
        };
        self.acquire_sticker(account, body)
    }
    fn acquire_sticker(&self, account: &str, body: Value) -> Result<Value> {
        Self::json(
            self.account(Method::POST, account, &["sticker-downloads"])?
                .header("Idempotency-Key", uuid::Uuid::new_v4().to_string())
                .json(&body),
        )
    }
    pub fn download_preview(&self, account: &str, asset: &str) -> Result<Value> {
        test_reply!(
            self,
            "download_preview",
            json!({"account":account,"asset":asset})
        );
        self.acquire_sticker(account, json!({"assetId":asset}))
    }
    pub fn media_asset<T: DeserializeOwned>(&self, account: &str, id: &str) -> Result<T> {
        test_reply!(self, "media_asset", json!({"account":account,"id":id}));
        Self::json(self.account(Method::GET, account, &["media", id])?)
    }
    pub fn message_media<T: DeserializeOwned>(&self, account: &str, id: &str) -> Result<T> {
        test_reply!(self, "message_media", json!({"account":account,"id":id}));
        Self::json(self.account(Method::GET, account, &["messages", id, "media"])?)
    }
    pub fn download_message_media(&self, account: &str, id: &str, quality: &str) -> Result<Value> {
        test_reply!(
            self,
            "download_message_media",
            json!({"account":account,"id":id,"quality":quality})
        );
        Self::json(
            self.account(Method::POST, account, &["messages", id, "media-transfers"])?
                .json(&json!({"messageId":id,"quality":quality})),
        )
    }
    pub fn avatar(&self, account: &str, id: &str) -> Result<Vec<u8>> {
        test_reply!(self, "avatar", json!({"account":account,"id":id}));
        let read = || Self::bytes(self.account(Method::GET, account, &["avatars", id])?);
        match read() {
            Ok(bytes) => return Ok(bytes),
            Err(error) if has_code(&error, "media_not_cached") => {}
            Err(error) => return Err(error),
        }
        let operation: Value = Self::json(
            self.account(Method::POST, account, &["avatars", id, "refresh"])?
                .json(&json!({})),
        )?;
        let operation_id = operation["id"].as_str().ok_or(Error::MissingOperationId)?;
        let deadline = Instant::now() + Duration::from_secs(if self.background { 2 } else { 30 });
        loop {
            let current: Value = self
                .operation(account, operation_id)?
                .ok_or(Error::AvatarRefresh(json!({"code":"operation_expired"})))?;
            match current["state"].as_str() {
                Some("succeeded") => return read(),
                Some("failed" | "expired" | "rejected" | "cancelled" | "needs_login") => {
                    return Err(Error::AvatarRefresh(current["result"].clone()));
                }
                _ => {}
            }
            if Instant::now() >= deadline {
                return Err(Error::AvatarTimeout);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    pub fn copy_media(&self, account: &str, id: &str, file: std::fs::File) -> Result<()> {
        self.copy_media_cancellable(account, id, file, &AtomicBool::new(false))
    }
    pub fn copy_media_cancellable(
        &self,
        account: &str,
        id: &str,
        mut file: std::fs::File,
        stopped: &AtomicBool,
    ) -> Result<()> {
        use std::io::{Read, Write};
        if stopped.load(Ordering::Acquire) {
            return Err(Error::ShuttingDown);
        }
        #[cfg(test)]
        if self.stub.is_some() {
            file.write_all(&self.media_content(account, id, false)?)?;
            return Ok(());
        }
        let mut response = Self::response(
            self.account(Method::GET, account, &["media", id, "content"])?
                .timeout(Duration::from_secs(300))
                .query(&[("representation", "original")]),
        )?;
        let mut buffer = [0; 64 * 1024];
        loop {
            if stopped.load(Ordering::Acquire) {
                return Err(Error::ShuttingDown);
            }
            let count = response.read(&mut buffer)?;
            if count == 0 {
                return Ok(());
            }
            file.write_all(&buffer[..count])?;
        }
    }
    pub fn media_content(&self, account: &str, id: &str, preview: bool) -> Result<Vec<u8>> {
        test_reply!(
            self,
            "media_content",
            json!({"account":account,"id":id,"preview":preview})
        );
        Self::bytes(
            self.account(Method::GET, account, &["media", id, "content"])?
                .timeout(Duration::from_secs(if self.background { 2 } else { 300 }))
                .query(&[(
                    "representation",
                    if preview { "preview" } else { "original" },
                )]),
        )
    }
}

#[cfg(test)]
#[path = "backend/tests.rs"]
mod tests;
