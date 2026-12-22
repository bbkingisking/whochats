//! Sticker identities stay separate from media references. Media bytes are
//! decoded off the UI thread.
use crate::backend::Backend;
mod animation;
#[cfg(test)]
mod animation_probe;
mod cache;
mod decoded;
mod still;
pub(crate) use cache::Local as MediaCache;
pub use decoded::CachedImage;
#[cfg(test)]
use decoded::decode_for_key;
pub mod save;
mod video;
use anyhow::{Context, Result, bail};
use image::{
    AnimationDecoder, Frame, ImageDecoder, ImageReader,
    codecs::{gif::GifDecoder, webp::WebPDecoder},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(test)]
use serde_json::json;
use std::{
    io::Cursor,
    sync::{
        Arc, Mutex,
        mpsc::{self, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StickerSource {
    Saved {
        #[serde(rename = "stickerId")]
        sticker_id: String,
    },
    Pack {
        #[serde(rename = "packId")]
        pack_id: String,
        #[serde(rename = "stickerId")]
        sticker_id: String,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct StickerDraft {
    pub source: StickerSource,
    pub label: String,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Collection {
    pub id: String,
    pub title: String,
    pub pack_id: Option<String>,
}
#[derive(Clone, Debug, Deserialize)]
pub struct Item {
    pub id: String,
    pub caption: Option<String>,
    pub original: Option<Asset>,
    pub thumbnail: Option<Asset>,
}
impl Item {
    pub fn draft(&self, collection: &Collection) -> StickerDraft {
        let source = match &collection.pack_id {
            Some(pack) => StickerSource::Pack {
                pack_id: pack.clone(),
                sticker_id: self.id.clone(),
            },
            None => StickerSource::Saved {
                sticker_id: self.id.clone(),
            },
        };
        StickerDraft {
            source,
            label: self
                .caption
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Sticker".into()),
        }
    }
}
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Asset {
    pub id: String,
    pub state: String,
    #[serde(default)]
    pub variant: Option<String>,
    pub content_type: Option<String>,
    pub preview: Option<Value>,
}
#[derive(Clone, Debug, Serialize, PartialEq, Eq, Hash)]
pub enum ImageTarget {
    Avatar(String),
    Sticker(StickerSource),
    ConversationSticker(StickerSource),
    Message(String),
    LinkThumbnail(String),
    VideoThumbnail(String),
    Photo { message: String, expanded: bool },
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ImageKey {
    pub account: String,
    pub target: ImageTarget,
    pub animated: bool,
}
pub struct Pixels {
    // GPUI owns the decoded buffers. Every snapshot and visual shares
    // these handles, including the individual frames of timed animations.
    pub frames: Vec<Arc<gpui_kit::RenderImage>>,
    pub bytes: usize,
    pub still_only: bool,
}
impl Pixels {
    pub fn from_frames(frames: Vec<Frame>, still_only: bool) -> Self {
        let bytes = frames.iter().map(|frame| frame.buffer().len()).sum();
        let frames = frames
            .into_iter()
            .map(|frame| Arc::new(gpui_kit::RenderImage::new(vec![frame])))
            .collect();
        Self {
            frames,
            bytes,
            still_only,
        }
    }
    pub fn dimensions(&self) -> (u32, u32) {
        let size = self.frames[0].size(0);
        (size.width.into(), size.height.into())
    }
}
#[derive(Clone)]
pub enum ImageLoad {
    Loading,
    Ready(CachedImage),
    Failed(String),
}
#[derive(Clone, Default)]
pub enum Library {
    #[default]
    Empty,
    Ready {
        collections: Arc<Vec<Collection>>,
        collection: String,
        items: Arc<Vec<Item>>,
    },
    Loading {
        collections: Arc<Vec<Collection>>,
        collection: String,
    },
    Failed {
        collections: Arc<Vec<Collection>>,
        collection: String,
        error: String,
    },
}
impl Library {
    pub fn collections(&self) -> Arc<Vec<Collection>> {
        match self {
            Self::Ready { collections, .. }
            | Self::Loading { collections, .. }
            | Self::Failed { collections, .. } => collections.clone(),
            Self::Empty => Arc::new(Vec::new()),
        }
    }
    pub fn collection(&self) -> Option<&str> {
        match self {
            Self::Ready { collection, .. } | Self::Failed { collection, .. } => Some(collection),
            Self::Empty | Self::Loading { .. } => None,
        }
    }
}

pub struct MediaRequest {
    pub backend: Backend,
    pub key: ImageKey,
}
enum Request {
    Image(MediaRequest),
    OpenVideo(MediaRequest),
    PrepareSave {
        request: MediaRequest,
        id: String,
    },
    Save {
        id: String,
        original: Arc<save::Original>,
        path: std::path::PathBuf,
    },
}
pub struct Pool {
    tx: Option<SyncSender<Request>>,
    threads: Vec<thread::JoinHandle<()>>,
    stopped: Arc<std::sync::atomic::AtomicBool>,
}
impl Pool {
    pub fn new(
        reply: SyncSender<crate::worker::Command>,
        stopped: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::sync_channel::<Request>(48);
        let rx = Arc::new(Mutex::new(rx));
        let mut threads = Vec::new();
        let originals = Arc::new(Mutex::new(save::Originals::default()));
        for number in 0..2 {
            let originals = originals.clone();
            let stopped = stopped.clone();
            let rx = rx.clone();
            let reply = reply.clone();
            threads.push(
                thread::Builder::new()
                    .name(format!("whochats-stickers-{number}"))
                    .spawn(move || {
                        let mut cache = cache::Local::default();
                        let mut playing = std::collections::VecDeque::new();
                        let publish = |mut response| {
                            loop {
                                if stopped.load(std::sync::atomic::Ordering::Acquire) {
                                    break;
                                }
                                match reply.try_send(response) {
                                    Ok(()) | Err(mpsc::TrySendError::Disconnected(_)) => break,
                                    Err(mpsc::TrySendError::Full(pending)) => {
                                        response = pending;
                                        thread::sleep(Duration::from_millis(10));
                                    }
                                }
                            }
                        };
                        loop {
                            let request = match rx.lock() {
                                Ok(rx) => rx.recv(),
                                Err(_) => break,
                            };
                            let Ok(request) = request else {
                                break;
                            };
                            if stopped.load(std::sync::atomic::Ordering::Acquire) {
                                break;
                            }
                            let started = Instant::now();
                            log::trace!("Media job started");
                            let response = match request {
                                Request::PrepareSave { request, id } => {
                                    let result = save::obtain(
                                        &originals,
                                        &request.backend,
                                        &request.key,
                                        &stopped,
                                    )
                                    .map_err(|e| e.to_string());
                                    crate::worker::Command::SavePrepared { id, result }
                                }
                                Request::Save { id, original, path } => {
                                    let result = save::write(&original, &path, &stopped)
                                        .map(|()| path)
                                        .map_err(|e| e.to_string());
                                    crate::worker::Command::SaveFinished { id, result }
                                }
                                Request::Image(request) => {
                                    let result = load_with_preview(
                                        &request.backend,
                                        &request.key,
                                        &stopped,
                                        cache.for_request(&request.backend, &request.key.account),
                                        |pixels| {
                                            publish(crate::worker::Command::StickerImageFinished {
                                                key: request.key.clone(),
                                                result: Ok(pixels),
                                            });
                                        },
                                    )
                                    .map_err(|e| e.to_string());
                                    crate::worker::Command::StickerImageFinished {
                                        key: request.key,
                                        result,
                                    }
                                }
                                Request::OpenVideo(request) => {
                                    let result = video::open(
                                        &request.backend,
                                        &request.key,
                                        &stopped,
                                        &originals,
                                        &mut playing,
                                    )
                                    .map_err(|e| e.to_string());
                                    crate::worker::Command::VideoOpened {
                                        key: request.key,
                                        result,
                                    }
                                }
                            };
                            let failed = match &response {
                                crate::worker::Command::SavePrepared { result, .. } => {
                                    result.is_err()
                                }
                                crate::worker::Command::SaveFinished { result, .. } => {
                                    result.is_err()
                                }
                                crate::worker::Command::StickerImageFinished { result, .. } => {
                                    result.is_err()
                                }
                                crate::worker::Command::VideoOpened { result, .. } => {
                                    result.is_err()
                                }
                                _ => false,
                            };
                            log::debug!(
                                "Media job {} finished in {} ms (failed={failed})",
                                response.name(),
                                started.elapsed().as_millis()
                            );
                            publish(response);
                        }
                    })?,
            );
        }
        Ok(Self {
            tx: Some(tx),
            threads,
            stopped,
        })
    }
    pub fn request(&self, request: MediaRequest) -> Result<()> {
        self.enqueue(Request::Image(request))
    }
    pub fn open_video(&self, request: MediaRequest) -> Result<()> {
        self.enqueue(Request::OpenVideo(request))
    }
    pub fn prepare_save(&self, request: MediaRequest, id: String) -> Result<()> {
        self.enqueue(Request::PrepareSave { request, id })
    }
    pub fn save(
        &self,
        id: String,
        original: Arc<save::Original>,
        path: std::path::PathBuf,
    ) -> Result<()> {
        self.enqueue(Request::Save { id, original, path })
    }
    fn enqueue(&self, request: Request) -> Result<()> {
        self.tx
            .as_ref()
            .context("Preview worker stopped")?
            .try_send(request)
            .map_err(|_| anyhow::anyhow!("Preview queue is full; try again shortly"))
    }
}
impl Drop for Pool {
    fn drop(&mut self) {
        self.stopped
            .store(true, std::sync::atomic::Ordering::Release);
        self.tx.take();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}
fn wait(
    backend: &Backend,
    account: &str,
    mut job: Value,
    stopped: &std::sync::atomic::AtomicBool,
) -> Result<()> {
    let log_job = |job: &Value| {
        log::debug!(
            "Media transfer state={:?} reason={:?}",
            job.get("state").and_then(Value::as_str),
            job.get("reason").and_then(Value::as_str)
        );
    };
    log_job(&job);
    let id = job
        .get("id")
        .and_then(Value::as_str)
        .context("Missing media job ID")?
        .to_owned();
    let deadline =
        Instant::now() + Duration::from_secs(if backend.is_background() { 2 } else { 60 });
    loop {
        anyhow::ensure!(
            !stopped.load(std::sync::atomic::Ordering::Acquire),
            "Preview worker stopped"
        );
        match job.get("state").and_then(Value::as_str) {
            Some("available" | "accepted") => return Ok(()),
            Some("queued" | "running") => {}
            _ => bail!(
                "Media unavailable ({})",
                job.get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("download did not complete")
            ),
        }
        if Instant::now() >= deadline {
            bail!("Download is still running; try again later");
        }
        thread::sleep(Duration::from_millis(400));
        job = backend.job(account, &id)?;
        log_job(&job);
    }
}
fn item(backend: &Backend, account: &str, source: &StickerSource) -> Result<Item> {
    Ok(backend.sticker(account, source)?)
}
fn acquire(
    backend: &Backend,
    account: &str,
    source: &StickerSource,
    stopped: &std::sync::atomic::AtomicBool,
) -> Result<()> {
    wait(
        backend,
        account,
        backend.download_sticker(account, source)?,
        stopped,
    )
}

fn sticker_asset(
    backend: &Backend,
    key: &ImageKey,
    source: &StickerSource,
    stopped: &std::sync::atomic::AtomicBool,
) -> Result<Asset> {
    let current = item(backend, &key.account, source)?;
    if let Some(asset) = current
        .original
        .as_ref()
        .filter(|asset| asset.state == "available")
    {
        return Ok(asset.clone());
    }
    acquire(backend, &key.account, source, stopped)?;
    item(backend, &key.account, source)?
        .original
        .filter(|a| a.state == "available")
        .context("Sticker has no available original")
}
#[derive(Deserialize)]
struct MessageAssets {
    items: Vec<Asset>,
}

fn transfer_assets(
    backend: &Backend,
    account: &str,
    id: &str,
    quality: &str,
    stopped: &std::sync::atomic::AtomicBool,
) -> Result<MessageAssets> {
    log::debug!("Requesting media transfer quality={quality}");
    wait(
        backend,
        account,
        backend.download_message_media(account, id, quality)?,
        stopped,
    )?;
    Ok(backend.message_media(account, id)?)
}

fn message_asset(
    backend: &Backend,
    key: &ImageKey,
    id: &str,
    quality: &str,
    stopped: &std::sync::atomic::AtomicBool,
) -> Result<Asset> {
    let assets: MessageAssets = backend.message_media(&key.account, id)?;
    if let Some(asset) = available_asset(&assets.items, quality) {
        return Ok(asset.clone());
    }
    if quality == "thumbnail"
        && !assets
            .items
            .iter()
            .any(|a| a.variant.as_deref() == Some("thumbnail"))
    {
        bail!("Message has no thumbnail");
    }
    let assets = transfer_assets(backend, &key.account, id, quality, stopped)?;
    available_asset(&assets.items, quality)
        .cloned()
        .context("Requested image is unavailable")
}
fn available_asset<'a>(assets: &'a [Asset], quality: &str) -> Option<&'a Asset> {
    assets
        .iter()
        .filter(|a| {
            a.state == "available" && (quality == "best" || a.variant.as_deref() == Some(quality))
        })
        .min_by_key(|a| match a.variant.as_deref() {
            Some("original") => 0,
            Some("standard") => 1,
            Some("thumbnail") => 3,
            _ => 2,
        })
}

#[cfg(test)]
fn load(
    backend: &Backend,
    key: &ImageKey,
    stopped: &std::sync::atomic::AtomicBool,
) -> Result<Arc<Pixels>> {
    load_cached(backend, key, stopped, None)
}
fn load_cached(
    backend: &Backend,
    key: &ImageKey,
    stopped: &std::sync::atomic::AtomicBool,
    cache: Option<&mut cache::Cache>,
) -> Result<Arc<Pixels>> {
    load_with_preview(backend, key, stopped, cache, |_| {})
}
fn load_with_preview(
    backend: &Backend,
    key: &ImageKey,
    stopped: &std::sync::atomic::AtomicBool,
    cache: Option<&mut cache::Cache>,
    preview: impl FnOnce(Arc<Pixels>),
) -> Result<Arc<Pixels>> {
    let identity = media_identity(backend, key)?;
    still::load_with_preview(backend, key, &identity, cache, preview, |cache| {
        load_original(backend, key, &identity, stopped, cache)
    })
}

fn media_identity(backend: &Backend, key: &ImageKey) -> Result<String> {
    scoped_identity(backend.cache_namespace(), key)
}

fn scoped_identity(namespace: &str, key: &ImageKey) -> Result<String> {
    // Account and message IDs can recur in other stores, especially simulator
    // workspaces. Scope references to the store's persistent identity.
    // A sent sticker and its picker tile share the original, but belong
    // to separate residency budgets.
    let target = match &key.target {
        ImageTarget::ConversationSticker(source) => &ImageTarget::Sticker(source.clone()),
        target => target,
    };
    Ok(serde_json::to_string(&(namespace, &key.account, target))?)
}

impl MediaCache {
    #[cfg(test)]
    pub(crate) fn seed_display_pixels(&mut self, root: &std::path::Path, key: &ImageKey) {
        let backend = Backend::stub(|_, _| unreachable!());
        let identity = media_identity(&backend, key).unwrap();
        let db = self
            .for_profile(root, backend.cache_namespace(), &key.account)
            .unwrap();
        still::load(&backend, key, &identity, Some(db), |_| {
            let frame = Frame::new(image::RgbaImage::new(8, 8));
            let frames = if key.animated {
                vec![frame.clone(), frame]
            } else {
                vec![frame]
            };
            Ok(Arc::new(Pixels::from_frames(frames, false)))
        })
        .unwrap();
    }

    pub(crate) fn display_pixels(
        &mut self,
        root: &std::path::Path,
        namespace: &str,
        key: &ImageKey,
    ) -> Option<still::DisplayPixels> {
        let identity = scoped_identity(namespace, key).ok()?;
        let db = self.for_profile(root, namespace, &key.account)?;
        still::read(namespace, key, &identity, db).ok().flatten()
    }
}

fn load_original(
    backend: &Backend,
    key: &ImageKey,
    identity: &str,
    stopped: &std::sync::atomic::AtomicBool,
    cache: Option<&mut cache::Cache>,
) -> Result<Arc<Pixels>> {
    if let ImageTarget::Avatar(id) = &key.target {
        return decoded::shared(backend, key, &backend.avatar(&key.account, id)?);
    }
    // The local hub validates access and serves these bytes without starting
    // a transfer. A backend eviction or changed reference needs rediscovery.
    if let Some(record) = cache
        .as_ref()
        .and_then(|db| db.read(identity).ok().flatten())
        && let Ok((id, preview)) = serde_json::from_slice::<(String, bool)>(&record)
    {
        match backend.media_content(&key.account, &id, preview) {
            Ok(bytes) => {
                log::debug!("media reference hit (preview={preview})");
                return decoded::shared(backend, key, &bytes);
            }
            Err(error)
                if matches!(
                    error,
                    crate::backend::Error::Api {
                        status: 404 | 410,
                        ..
                    }
                ) || crate::backend::has_code(&error, "media_not_cached")
                    || crate::backend::has_code(&error, "media_not_available") => {}
            Err(error) => return Err(error.into()),
        }
        log::debug!("media reference unavailable, rediscovering");
    }
    let asset = match &key.target {
        ImageTarget::Avatar(_) => unreachable!(),
        ImageTarget::Sticker(source) | ImageTarget::ConversationSticker(source) => {
            sticker_asset(backend, key, source, stopped)?
        }
        ImageTarget::LinkThumbnail(id) | ImageTarget::VideoThumbnail(id) => {
            message_asset(backend, key, id, "thumbnail", stopped)?
        }
        ImageTarget::Message(id) => message_asset(backend, key, id, "best", stopped)?,
        ImageTarget::Photo { message, expanded } => message_asset(
            backend,
            key,
            message,
            if *expanded { "best" } else { "standard" },
            stopped,
        )?,
    };
    let preview = asset.content_type.as_deref() == Some("image/x-wxgf") && asset.preview.is_some();
    let bytes = backend.media_content(&key.account, &asset.id, preview)?;
    let pixels = decoded::shared(backend, key, &bytes)?;
    if let Some(db) = cache
        && db
            .write(identity, &serde_json::to_vec(&(&asset.id, preview))?)
            .is_err()
    {
        log::warn!("Could not cache local media reference");
    }
    Ok(pixels)
}
#[cfg(all(test, feature = "simulator"))]
pub(crate) fn probe_cached_photo(
    root: &std::path::Path,
    backend: &Backend,
    message: &str,
    expanded: bool,
) -> Result<Arc<Pixels>> {
    let key = ImageKey {
        account: "preview".into(),
        target: ImageTarget::Photo {
            message: message.into(),
            expanded,
        },
        animated: false,
    };
    let mut cache = cache::Cache::open(root)?;
    load_cached(
        backend,
        &key,
        &std::sync::atomic::AtomicBool::new(false),
        Some(&mut cache),
    )
}

pub(crate) fn prefetch_image(
    backend: &Backend,
    key: &ImageKey,
    local: &mut MediaCache,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Result<Arc<Pixels>> {
    match &key.target {
        ImageTarget::VideoThumbnail(_) | ImageTarget::LinkThumbnail(_) => {
            prefetch_thumbnail(backend, key, local)
        }
        ImageTarget::Photo {
            expanded: false, ..
        }
        | ImageTarget::Avatar(_)
        | ImageTarget::Message(_) => load_cached(
            backend,
            key,
            cancelled,
            local.for_request(backend, &key.account),
        ),
        _ => bail!("Unsupported prefetch target"),
    }
}

/// Opportunistically decode an already available thumbnail; never start a download job.
pub(crate) fn prefetch_thumbnail(
    backend: &Backend,
    key: &ImageKey,
    local: &mut MediaCache,
) -> Result<Arc<Pixels>> {
    let id = match &key.target {
        ImageTarget::VideoThumbnail(id) | ImageTarget::LinkThumbnail(id) => id,
        _ => bail!("Not a thumbnail"),
    };
    let identity = media_identity(backend, key)?;
    still::load(
        backend,
        key,
        &identity,
        local.for_request(backend, &key.account),
        |_| {
            #[derive(Deserialize)]
            struct Assets {
                items: Vec<Asset>,
            }
            let assets: Assets = backend.message_media(&key.account, id)?;
            let asset =
                available_asset(&assets.items, "thumbnail").context("Thumbnail not available")?;
            let bytes = backend.thumbnail_bytes(&key.account, &asset.id)?;
            decoded::shared(backend, key, &bytes)
        },
    )
}
fn decode_photo(bytes: &[u8], expanded: bool) -> Result<Pixels> {
    decode_with_limits(
        bytes,
        false,
        if expanded { 2048 } else { 640 },
        8192,
        128 * 1024 * 1024,
    )
}
/// Bound dimensions, decoded frame count and retained pixels independently of
/// compressed size. Idle picker tiles use only the first frame; hovered tiles
/// and message stickers decode animation lazily within the same pixel budget.
pub fn decode(bytes: &[u8], animated: bool) -> Result<Pixels> {
    let edge = if animated { 192 } else { 112 };
    decode_bounded(bytes, animated, edge)
}
pub(crate) fn decode_qr(bytes: &[u8]) -> Result<Pixels> {
    decode_bounded(bytes, false, 2048)
}
fn decode_bounded(bytes: &[u8], animated: bool, edge: u32) -> Result<Pixels> {
    decode_with_limits(bytes, animated, edge, 2048, 32 * 1024 * 1024)
}
fn decode_with_limits(
    bytes: &[u8],
    animated: bool,
    edge: u32,
    max_dimension: u32,
    max_alloc: u64,
) -> Result<Pixels> {
    let started = std::time::Instant::now();
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(max_dimension);
    limits.max_image_height = Some(max_dimension);
    limits.max_alloc = Some(max_alloc);
    let format = image::guess_format(bytes)?;
    let source: Box<dyn Iterator<Item = image::ImageResult<Frame>>> = match format {
        image::ImageFormat::Gif => {
            let mut decoder = GifDecoder::new(Cursor::new(bytes))?;
            decoder.set_limits(limits)?;
            Box::new(decoder.into_frames())
        }
        image::ImageFormat::WebP => {
            let mut decoder = WebPDecoder::new(Cursor::new(bytes))?;
            decoder.set_limits(limits)?;
            Box::new(decoder.into_frames())
        }
        _ => {
            let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
            reader.limits(limits);
            Box::new(std::iter::once(Ok(Frame::new(
                reader.decode()?.into_rgba8(),
            ))))
        }
    };
    let mut frames = Vec::new();
    let mut size = 0;
    let mut still_only = false;
    for frame in source {
        let frame = frame?;
        let (width, height) = frame.buffer().dimensions();
        let divisor = width.max(height).max(edge);
        let mut pixels = image::imageops::thumbnail(
            frame.buffer(),
            (width * edge / divisor).max(1),
            (height * edge / divisor).max(1),
        );
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        size += pixels.len();
        if size > 32 * 1024 * 1024 || frames.len() >= 200 {
            still_only = true;
            frames.truncate(1);
            break;
        }
        frames.push(Frame::from_parts(pixels, 0, 0, frame.delay()));
        if !animated {
            break;
        }
    }
    if frames.is_empty() {
        bail!("Sticker image could not be decoded");
    }
    log::debug!(
        "image decode bytes={} frames={} edge={edge} elapsed_us={}",
        bytes.len(),
        frames.len(),
        started.elapsed().as_micros()
    );
    Ok(Pixels::from_frames(frames, still_only))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn gif() -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut bytes);
            let frames = [image::Rgba([255, 0, 0, 255]), image::Rgba([0, 255, 0, 255])]
                .into_iter()
                .map(|color| {
                    Frame::from_parts(
                        image::RgbaImage::from_pixel(600, 300, color),
                        0,
                        0,
                        image::Delay::from_numer_denom_ms(90, 1),
                    )
                });
            encoder.encode_frames(frames).unwrap();
        }
        bytes
    }
    #[test]
    fn concurrent_message_decodes_share_only_matching_content_scope_and_profile() {
        let backend = Backend::stub(|_, _| panic!());
        let bytes = gif();
        let key = ImageKey {
            account: "decode-test".into(),
            target: ImageTarget::Message("first".into()),
            animated: true,
        };
        let barrier = std::sync::Barrier::new(4);
        let results = thread::scope(|scope| {
            let jobs: Vec<_> = (0..4)
                .map(|id| {
                    let mut alias = key.clone();
                    alias.target = ImageTarget::Message(id.to_string());
                    let (backend, bytes, barrier) = (&backend, &bytes, &barrier);
                    scope.spawn(move || {
                        barrier.wait();
                        decoded::shared(backend, &alias, bytes).unwrap()
                    })
                })
                .collect();
            jobs.into_iter()
                .map(|j| j.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert!(results.iter().all(|p| Arc::ptr_eq(p, &results[0])));
        let mut picker = key.clone();
        picker.target = ImageTarget::Sticker(StickerSource::Saved {
            sticker_id: "saved".into(),
        });
        assert!(Arc::ptr_eq(
            &decoded::shared(&backend, &picker, &bytes).unwrap(),
            &results[0]
        ));
        picker.animated = false;
        let still = decoded::shared(&backend, &picker, &bytes).unwrap();
        assert_eq!(still.frames.len(), 1);
        assert_eq!(results[0].frames.len(), 2);
        let other = ImageKey {
            account: "other".into(),
            ..key.clone()
        };
        assert!(!Arc::ptr_eq(
            &decoded::shared(&backend, &other, &bytes).unwrap(),
            &results[0]
        ));
        let weak = Arc::downgrade(&results[0]);
        drop(results);
        assert!(weak.upgrade().is_none());
        assert!(decoded::shared(&backend, &key, b"bad").is_err());
    }
    #[test]
    #[ignore = "release-mode SQLite and decode timing probe"]
    fn display_size_workload() {
        fn sample<T>(name: &str, mut work: impl FnMut() -> T) {
            let mut timings = Vec::new();
            for _ in 0..31 {
                let started = Instant::now();
                std::hint::black_box(work());
                timings.push(started.elapsed());
            }
            timings.sort();
            eprintln!(
                "media probe {name} median={:?} p95={:?}",
                timings[15], timings[29]
            );
        }
        let mut bytes = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut bytes);
            let mut state = 123u32;
            for _ in 0..64 {
                let image = image::RgbaImage::from_fn(256, 224, |_, _| {
                    state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                    image::Rgba([((state >> 28) * 17) as u8, 80, 100, 255])
                });
                encoder.encode_frame(Frame::new(image)).unwrap();
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("probe.sqlite3");
        let mut cache = cache::Cache::open(&path).unwrap();
        cache.write("original", &bytes).unwrap();
        for animated in [false, true] {
            let name = if animated { "animation" } else { "tile" };
            let pixels = Arc::new(decode(&bytes, animated).unwrap());
            let frame_len = pixels.frames[0].as_bytes(0).unwrap().len();
            let raw: Vec<u8> = pixels
                .frames
                .iter()
                .flat_map(|frame| frame.as_bytes(0).unwrap().iter().copied())
                .collect();
            cache.write(name, &raw).unwrap();
            eprintln!(
                "media probe {name} original={} raw={} frames={}",
                bytes.len(),
                raw.len(),
                pixels.frames.len()
            );
            // Warm OS caches. Exclude GPUI upload from all three paths.
            let memory = std::collections::HashMap::from([(name, pixels.clone())]);
            sample(&format!("{name} RAM lookup"), || {
                memory[std::hint::black_box(name)].clone()
            });
            sample(&format!("{name} SQLite original + decode"), || {
                decode(&cache.read("original").unwrap().unwrap(), animated).unwrap()
            });
            sample(&format!("{name} SQLite raw + frame copies"), || {
                let data = cache.read(name).unwrap().unwrap();
                data.chunks_exact(frame_len)
                    .zip(&pixels.frames)
                    .map(|(chunk, frame)| {
                        let (w, h) = pixels.dimensions();
                        Frame::from_parts(
                            image::RgbaImage::from_raw(w, h, chunk.to_vec()).unwrap(),
                            0,
                            0,
                            frame.delay(0),
                        )
                    })
                    .collect::<Vec<_>>()
            });
        }
    }

    #[test]
    fn render_handles_take_ownership_of_decoded_buffers() {
        let frame = Frame::new(image::RgbaImage::new(32, 16));
        let buffer = frame.buffer().as_ptr();
        let pixels = Pixels::from_frames(vec![frame], false);
        assert_eq!(pixels.frames[0].as_bytes(0).unwrap().as_ptr(), buffer);
        assert_eq!(pixels.bytes, 32 * 16 * 4);
    }

    #[test]
    fn tile_is_one_small_frame_and_preview_preserves_animation_timing() {
        let bytes = gif();
        let tile = decode(&bytes, false).unwrap();
        let preview = decode(&bytes, true).unwrap();
        assert_eq!(tile.frames.len(), 1);
        assert_eq!(tile.dimensions(), (112, 56));
        assert_eq!(preview.frames.len(), 2);
        assert_eq!(preview.dimensions(), (192, 96));
        assert_eq!(preview.frames[0].delay(0).numer_denom_ms(), (90, 1));
        assert_eq!(
            preview.frames[0].as_bytes(0).unwrap()[..4],
            [0, 0, 255, 255]
        );
    }
    #[test]
    fn malformed_or_oversized_images_are_rejected() {
        assert!(decode(b"not an image", true).is_err());
        let image = image::RgbaImage::new(2049, 1);
        let mut bytes = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        assert!(decode(bytes.get_ref(), true).is_err());
    }
    #[test]
    fn photos_keep_more_detail_than_stickers_and_bound_expanded_pixels() {
        let mut bytes = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            3000,
            1500,
            image::Rgb([240, 100, 30]),
        ))
        .write_to(&mut bytes, image::ImageFormat::Png)
        .unwrap();
        assert!(decode(bytes.get_ref(), false).is_err());
        let inline = decode_photo(bytes.get_ref(), false).unwrap();
        let expanded = decode_photo(bytes.get_ref(), true).unwrap();
        assert_eq!(inline.dimensions(), (640, 320));
        assert_eq!(expanded.dimensions(), (2048, 1024));
        assert_eq!(
            inline.frames[0].as_bytes(0).unwrap()[..4],
            [30, 100, 240, 255]
        );
        assert!(expanded.bytes <= 2048 * 2048 * 4);
        assert!(decode_photo(b"invalid image", true).is_err());
    }
    #[test]
    fn photos_choose_available_quality_without_using_a_thumbnail_as_standard() {
        let assets: Vec<Asset> = serde_json::from_value(json!([
            {"id":"thumb","state":"available","variant":"thumbnail"},
            {"id":"original","state":"pending","variant":"original"},
            {"id":"standard","state":"available","variant":"standard"}
        ]))
        .unwrap();
        assert_eq!(available_asset(&assets, "best").unwrap().id, "standard");
        assert_eq!(available_asset(&assets, "standard").unwrap().id, "standard");
        assert!(available_asset(&assets[..2], "standard").is_none());
    }
    #[test]
    fn avatars_use_account_scoped_backend_bytes_and_bound_decoded_size() {
        let backend = Backend::stub(|name, args| {
            assert_eq!(name, "avatar");
            assert_eq!(args, json!({"account":"fixture", "id":"peer"}));
            let mut bytes = Cursor::new(Vec::new());
            image::DynamicImage::new_rgb8(640, 640)
                .write_to(&mut bytes, image::ImageFormat::Png)
                .unwrap();
            Ok(json!(bytes.into_inner()))
        });
        let key = ImageKey {
            account: "fixture".into(),
            target: ImageTarget::Avatar("peer".into()),
            animated: false,
        };
        let stopped = std::sync::atomic::AtomicBool::new(false);
        let pixels = load(&backend, &key, &stopped).unwrap();
        assert_eq!(pixels.frames.len(), 1);
        assert_eq!(pixels.dimensions(), (96, 96));
        let missing = Backend::stub(|_, _| bail!("media_not_cached"));
        assert!(load(&missing, &key, &stopped).is_err());
    }
    #[test]
    fn persistent_reference_serves_animation_without_asset_discovery() {
        let directory = tempfile::tempdir().unwrap();
        let mut cache = cache::Cache::open(&directory.path().join("images.sqlite3")).unwrap();
        let mut key = ImageKey {
            account: "fixture".into(),
            target: ImageTarget::Sticker(StickerSource::Saved {
                sticker_id: "one".into(),
            }),
            animated: false,
        };
        let bytes = gif();
        let backend = Backend::stub(move |name, args| {
            assert_eq!(name, "media_content");
            assert_eq!(args["id"], "local");
            Ok(json!(bytes))
        });
        let identity =
            serde_json::to_string(&(backend.cache_namespace(), &key.account, &key.target)).unwrap();
        cache.write(&identity, br#"["local",false]"#).unwrap();
        let stopped = std::sync::atomic::AtomicBool::new(false);
        assert_eq!(
            load_cached(&backend, &key, &stopped, Some(&mut cache))
                .unwrap()
                .frames
                .len(),
            1
        );
        key.animated = true;
        assert_eq!(
            load_cached(&backend, &key, &stopped, Some(&mut cache))
                .unwrap()
                .frames
                .len(),
            2
        );
    }
    #[test]
    fn link_preview_downloads_only_the_thumbnail_and_reuses_display_pixels() {
        let downloaded = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let status = downloaded.clone();
        let backend = Backend::stub(move |name, args| match name {
            "message_media" => Ok(json!({"items":[
                {"id":"video","state":"available","variant":"standard","contentType":"video/mp4"},
                {"id":"thumb","state":if status.load(std::sync::atomic::Ordering::Acquire) {"available"} else {"remote"},"variant":"thumbnail","contentType":"image/png"}
            ]})),
            "download_message_media" => {
                assert_eq!(args["quality"], "thumbnail");
                status.store(true, std::sync::atomic::Ordering::Release);
                Ok(json!({"id":"download","state":"available"}))
            }
            "media_content" => {
                assert_eq!(args["id"], "thumb");
                let mut bytes = Cursor::new(Vec::new());
                image::DynamicImage::ImageRgb8(image::RgbImage::new(640, 400))
                    .write_to(&mut bytes, image::ImageFormat::Png)
                    .unwrap();
                Ok(json!(bytes.into_inner()))
            }
            _ => panic!("Unexpected link thumbnail request: {name}"),
        });
        let key = ImageKey {
            account: "fixture".into(),
            target: ImageTarget::LinkThumbnail("card".into()),
            animated: false,
        };
        let directory = tempfile::tempdir().unwrap();
        let mut cache = cache::Cache::open(&directory.path().join("images.sqlite3")).unwrap();
        let stopped = std::sync::atomic::AtomicBool::new(false);
        let pixels = load_cached(&backend, &key, &stopped, Some(&mut cache)).unwrap();
        assert_eq!(pixels.dimensions(), (320, 200));
        assert!(downloaded.load(std::sync::atomic::Ordering::Acquire));
        let offline = Backend::stub(|name, _| panic!("warm still requested {name}"));
        assert!(load_cached(&offline, &key, &stopped, Some(&mut cache)).is_ok());
    }
    #[test]
    fn thumbnail_cache_ignores_legacy_and_other_store_references() {
        let mut encoded = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::new(32, 24))
            .write_to(&mut encoded, image::ImageFormat::Jpeg)
            .unwrap();
        let thumbnail = encoded.into_inner();
        let remote_thumbnail = thumbnail.clone();
        let backend = Backend::stub(move |name, args| match name {
            "message_media" => Ok(json!({"items": [
                {"id":"thumb", "state":"available", "variant":"thumbnail", "contentType":"image/jpeg"}
            ]})),
            "media_content" => {
                assert_eq!(args["id"], "thumb");
                Ok(json!(remote_thumbnail))
            }
            _ => panic!("Unexpected thumbnail request: {name}"),
        });
        let key = ImageKey {
            account: "preview".into(),
            target: ImageTarget::LinkThumbnail("card".into()),
            animated: false,
        };
        let directory = tempfile::tempdir().unwrap();
        let mut cache = cache::Cache::open(&directory.path().join("images.sqlite3")).unwrap();
        // Both lookup stages used to trust references from unrelated workspaces.
        for identity in [
            serde_json::to_string(&(&key.account, &key.target)).unwrap(),
            serde_json::to_string(&("asset", &key.account, "thumb", false)).unwrap(),
            serde_json::to_string(&("other-store", &key.account, &key.target)).unwrap(),
            serde_json::to_string(&("other-store", "asset", &key.account, "thumb", false)).unwrap(),
        ] {
            cache.write(&identity, br#"["wrong",true]"#).unwrap();
        }
        let stopped = std::sync::atomic::AtomicBool::new(false);
        let actual = load_cached(&backend, &key, &stopped, Some(&mut cache)).unwrap();
        let expected = decode_for_key(&thumbnail, &key).unwrap();
        assert_eq!(
            actual.frames[0].as_bytes(0).unwrap(),
            expected.frames[0].as_bytes(0).unwrap()
        );
        let identity =
            serde_json::to_string(&(backend.cache_namespace(), &key.account, &key.target)).unwrap();
        assert_eq!(
            cache.read(&identity).unwrap().unwrap(),
            br#"["thumb",false]"#
        );
    }

    #[test]
    fn stale_reference_is_replaced_but_transient_failures_do_not_start_transfers() {
        let dir = tempfile::tempdir().unwrap();
        let mut cache = cache::Cache::open(dir.path()).unwrap();
        let key = ImageKey {
            account: "fixture".into(),
            target: ImageTarget::Message("m".into()),
            animated: true,
        };
        let stopped = std::sync::atomic::AtomicBool::new(false);
        let offline = Backend::stub(|name, _| {
            assert_eq!(name, "media_content");
            bail!("unavailable transport")
        });
        let identity =
            serde_json::to_string(&(offline.cache_namespace(), &key.account, &key.target)).unwrap();
        cache.write(&identity, br#"["old",false]"#).unwrap();
        assert!(load_cached(&offline, &key, &stopped, Some(&mut cache)).is_err());
        let bytes = gif();
        let backend = Backend::stub(move |name, args| match name {
            "media_content" if args["id"] == "old" => bail!("media_not_cached"),
            "message_media" => Ok(
                json!({"items":[{"id":"replacement","state":"available","variant":"original","contentType":"image/gif"}]}),
            ),
            "media_content" => Ok(json!(bytes)),
            _ => panic!("Unexpected transfer {name}"),
        });
        load_cached(&backend, &key, &stopped, Some(&mut cache)).unwrap();
        assert_eq!(
            cache.read(&identity).unwrap().unwrap(),
            br#"["replacement",false]"#
        );
    }

    #[test]
    fn missing_link_thumbnail_does_not_start_a_download() {
        let backend = Backend::stub(|name, _| match name {
            "message_media" => Ok(json!({"items":[]})),
            _ => panic!("Missing thumbnail requested backend: {name}"),
        });
        let key = ImageKey {
            account: "fixture".into(),
            target: ImageTarget::LinkThumbnail("card".into()),
            animated: false,
        };
        assert!(load(&backend, &key, &std::sync::atomic::AtomicBool::new(false)).is_err());
    }
    #[test]
    fn cached_original_does_not_acquire_an_unavailable_thumbnail() {
        let backend = Backend::stub(|name, args| {
            assert_eq!(args["account"], "fixture");
            match name {
                "sticker" => Ok(
                    json!({"id":"one","original":{"id":"original","state":"available","contentType":"image/png"},"thumbnail":{"id":"thumbnail","state":"remote"}}),
                ),
                "media_content" => {
                    assert_eq!(args["id"], "original");
                    let mut bytes = Cursor::new(Vec::new());
                    image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
                        32,
                        32,
                        image::Rgba([255, 0, 0, 255]),
                    ))
                    .write_to(&mut bytes, image::ImageFormat::Png)
                    .unwrap();
                    Ok(json!(bytes.into_inner()))
                }
                _ => panic!("Unexpected media acquisition: {name}"),
            }
        });
        let key = ImageKey {
            account: "fixture".into(),
            target: ImageTarget::Sticker(StickerSource::Saved {
                sticker_id: "one".into(),
            }),
            animated: false,
        };
        let pixels = load(&backend, &key, &std::sync::atomic::AtomicBool::new(false)).unwrap();
        assert_eq!(pixels.dimensions(), (32, 32));
    }
    #[test]
    fn video_preview_downloads_only_the_thumbnail_and_reuses_display_pixels() {
        let downloaded = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let status = downloaded.clone();
        let backend = Backend::stub(move |name, args| match name {
            "message_media" => Ok(json!({"items":[
                {"id":"video","state":"available","variant":"normal","contentType":"video/mp4"},
                {"id":"thumb","state":if status.load(std::sync::atomic::Ordering::Acquire) {"available"} else {"remote"},"variant":"thumbnail","contentType":"image/png"}
            ]})),
            "download_message_media" => {
                assert_eq!(args["quality"], "thumbnail");
                status.store(true, std::sync::atomic::Ordering::Release);
                Ok(json!({"id":"download","state":"available"}))
            }
            "media_content" => {
                assert_eq!(args["id"], "thumb");
                let mut bytes = Cursor::new(Vec::new());
                image::DynamicImage::ImageRgb8(image::RgbImage::new(640, 400))
                    .write_to(&mut bytes, image::ImageFormat::Png)
                    .unwrap();
                Ok(json!(bytes.into_inner()))
            }
            _ => panic!("Unexpected link thumbnail request: {name}"),
        });
        let key = ImageKey {
            account: "fixture".into(),
            target: ImageTarget::VideoThumbnail("card".into()),
            animated: false,
        };
        let directory = tempfile::tempdir().unwrap();
        let mut cache = cache::Cache::open(&directory.path().join("images.sqlite3")).unwrap();
        let stopped = std::sync::atomic::AtomicBool::new(false);
        let pixels = load_cached(&backend, &key, &stopped, Some(&mut cache)).unwrap();
        assert_eq!(pixels.dimensions(), (320, 200));
        assert!(downloaded.load(std::sync::atomic::Ordering::Acquire));
        let offline = Backend::stub(|name, _| panic!("warm still requested {name}"));
        assert!(load_cached(&offline, &key, &stopped, Some(&mut cache)).is_ok());
    }
}

#[cfg(test)]
mod persistent_sticker_tests {
    use super::*;

    #[test]
    fn hover_after_reopen_uses_local_content_without_repeating_sticker_discovery() {
        let mut bytes = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut bytes);
            encoder
                .encode_frames(
                    [image::Rgba([255, 0, 0, 255]), image::Rgba([0, 255, 0, 255])].map(|color| {
                        Frame::from_parts(
                            image::RgbaImage::from_pixel(32, 32, color),
                            0,
                            0,
                            image::Delay::from_numer_denom_ms(90, 1),
                        )
                    }),
                )
                .unwrap();
        }
        let original = bytes.clone();
        let backend = Backend::stub(move |name, _| match name {
            "sticker" => Ok(
                json!({"id":"stable", "original":{"id":"asset", "state":"available", "contentType":"image/gif"}}),
            ),
            "media_content" => Ok(json!(original)),
            _ => panic!("Unexpected sticker request: {name}"),
        });
        let key = ImageKey {
            account: "fixture".into(),
            target: ImageTarget::Sticker(StickerSource::Pack {
                pack_id: "stable-pack".into(),
                sticker_id: "stable".into(),
            }),
            animated: false,
        };
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("images.sqlite3");
        let stopped = std::sync::atomic::AtomicBool::new(false);
        let mut cache = cache::Cache::open(&path).unwrap();
        assert_eq!(
            load_cached(&backend, &key, &stopped, Some(&mut cache))
                .unwrap()
                .frames
                .len(),
            1
        );
        drop(cache);
        let offline = Backend::stub(move |name, args| {
            assert_eq!(name, "media_content");
            assert_eq!(args["id"], "asset");
            Ok(json!(bytes))
        });
        let mut cache = cache::Cache::open(&path).unwrap();
        let animated = ImageKey {
            animated: true,
            ..key.clone()
        };
        let pixels = load_cached(&offline, &animated, &stopped, Some(&mut cache)).unwrap();
        assert_eq!(pixels.frames.len(), 2);
        assert_ne!(
            pixels.frames[0].as_bytes(0).unwrap(),
            pixels.frames[1].as_bytes(0).unwrap()
        );
        assert_eq!(
            load_cached(&offline, &key, &stopped, Some(&mut cache))
                .unwrap()
                .frames
                .len(),
            1
        );
    }
}
