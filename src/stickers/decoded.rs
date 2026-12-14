//! Share decoded originals and restored display pixels within each profile. Weak references
//! leave retention to the worker cache and outstanding UI snapshots.
use super::*;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{
        LazyLock, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

#[derive(Clone, Copy, Debug, Hash, Eq, PartialEq)]
pub(super) enum Profile {
    Avatar,
    Tile,
    Animation,
    Thumbnail,
    Photo(bool),
}

impl ImageKey {
    pub(super) fn profile(&self) -> Profile {
        match self.target {
            ImageTarget::Avatar(_) => Profile::Avatar,
            ImageTarget::Photo { expanded, .. } => Profile::Photo(expanded),
            ImageTarget::LinkThumbnail(_) | ImageTarget::VideoThumbnail(_) => Profile::Thumbnail,
            _ if self.animated => Profile::Animation,
            _ => Profile::Tile,
        }
    }
}

type Slot = Arc<Mutex<Weak<Pixels>>>;
type Index = HashMap<([u8; 32], Profile), Slot>;
static INDEX: LazyLock<Mutex<Index>> = LazyLock::new(Default::default);
static SALT: LazyLock<uuid::Uuid> = LazyLock::new(uuid::Uuid::new_v4);

pub(super) fn shared(backend: &Backend, key: &ImageKey, bytes: &[u8]) -> Result<Arc<Pixels>> {
    intern(backend, key, b"source", bytes, || {
        decode_for_key(bytes, key).map(Arc::new)
    })
}

pub(super) fn intern(
    backend: &Backend,
    key: &ImageKey,
    domain: &[u8],
    identity: &[u8],
    create: impl FnOnce() -> Result<Arc<Pixels>>,
) -> Result<Arc<Pixels>> {
    let mut hash = Sha256::new();
    hash.update(domain);
    hash.update(SALT.as_bytes());
    for scope in [backend.cache_namespace(), &key.account] {
        hash.update(scope.len().to_le_bytes());
        hash.update(scope.as_bytes());
    }
    hash.update(identity);
    let digest: [u8; 32] = hash.finalize().into();
    let tag = u64::from_le_bytes(digest[..8].try_into().unwrap());
    let profile = key.profile();
    let slot = {
        let mut index = INDEX.lock().unwrap();
        index.retain(|_, slot| {
            Arc::strong_count(slot) > 1 || slot.lock().unwrap().strong_count() > 0
        });
        index.entry((digest, profile)).or_default().clone()
    };
    let start = Instant::now();
    let mut cached = slot.lock().unwrap();
    if let Some(pixels) = cached.upgrade() {
        log::debug!(
            "image reuse content={tag:016x} profile={profile:?} wait_us={}",
            start.elapsed().as_micros()
        );
        return Ok(pixels);
    }
    let pixels = create()?;
    *cached = Arc::downgrade(&pixels);
    if domain == b"source" {
        log::debug!(
            "image decoded content={tag:016x} profile={profile:?} frames={} decoded_bytes={} elapsed_us={}",
            pixels.frames.len(),
            pixels.bytes,
            start.elapsed().as_micros()
        );
    }
    Ok(pixels)
}

pub(super) fn decode_for_key(bytes: &[u8], key: &ImageKey) -> Result<Pixels> {
    match key.profile() {
        Profile::Avatar => decode_bounded(bytes, false, 96),
        Profile::Photo(expanded) => decode_photo(bytes, expanded),
        Profile::Thumbnail => decode_bounded(bytes, false, 320),
        Profile::Tile => decode(bytes, false),
        Profile::Animation => decode(bytes, true),
    }
}

// Recency belongs to each reference, even when two messages share pixels.
// Cloned snapshots update the same stamp without queueing redraw commands.
static CLOCK: AtomicU64 = AtomicU64::new(1);
#[derive(Clone)]
pub struct CachedImage {
    pub pixels: Arc<Pixels>,
    accessed: Arc<AtomicU64>,
}
impl From<Arc<Pixels>> for CachedImage {
    fn from(pixels: Arc<Pixels>) -> Self {
        Self {
            pixels,
            accessed: Arc::new(AtomicU64::new(CLOCK.fetch_add(1, Ordering::Relaxed))),
        }
    }
}
impl CachedImage {
    pub fn touch(&self) {
        self.accessed
            .fetch_max(CLOCK.fetch_add(1, Ordering::Relaxed), Ordering::Relaxed);
    }
    pub(crate) fn last_use(&self) -> u64 {
        self.accessed.load(Ordering::Relaxed)
    }
}
impl std::ops::Deref for CachedImage {
    type Target = Pixels;
    fn deref(&self) -> &Pixels {
        &self.pixels
    }
}
