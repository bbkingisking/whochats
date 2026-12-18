use super::*;
use crate::stickers::ImageTarget;
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Bucket {
    Avatar,
    Tile,
    Preview,
    Conversation,
}
impl Bucket {
    fn of(key: &ImageKey) -> Self {
        match key.target {
            ImageTarget::Avatar(_) => Self::Avatar,
            ImageTarget::Sticker(_) if key.animated => Self::Preview,
            ImageTarget::Sticker(_) => Self::Tile,
            _ => Self::Conversation,
        }
    }
    fn limits(self) -> (usize, usize) {
        const MIB: usize = 1024 * 1024;
        match self {
            Self::Avatar => (96, 4 * MIB),
            Self::Tile => (224, 12 * MIB),
            Self::Preview => (16, 32 * MIB),
            Self::Conversation => (128, 48 * MIB),
        }
    }
    fn usage(self, images: &HashMap<ImageKey, ImageLoad>) -> (usize, usize) {
        let mut unique = std::collections::HashSet::new();
        let mut count = 0;
        let mut bytes = 0;
        for (key, image) in images {
            if Self::of(key) != self || matches!(image, ImageLoad::Loading) {
                continue;
            }
            count += 1;
            if let ImageLoad::Ready(p) = image
                && unique.insert(Arc::as_ptr(&p.pixels))
            {
                bytes += p.bytes;
            }
        }
        (count, bytes)
    }
}

impl Snapshot {
    pub(super) fn store_image(&mut self, key: ImageKey, result: Result<Arc<Pixels>, String>) {
        let bucket = Bucket::of(&key);
        let images = Arc::make_mut(&mut self.sticker_images);
        images.insert(
            key,
            match result {
                Ok(image) => ImageLoad::Ready(image.into()),
                Err(error) => ImageLoad::Failed(error),
            },
        );
        let (max_count, max_bytes) = bucket.limits();
        loop {
            let (entries, bytes) = bucket.usage(images);
            if entries <= max_count && bytes <= max_bytes {
                log::debug!("image resident bucket={bucket:?} entries={entries} bytes={bytes}");
                break;
            }
            let victim = images
                .iter()
                .filter(|(k, _)| Bucket::of(k) == bucket)
                .filter_map(|(k, image)| match image {
                    ImageLoad::Ready(image) => Some((image.last_use(), k)),
                    ImageLoad::Failed(_) => Some((0, k)),
                    ImageLoad::Loading => None,
                })
                .min_by_key(|(stamp, _)| *stamp)
                .map(|(_, key)| key.clone());
            let Some(victim) = victim else { break };
            let reason = if bytes > max_bytes {
                "bytes"
            } else {
                "entries"
            };
            log::debug!(
                "image memory eviction bucket={bucket:?} reason={reason} entries={entries} bytes={bytes}"
            );
            images.remove(&victim);
        }
    }
}

impl Worker {
    pub(super) fn sticker_collection(&mut self, collection: String) -> Result<()> {
        log::debug!(
            "Requesting sticker collection (tabs={})",
            self.view.stickers.collections().len()
        );
        let account = self
            .view
            .account
            .as_ref()
            .ok_or(Error::NoAccount)?
            .id
            .clone();
        let backend = self.backend()?.clone();
        Arc::make_mut(&mut self.view.sticker_images)
            .retain(|_, image| !matches!(image, ImageLoad::Failed(_)));
        let collections = self.view.stickers.collections();
        self.view.stickers = Library::Loading {
            collections: collections.clone(),
            collection: collection.clone(),
        };
        self.collection_loader.request(CollectionJob {
            backend,
            account,
            collection,
            collections,
        });
        Ok(())
    }
    pub(super) fn finish_collection(&mut self) {
        if let Some((account, library)) = self.collection_loader.poll()
            && self.view.account.as_ref().is_some_and(|a| a.id == account)
            && matches!(&self.view.stickers, Library::Loading { collection, .. }
                if Some(collection.as_str()) == library.collection())
        {
            match &library {
                Library::Ready { items, .. } => {
                    log::debug!("Sticker collection ready (items={})", items.len())
                }
                Library::Failed { .. } => log::warn!("Sticker collection load failed"),
                _ => {}
            }
            self.view.stickers = library;
        }
    }
    pub(super) fn open_video(&mut self, key: ImageKey) -> Result<()> {
        if !matches!(&key.target, ImageTarget::VideoThumbnail(_)) {
            return Err(Error::NotVideo);
        }
        if self
            .view
            .account
            .as_ref()
            .is_none_or(|a| a.id != key.account)
            || self.view.opening_videos.contains(&key)
        {
            return Ok(());
        }
        self.media
            .as_ref()
            .ok_or(Error::MediaUnavailable)?
            .open_video(stickers::MediaRequest {
                backend: self
                    .backend
                    .as_ref()
                    .ok_or(Error::BackendUnavailable)?
                    .clone(),
                key: key.clone(),
            })
            .map_err(Error::Media)?;
        Arc::make_mut(&mut self.view.opening_videos).insert(key);
        Ok(())
    }
    pub(super) fn refresh_startup_avatars(&mut self) {
        let (Some(media), Some(backend), Some(account)) =
            (&self.media, &self.backend, &self.view.account)
        else {
            return;
        };
        self.stale_avatars.retain(|key| {
            key.account == account.id
                && self.view.sticker_images.contains_key(key)
                && media
                    .request(stickers::MediaRequest {
                        backend: backend.clone(),
                        key: key.clone(),
                    })
                    .is_err()
        });
    }
    pub(super) fn sticker_image(&mut self, key: ImageKey) -> Result<()> {
        log::trace!("Media image requested (animated={})", key.animated);
        if self
            .view
            .account
            .as_ref()
            .is_none_or(|a| a.id != key.account)
        {
            return Ok(());
        }
        match self.view.sticker_images.get(&key) {
            Some(ImageLoad::Loading) => {
                log::debug!("image request already pending");
                return Ok(());
            }
            Some(ImageLoad::Ready(image)) => {
                image.touch();
                log::debug!("image memory hit");
                return Ok(());
            }
            _ => log::debug!("image memory miss"),
        }
        let request = stickers::MediaRequest {
            backend: self
                .backend
                .as_ref()
                .ok_or(Error::BackendUnavailable)?
                .clone(),
            key: key.clone(),
        };
        Arc::make_mut(&mut self.view.sticker_images).insert(key.clone(), ImageLoad::Loading);
        if let Err(error) = self
            .media
            .as_ref()
            .ok_or(Error::MediaUnavailable)?
            .request(request)
        {
            self.sticker_image_finished(key, Err(error.to_string()));
        }
        Ok(())
    }
    pub(super) fn sticker_image_finished(
        &mut self,
        key: ImageKey,
        result: Result<Arc<Pixels>, String>,
    ) {
        if self
            .view
            .account
            .as_ref()
            .is_none_or(|a| a.id != key.account)
        {
            return;
        }
        if result.is_err()
            && matches!(key.target, ImageTarget::Avatar(_))
            && matches!(
                self.view.sticker_images.get(&key),
                Some(ImageLoad::Ready(_))
            )
        {
            log::debug!("Avatar refresh failed, retaining cached pixels");
            return;
        }
        self.view.store_image(key, result);
    }
    pub(super) fn admit_prefetched_image(&mut self, key: ImageKey, pixels: Arc<Pixels>) {
        let images = &self.view.sticker_images;
        if images.contains_key(&key) {
            return;
        }
        let bucket = Bucket::of(&key);
        let (count, bytes) = bucket.usage(images);
        let (max_count, max_bytes) = bucket.limits();
        if count < max_count && bytes + pixels.bytes <= max_bytes {
            self.sticker_image_finished(key, Ok(pixels));
        }
    }
}

impl Worker {
    pub(super) fn send_video(
        &mut self,
        thread: String,
        path: PathBuf,
        quality: crate::model::VideoSendQuality,
        reply: Option<crate::replies::Draft>,
        key: String,
        created_at: Option<String>,
    ) -> Result<()> {
        let account = self.view.account.clone().ok_or(Error::NoAccount)?;
        let mut content = SendContent::Video {
            reply,
            source_id: String::new(),
            filename: path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            local_path: Some(path.clone()),
            quality,
        };
        let result = (|| -> Result<String> {
            if !account.authenticated || account.connection != "online" {
                return Err(Error::VideoDisconnected);
            }
            if self.view.local.outbox.iter().any(|s| s.key == key) {
                return Err(Error::SendKeyExists);
            }
            let source = self
                .backend
                .as_ref()
                .ok_or(Error::BackendUnavailable)?
                .upload_video(&account.id, &path)?;
            Ok(source["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or(Error::MissingUploadId)?
                .to_owned())
        })();
        match result {
            Ok(id) => {
                if let SendContent::Video { source_id, .. } = &mut content {
                    *source_id = id;
                }
                self.send_content(thread, content, key, created_at)
            }
            Err(error) => {
                self.view.local.begin_content_at(
                    &account.id,
                    &thread,
                    content,
                    key.clone(),
                    created_at,
                )?;
                self.view
                    .local
                    .resolve(&key, SendStage::Failed(error.to_string()));
                self.save()
            }
        }
    }
    pub(super) fn send_image(
        &mut self,
        thread: String,
        path: PathBuf,
        reply: Option<crate::replies::Draft>,
        key: String,
        created_at: Option<String>,
    ) -> Result<()> {
        self.send_image_owned(thread, path, reply, key, created_at, None)
    }
    pub(super) fn send_image_owned(
        &mut self,
        thread: String,
        path: PathBuf,
        reply: Option<crate::replies::Draft>,
        key: String,
        created_at: Option<String>,
        staged: Option<crate::attachments::StagedImage>,
    ) -> Result<()> {
        use std::io::Read;
        let account = self.view.account.clone().ok_or(Error::NoAccount)?;
        let filename = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        self.view.local.begin_content_at(
            &account.id,
            &thread,
            SendContent::Image {
                reply,
                source_id: String::new(),
                filename,
                local_path: Some(path.clone()),
            },
            key.clone(),
            created_at,
        )?;
        if let Some(image) = &staged {
            self.view.local.outbox.last_mut().unwrap().staged_image = Some(path.clone());
            // Even a persistence error keeps the in-memory recovery record usable.
            image.retain_for_recovery();
        }
        if let Err(error) = self.save() {
            self.view
                .local
                .resolve(&key, SendStage::Failed("Could not save photo send".into()));
            return Err(error);
        }
        let result = (|| -> Result<String> {
            if !account.authenticated || account.connection != "online" {
                return Err(Error::PhotoDisconnected);
            }
            let file = std::fs::File::open(&path).map_err(Error::OpenPhoto)?;
            if !file.metadata()?.is_file() {
                return Err(Error::NotImageFile);
            }
            let mut bytes = Vec::new();
            file.take(8 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
            if bytes.len() > 8 * 1024 * 1024 {
                return Err(Error::PhotoTooLarge);
            }
            let mime = match image::guess_format(&bytes)? {
                image::ImageFormat::Png => "image/png",
                image::ImageFormat::Jpeg => "image/jpeg",
                image::ImageFormat::WebP => "image/webp",
                _ => return Err(Error::UnsupportedImage),
            };
            let source = self
                .backend
                .as_ref()
                .ok_or(Error::BackendUnavailable)?
                .upload_image(&account.id, bytes, mime)?;
            Ok(source["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or(Error::MissingUploadId)?
                .to_owned())
        })();
        match result {
            Ok(source_id) => {
                let send = self
                    .view
                    .local
                    .outbox
                    .iter_mut()
                    .find(|send| send.key == key)
                    .unwrap();
                let SendContent::Image { source_id: id, .. } = &mut send.content else {
                    unreachable!()
                };
                *id = source_id;
                let content = send.content.clone();
                self.submit_content(thread, content, key)
            }
            Err(error) => {
                self.view
                    .local
                    .resolve(&key, SendStage::Failed(error.to_string()));
                self.save()
            }
        }
    }
}

impl Worker {
    pub(super) fn prepare_save(&mut self, mut save: stickers::save::Save) -> Result<()> {
        use stickers::save::Phase;
        if !save.valid(&self.view)
            || self.view.media_save.as_ref().is_some_and(|s| {
                matches!(
                    s.phase,
                    Phase::Preparing | Phase::Ready(_) | Phase::Choosing(_) | Phase::Saving
                )
            })
        {
            return Ok(());
        }
        save.phase = Phase::Preparing;
        let result = self
            .media
            .as_ref()
            .ok_or(Error::MediaUnavailable)?
            .prepare_save(
                stickers::MediaRequest {
                    backend: self
                        .backend
                        .as_ref()
                        .ok_or(Error::BackendUnavailable)?
                        .clone(),
                    key: save.key.clone(),
                },
                save.id.clone(),
            );
        if let Err(error) = result {
            save.phase = Phase::Failed(error.to_string());
        }
        self.view.media_save = Some(save);
        Ok(())
    }
    pub(super) fn save_to(&mut self, id: String, path: PathBuf) -> Result<()> {
        use stickers::save::Phase;
        let Some(save) = &self.view.media_save else {
            return Ok(());
        };
        if save.id != id {
            return Ok(());
        }
        // Destination confirmation already validated the source in the UI.
        // A queued conversation switch must not discard that confirmed intent.
        let message_id = match &save.key.target {
            ImageTarget::Photo { message, .. } => message,
            ImageTarget::VideoThumbnail(id) => id,
            _ => return Ok(()),
        };
        let messages = if self.view.selected.as_ref() == Some(&save.thread) {
            Some(&self.view.messages)
        } else {
            self.view
                .cached_history
                .iter()
                .find(|h| h.thread == save.thread)
                .map(|h| &h.messages)
        };
        if self
            .view
            .account
            .as_ref()
            .is_none_or(|a| a.id != save.key.account)
            || messages.is_some_and(|messages| {
                messages
                    .iter()
                    .any(|m| &m.id == message_id && m.recall.is_some())
            })
        {
            self.view.media_save.as_mut().unwrap().phase =
                Phase::Failed("Source message is no longer available".into());
            return Ok(());
        }
        let Phase::Choosing(original) = &save.phase else {
            return Ok(());
        };
        let result =
            self.media
                .as_ref()
                .ok_or(Error::MediaUnavailable)?
                .save(id, original.clone(), path);
        self.view.media_save.as_mut().unwrap().phase = match result {
            Ok(()) => Phase::Saving,
            Err(error) => Phase::Failed(error.to_string()),
        };
        Ok(())
    }
}

struct CollectionJob {
    backend: Backend,
    account: String,
    collection: String,
    collections: Arc<Vec<stickers::Collection>>,
}
pub(super) struct CollectionLoader {
    wake: SyncSender<Command>,
    running: Option<(
        Receiver<(String, Library)>,
        Arc<std::sync::atomic::AtomicBool>,
    )>,
    pending: Option<CollectionJob>,
}
impl CollectionLoader {
    pub(super) fn new(wake: SyncSender<Command>) -> Self {
        Self {
            wake,
            running: None,
            pending: None,
        }
    }
    fn request(&mut self, job: CollectionJob) {
        if let Some((_, cancelled)) = &self.running {
            log::debug!("Superseding running sticker collection load");
            cancelled.store(true, std::sync::atomic::Ordering::Release);
        }
        self.pending = Some(job);
        self.poll();
    }
    fn poll(&mut self) -> Option<(String, Library)> {
        let mut result = None;
        if let Some((rx, cancelled)) = &self.running {
            match rx.try_recv() {
                Ok(value) => {
                    if !cancelled.load(std::sync::atomic::Ordering::Acquire) {
                        result = Some(value);
                    }
                    self.running = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => self.running = None,
                Err(mpsc::TryRecvError::Empty) => return None,
            }
        }
        if let Some(mut job) = self.pending.take() {
            let (tx, rx) = mpsc::sync_channel(1);
            let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop = cancelled.clone();
            let wake = self.wake.clone();
            self.running = Some((rx, cancelled));
            thread::spawn(move || {
                let started = Instant::now();
                log::debug!("Sticker collection load started");
                #[derive(serde::Deserialize)]
                struct Collections {
                    items: Vec<stickers::Collection>,
                }
                #[derive(serde::Deserialize)]
                struct Items {
                    items: Vec<stickers::Item>,
                }
                let result = (|| -> Result<Library> {
                    if job.collections.is_empty() {
                        let tabs: Collections = job.backend.collections(&job.account)?;
                        job.collections = Arc::new(tabs.items);
                    }
                    if stop.load(std::sync::atomic::Ordering::Acquire) {
                        return Ok(Library::Empty);
                    }
                    let selected = job
                        .collections
                        .iter()
                        .find(|c| c.id == job.collection)
                        .ok_or(Error::CollectionUnavailable)?;
                    let items: Items = job
                        .backend
                        .sticker_items(&job.account, selected.pack_id.as_deref())?;
                    Ok(Library::Ready {
                        collections: job.collections.clone(),
                        collection: job.collection.clone(),
                        items: Arc::new(items.items),
                    })
                })();
                let library = result.unwrap_or_else(|error| Library::Failed {
                    collections: job.collections,
                    collection: job.collection,
                    error: error.to_string(),
                });
                log::debug!(
                    "Sticker collection load finished in {} ms (superseded={})",
                    started.elapsed().as_millis(),
                    stop.load(std::sync::atomic::Ordering::Acquire)
                );
                if tx.send((job.account, library)).is_ok() {
                    // A full queue already guarantees the worker will drain
                    // completions. Superseded jobs also wake the next tab.
                    let _ = wake.try_send(Command::CollectionReady);
                }
            });
        }
        result
    }
}
impl Drop for CollectionLoader {
    fn drop(&mut self) {
        if let Some((_, cancelled)) = &self.running {
            cancelled.store(true, std::sync::atomic::Ordering::Release);
        }
    }
}
