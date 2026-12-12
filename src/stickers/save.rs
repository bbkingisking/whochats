//! Raw media artifacts are shared by playback and export, never by rendered previews.
use super::*;
use std::{
    collections::VecDeque,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

#[derive(Debug)]
pub struct Original {
    pub file: tempfile::NamedTempFile,
    pub filename: String,
}
#[derive(Clone)]
pub enum Phase {
    Preparing,
    Ready(Arc<Original>),
    Choosing(Arc<Original>),
    Saving,
    Failed(String),
    Saved(PathBuf),
}
#[derive(Clone)]
pub struct Save {
    pub id: String,
    pub key: ImageKey,
    pub thread: String,
    pub phase: Phase,
}
impl Save {
    pub fn valid(&self, view: &crate::worker::Snapshot) -> bool {
        let id = match &self.key.target {
            ImageTarget::Photo { message, .. } => message,
            ImageTarget::VideoThumbnail(id) => id,
            _ => return false,
        };
        view.account
            .as_ref()
            .is_some_and(|a| a.id == self.key.account)
            && view.selected.as_ref() == Some(&self.thread)
            && view.messages.iter().any(|m| {
                &m.id == id
                    && m.recall.is_none()
                    && matches!(
                        (&self.key.target, m.kind),
                        (ImageTarget::Photo { .. }, 3) | (ImageTarget::VideoThumbnail(_), 43 | 62)
                    )
            })
    }
}
#[derive(Default)]
pub(super) struct Originals(VecDeque<(String, Arc<Original>)>);
pub(super) fn obtain(
    originals: &Mutex<Originals>,
    backend: &Backend,
    key: &ImageKey,
    stopped: &AtomicBool,
    cache: Option<&mut cache::Cache>,
) -> Result<Arc<Original>> {
    let target = match &key.target {
        ImageTarget::Photo { message, .. } => ImageTarget::Photo {
            message: message.clone(),
            expanded: true,
        },
        target => target.clone(),
    };
    let identity = serde_json::to_string(&(backend.cache_namespace(), &key.account, target))?;
    {
        let originals = originals
            .lock()
            .map_err(|_| anyhow::anyhow!("Media cache unavailable"))?;
        if let Some((_, file)) = originals.0.iter().find(|(id, _)| id == &identity) {
            return Ok(file.clone());
        }
    }
    // Never hold the shared cache lock while downloading; another pool worker
    // must remain free to open an already cached file or finish an export.
    let original = Arc::new(prepare(backend, key, stopped, cache)?);
    let mut originals = originals
        .lock()
        .map_err(|_| anyhow::anyhow!("Media cache unavailable"))?;
    if let Some((_, file)) = originals.0.iter().find(|(id, _)| id == &identity) {
        return Ok(file.clone());
    }
    while originals.0.len() >= 8 {
        originals.0.pop_front();
    }
    originals.0.push_back((identity, original.clone()));
    Ok(original)
}

fn prepare(
    backend: &Backend,
    key: &ImageKey,
    stopped: &AtomicBool,
    mut cache: Option<&mut cache::Cache>,
) -> Result<Original> {
    anyhow::ensure!(!stopped.load(Ordering::Acquire), "Media worker stopped");
    let (id, video) = match &key.target {
        ImageTarget::Photo { message, .. } => (message, false),
        ImageTarget::VideoThumbnail(id) => (id, true),
        _ => bail!("Not a photo or video"),
    };
    #[derive(Deserialize)]
    struct Assets {
        items: Vec<Asset>,
    }
    let assets: Assets = backend.message_media(&key.account, id)?;
    // Video's raw variant is optional. When advertised, require it; otherwise
    // normal is the complete received video, distinct from its thumbnail.
    let quality = if video
        && !assets
            .items
            .iter()
            .any(|a| a.variant.as_deref() == Some("original"))
    {
        "normal"
    } else {
        "original"
    };
    let asset = message_asset(backend, key, id, quality, stopped)?;
    anyhow::ensure!(
        asset
            .content_type
            .as_deref()
            .is_some_and(|mime| mime.starts_with(if video { "video/" } else { "image/" })),
        "Message has no original media"
    );
    let extension = extension(asset.content_type.as_deref().unwrap_or_default());
    let file = tempfile::Builder::new()
        .prefix("whochats-media-")
        .suffix(&format!(".{extension}"))
        .tempfile()?;
    let identity = serde_json::to_string(&(
        backend.cache_namespace(),
        "asset",
        &key.account,
        &asset.id,
        false,
    ))?;
    if let Some(bytes) = cache
        .as_mut()
        .and_then(|cache| cache.read(&identity).ok().flatten())
    {
        file.reopen()?.write_all(&bytes)?;
    } else {
        // false/raw content: WXGF previews are a different artifact.
        backend.copy_media_cancellable(&key.account, &asset.id, file.reopen()?, stopped)?;
    }
    anyhow::ensure!(!stopped.load(Ordering::Acquire), "Media worker stopped");
    let safe_id: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(64)
        .collect();
    Ok(Original {
        file,
        filename: format!(
            "{}-{}.{extension}",
            if video { "video" } else { "photo" },
            if safe_id.is_empty() {
                "received"
            } else {
                &safe_id
            }
        ),
    })
}
fn extension(mime: &str) -> &'static str {
    match mime {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/x-wxgf" => "wxgf",
        "video/mp4" => "mp4",
        "video/quicktime" => "mov",
        "video/webm" => "webm",
        _ => "bin",
    }
}
pub(super) fn write(original: &Original, destination: &Path, stopped: &AtomicBool) -> Result<()> {
    let parent = destination
        .parent()
        .context("Destination has no parent folder")?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".whochats-save-")
        .tempfile_in(parent)?;
    let mut source = original.file.reopen()?;
    let mut buffer = [0; 64 * 1024];
    loop {
        anyhow::ensure!(!stopped.load(Ordering::Acquire), "Media worker stopped");
        let count = source.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        temporary.write_all(&buffer[..count])?;
    }
    temporary.as_file().sync_all()?;
    anyhow::ensure!(!stopped.load(Ordering::Acquire), "Media worker stopped");
    temporary
        .persist(destination)
        .map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn key(video: bool) -> ImageKey {
        ImageKey {
            account: "account".into(),
            target: if video {
                ImageTarget::VideoThumbnail("../../影片:123".into())
            } else {
                ImageTarget::Photo {
                    message: "../../照片:123".into(),
                    expanded: true,
                }
            },
            animated: false,
        }
    }
    #[test]
    fn picker_source_requires_matching_account_thread_message_and_unrecalled_media() {
        let mut view = crate::worker::Snapshot::default();
        view.account = Some(
            serde_json::from_value(
                json!({"id":"account","authenticated":true,"connection":"online"}),
            )
            .unwrap(),
        );
        view.selected = Some("thread".into());
        view.messages = Arc::new(vec![
            serde_json::from_value(json!({"id":"../../照片:123","type":3})).unwrap(),
        ]);
        let save = Save {
            id: "save".into(),
            key: key(false),
            thread: "thread".into(),
            phase: Phase::Preparing,
        };
        assert!(save.valid(&view));
        view.selected = Some("other-thread".into());
        assert!(!save.valid(&view));
        view.selected = Some("thread".into());
        Arc::make_mut(&mut view.messages)[0].recall = Some(json!({"status":"recalled"}));
        assert!(!save.valid(&view));
        Arc::make_mut(&mut view.messages)[0].recall = None;
        view.account.as_mut().unwrap().id = "other-account".into();
        assert!(!save.valid(&view));
    }
    #[test]
    fn original_photo_never_uses_thumbnail_or_wxgf_preview_and_reuses_shared_file() {
        let reads = Arc::new(AtomicUsize::new(0));
        let count = reads.clone();
        let backend = Backend::stub(move |name, args| match name {
            "message_media" => Ok(json!({"items":[
                {"id":"thumb","state":"available","variant":"thumbnail","contentType":"image/jpeg"},
                {"id":"raw","state":"available","variant":"original","contentType":"image/x-wxgf","preview":{"id":"preview"}}
            ]})),
            "media_content" => {
                assert_eq!(args["id"], "raw");
                assert_eq!(args["preview"], false);
                count.fetch_add(1, Ordering::SeqCst);
                Ok(json!([119, 120, 103, 102, 1, 2, 3]))
            }
            _ => panic!("unexpected {name}"),
        });
        let files = Mutex::new(Originals::default());
        let stopped = AtomicBool::new(false);
        let first = obtain(&files, &backend, &key(false), &stopped, None).unwrap();
        assert_eq!(first.filename, "photo-123.wxgf");
        assert_eq!(
            std::fs::read(first.file.path()).unwrap(),
            b"wxgf\x01\x02\x03"
        );
        let mut compact = key(false);
        if let ImageTarget::Photo { expanded, .. } = &mut compact.target {
            *expanded = false;
        }
        let second = obtain(&files, &backend, &compact, &stopped, None).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }
    #[test]
    fn cached_raw_asset_is_reused_and_preview_asset_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let mut cache = cache::Cache::open(&dir.path().join("images.sqlite3")).unwrap();
        let backend = Backend::stub(|name, _| match name {
            "message_media" => Ok(
                json!({"items":[{"id":"asset","state":"available","variant":"original","contentType":"image/jpeg"}]}),
            ),
            _ => panic!("cached original must not be downloaded: {name}"),
        });
        let key = key(false);
        let raw_id = serde_json::to_string(&(
            backend.cache_namespace(),
            "asset",
            &key.account,
            "asset",
            false,
        ))
        .unwrap();
        let preview_id = serde_json::to_string(&(
            backend.cache_namespace(),
            "asset",
            &key.account,
            "asset",
            true,
        ))
        .unwrap();
        cache.write(&raw_id, b"original bytes").unwrap();
        cache.write(&preview_id, b"preview bytes").unwrap();
        let original = prepare(&backend, &key, &AtomicBool::new(false), Some(&mut cache)).unwrap();
        assert_eq!(
            std::fs::read(original.file.path()).unwrap(),
            b"original bytes"
        );
    }
    #[test]
    fn missing_original_fails_instead_of_exporting_thumbnail() {
        let backend = Backend::stub(|name, args| match name {
            "message_media" => Ok(
                json!({"items":[{"id":"thumb","state":"available","variant":"thumbnail","contentType":"image/jpeg"}]}),
            ),
            "download_message_media" => {
                assert_eq!(args["quality"], "original");
                Ok(json!({"id":"job","state":"available"}))
            }
            _ => panic!("must never fetch thumbnail: {name}"),
        });
        assert!(prepare(&backend, &key(false), &AtomicBool::new(false), None).is_err());
    }
    #[test]
    fn video_prefers_advertised_original_but_accepts_full_normal_without_one() {
        for original in [true, false] {
            let backend = Backend::stub(move |name, args| match name {
                "message_media" => {
                    let mut items = vec![
                        json!({"id":"normal","state":"available","variant":"normal","contentType":"video/mp4"}),
                        json!({"id":"thumb","state":"available","variant":"thumbnail","contentType":"image/jpeg"}),
                    ];
                    if original {
                        items.push(json!({"id":"original","state":"available","variant":"original","contentType":"video/mp4"}));
                    }
                    Ok(json!({"items":items}))
                }
                "media_content" => {
                    assert_eq!(args["id"], if original { "original" } else { "normal" });
                    Ok(json!([1, 2, 3]))
                }
                _ => panic!("unexpected {name}"),
            });
            assert_eq!(
                prepare(&backend, &key(true), &AtomicBool::new(false), None)
                    .unwrap()
                    .filename,
                "video-123.mp4"
            );
        }
    }
    #[test]
    fn atomic_export_preserves_raw_bytes_and_existing_destination_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"received bytes").unwrap();
        let original = Original {
            file,
            filename: "photo.jpg".into(),
        };
        let path = dir.path().join("saved.jpg");
        std::fs::write(&path, b"existing").unwrap();
        assert!(write(&original, &path, &AtomicBool::new(true)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"existing");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        write(&original, &path, &AtomicBool::new(false)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"received bytes");
        assert!(
            write(
                &original,
                &dir.path().join("missing/file"),
                &AtomicBool::new(false)
            )
            .is_err()
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"received bytes");
    }
}
