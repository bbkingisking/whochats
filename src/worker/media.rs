use super::*;
use crate::stickers::ImageTarget;
impl Worker {
    pub(super) fn sticker_collection(&mut self, collection: String) -> Result<()> {
        Arc::make_mut(&mut self.view.sticker_images)
            .retain(|_, image| !matches!(image, ImageLoad::Failed(_)));
        #[derive(serde::Deserialize)]
        struct Collections {
            items: Vec<stickers::Collection>,
        }
        #[derive(serde::Deserialize)]
        struct Items {
            items: Vec<stickers::Item>,
        }
        let result = (|| -> Result<Library> {
            let collections: Collections = self.backend()?.collections(
                &self
                    .view
                    .account
                    .as_ref()
                    .context("No account selected")?
                    .id,
            )?;
            let selected = collections
                .items
                .iter()
                .find(|c| c.id == collection)
                .context("Sticker collection is no longer available")?;
            let items: Items = if let Some(pack) = &selected.pack_id {
                self.backend()?.sticker_items(
                    &self
                        .view
                        .account
                        .as_ref()
                        .context("No account selected")?
                        .id,
                    Some(pack),
                )?
            } else {
                self.backend()?.sticker_items(
                    &self
                        .view
                        .account
                        .as_ref()
                        .context("No account selected")?
                        .id,
                    None,
                )?
            };
            Ok(Library::Ready {
                collections: Arc::new(collections.items),
                collection: collection.clone(),
                items: Arc::new(items.items),
            })
        })();
        self.view.stickers = match result {
            Ok(library) => library,
            Err(error) => Library::Failed {
                collection,
                error: error.to_string(),
            },
        };
        Ok(())
    }
    pub(super) fn open_video(&mut self, key: ImageKey) -> Result<()> {
        anyhow::ensure!(
            matches!(&key.target, ImageTarget::VideoThumbnail(_)),
            "Not a video message"
        );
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
            .context("Media worker unavailable")?
            .open_video(stickers::MediaRequest {
                backend: self
                    .backend
                    .as_ref()
                    .context("Backend unavailable")?
                    .clone(),
                key: key.clone(),
            })?;
        Arc::make_mut(&mut self.view.opening_videos).insert(key);
        Ok(())
    }
    pub(super) fn sticker_image(&mut self, key: ImageKey) -> Result<()> {
        if self
            .view
            .account
            .as_ref()
            .is_none_or(|a| a.id != key.account)
        {
            return Ok(());
        }
        if matches!(
            self.view.sticker_images.get(&key),
            Some(ImageLoad::Loading | ImageLoad::Ready(_))
        ) {
            return Ok(());
        }
        let request = stickers::MediaRequest {
            backend: self
                .backend
                .as_ref()
                .context("Backend unavailable")?
                .clone(),
            key: key.clone(),
        };
        Arc::make_mut(&mut self.view.sticker_images).insert(key.clone(), ImageLoad::Loading);
        if let Err(error) = self
            .media
            .as_ref()
            .context("Preview worker unavailable")?
            .request(request)
        {
            Arc::make_mut(&mut self.view.sticker_images)
                .insert(key, ImageLoad::Failed(error.to_string()));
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
        let images = Arc::make_mut(&mut self.view.sticker_images);
        self.image_order.retain(|old| old != &key);
        self.image_order.push_back(key.clone());
        images.insert(
            key,
            match result {
                Ok(image) => ImageLoad::Ready(image),
                Err(error) => ImageLoad::Failed(error),
            },
        );
        while images.len() > 128
            || images
                .values()
                .filter_map(|s| match s {
                    ImageLoad::Ready(p) => Some(p.bytes),
                    _ => None,
                })
                .sum::<usize>()
                > 96 * 1024 * 1024
        {
            let Some(old) = self.image_order.pop_front() else {
                break;
            };
            images.remove(&old);
        }
    }
}

impl Worker {
    pub(super) fn send_video(
        &mut self,
        thread: String,
        path: PathBuf,
        quality: wechat_core::media_types::VideoSendQuality,
        key: String,
    ) -> Result<()> {
        let account = self.view.account.clone().context("Backend unavailable")?;
        let mut content = SendContent::Video {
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
            anyhow::ensure!(
                account.authenticated && account.connection == "online",
                "WeChat is disconnected; video was not sent"
            );
            anyhow::ensure!(
                !self.view.local.outbox.iter().any(|s| s.key == key),
                "Send key already exists"
            );
            let source = self
                .backend
                .as_ref()
                .context("Backend unavailable")?
                .upload_video(&account.id, &path)?;
            Ok(source["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .context("Upload returned no source ID")?
                .to_owned())
        })();
        match result {
            Ok(id) => {
                if let SendContent::Video { source_id, .. } = &mut content {
                    *source_id = id;
                }
                self.send_content(thread, content, key)
            }
            Err(error) => {
                self.view
                    .local
                    .begin_content(&account.id, &thread, content, key.clone())?;
                self.view
                    .local
                    .resolve(&key, SendStage::Failed(error.to_string()));
                self.save()
            }
        }
    }
    pub(super) fn send_image(&mut self, thread: String, path: PathBuf, key: String) -> Result<()> {
        use std::io::Read;
        let account = self.view.account.clone().context("Backend unavailable")?;
        let filename = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let result = (|| -> Result<String> {
            anyhow::ensure!(
                account.authenticated && account.connection == "online",
                "WeChat is disconnected; photo was not sent"
            );
            anyhow::ensure!(
                !self.view.local.outbox.iter().any(|s| s.key == key),
                "Send key already exists"
            );
            let file = std::fs::File::open(&path).context("Cannot open photo")?;
            anyhow::ensure!(file.metadata()?.is_file(), "Choose an image file");
            let mut bytes = Vec::new();
            file.take(8 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
            anyhow::ensure!(bytes.len() <= 8 * 1024 * 1024, "Photo exceeds 8 MiB");
            let mime = match image::guess_format(&bytes)? {
                image::ImageFormat::Png => "image/png",
                image::ImageFormat::Jpeg => "image/jpeg",
                image::ImageFormat::WebP => "image/webp",
                _ => anyhow::bail!("Choose a PNG, JPEG, or WebP photo"),
            };
            let source = self
                .backend
                .as_ref()
                .context("Backend unavailable")?
                .upload_image(&account.id, bytes, mime)?;
            Ok(source["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .context("Upload returned no source ID")?
                .to_owned())
        })();
        match result {
            Ok(source_id) => self.send_content(
                thread,
                SendContent::Image {
                    source_id,
                    filename,
                    local_path: Some(path.clone()),
                },
                key,
            ),
            Err(error) => {
                self.view.local.begin_content(
                    &account.id,
                    &thread,
                    SendContent::Image {
                        source_id: String::new(),
                        filename,
                        local_path: Some(path.clone()),
                    },
                    key.clone(),
                )?;
                self.view
                    .local
                    .resolve(&key, SendStage::Failed(error.to_string()));
                self.save()
            }
        }
    }
}
