use super::*;
use std::{collections::HashMap, path::Path};

pub(super) fn open(
    backend: &Backend,
    key: &ImageKey,
    stopped: &std::sync::atomic::AtomicBool,
    files: &mut HashMap<ImageKey, tempfile::NamedTempFile>,
) -> Result<()> {
    open_with(backend, key, stopped, files, open_external)
}

fn open_with(
    backend: &Backend,
    key: &ImageKey,
    stopped: &std::sync::atomic::AtomicBool,
    files: &mut HashMap<ImageKey, tempfile::NamedTempFile>,
    launch: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    anyhow::ensure!(
        !stopped.load(std::sync::atomic::Ordering::Acquire),
        "Media worker stopped"
    );
    if !files.contains_key(key) {
        let ImageTarget::VideoThumbnail(id) = &key.target else {
            bail!("Not a video message");
        };
        let asset = message_asset(backend, key, id, "normal", stopped)?;
        anyhow::ensure!(
            asset
                .content_type
                .as_deref()
                .is_some_and(|mime| mime.starts_with("video/")),
            "Message has no playable video"
        );
        let file = tempfile::Builder::new()
            .prefix("whochats-video-")
            .suffix(".mp4")
            .tempfile()?;
        backend.copy_media(&key.account, &asset.id, file.reopen()?)?;
        files.insert(key.clone(), file);
    }
    anyhow::ensure!(
        !stopped.load(std::sync::atomic::Ordering::Acquire),
        "Media worker stopped"
    );
    launch(files[key].path())
}

fn open_external(path: &Path) -> Result<()> {
    #[cfg(target_os = "linux")]
    let mut command = std::process::Command::new("xdg-open");
    #[cfg(target_os = "macos")]
    let mut command = std::process::Command::new("open");
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    anyhow::bail!("Opening an external player is unsupported on this platform");
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let mut child = command
            .arg(path)
            .stdin(std::process::Stdio::null())
            .spawn()
            .context("Could not open the default video player")?;
        // Some desktop launchers remain alive until the player closes. Detect
        // immediate dispatch errors, then reap without occupying a media worker.
        for _ in 0..10 {
            if let Some(status) = child.try_wait()? {
                anyhow::ensure!(
                    status.success(),
                    "Could not open the default video player ({status})"
                );
                return Ok(());
            }
            thread::sleep(Duration::from_millis(50));
        }
        thread::Builder::new()
            .name("whochats-player-launcher".into())
            .spawn(move || match child.wait() {
                Ok(status) if status.success() => {}
                result => eprintln!("External player launcher finished: {result:?}"),
            })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn downloads_only_on_click_retains_private_file_and_reuses_it() {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let backend = Backend::stub(move |name, args| {
            count.fetch_add(1, Ordering::SeqCst);
            match name {
                "message_media" => Ok(
                    json!({"items":[{"id":"video","variant":"normal","state":if count.load(Ordering::SeqCst) < 3 {"remote"} else {"available"},"contentType":"video/mp4"}, {"id":"thumb","variant":"thumbnail","state":"available","contentType":"image/jpeg"}]}),
                ),
                "download_message_media" => {
                    assert_eq!(args["quality"], "normal");
                    Ok(json!({"id":"job","state":"available"}))
                }
                "media_content" => {
                    assert_eq!(args["id"], "video");
                    Ok(json!([1, 2, 3, 4]))
                }
                _ => panic!("Unexpected request: {name}"),
            }
        });
        let key = ImageKey {
            account: "fixture".into(),
            target: ImageTarget::VideoThumbnail("message".into()),
            animated: false,
        };
        let stopped = std::sync::atomic::AtomicBool::new(false);
        let mut files = HashMap::new();
        let mut path = std::path::PathBuf::new();
        open_with(&backend, &key, &stopped, &mut files, |file| {
            path = file.to_owned();
            assert_eq!(std::fs::read(file)?, [1, 2, 3, 4]);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(std::fs::metadata(file)?.permissions().mode() & 0o777, 0o600);
            }
            Ok(())
        })
        .unwrap();
        assert!(path.exists());
        let before = calls.load(Ordering::SeqCst);
        open_with(&backend, &key, &stopped, &mut files, |file| {
            assert_eq!(file, path);
            Ok(())
        })
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), before);
        drop(files);
        assert!(!path.exists());
    }
}
