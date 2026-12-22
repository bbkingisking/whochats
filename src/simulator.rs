//! Development-only wx-dev children. Production embeds wechat-hub instead.
use super::{Backend, Engine, has_code};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

struct Process {
    child: Child,
    ready: Value,
}
impl Process {
    fn start(
        executable: &std::ffi::OsStr,
        command: &str,
        root: &Path,
        upstream: Option<SocketAddr>,
    ) -> Result<Self> {
        let mut builder = Command::new(executable);
        builder
            .args([command, "--data-dir"])
            .arg(root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        if let Some(address) = upstream {
            builder.arg("--upstream").arg(address.to_string());
        }
        let child = builder
            .spawn()
            .context("Cannot start wx-dev; run make simulator-tools or set WHOCHATS_WX_DEV")?;
        let mut process = Self {
            child,
            ready: Value::Null,
        };
        let stdout = process
            .child
            .stdout
            .take()
            .context("wx-dev stdout unavailable")?;
        let (tx, rx) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("whochats-simulator-output".into())
            .spawn(move || {
                let mut lines = BufReader::new(stdout).lines();
                let first = lines.next().transpose();
                let _ = tx.send(first);
                // Keep stdout drained for the lifetime of the child.
                for line in lines {
                    if line.is_err() {
                        break;
                    }
                }
            })?;
        let line = rx
            .recv_timeout(Duration::from_secs(30))
            .context("wx-dev did not become ready")??
            .context("wx-dev exited before ready")?;
        process.ready = serde_json::from_str(&line)?;
        ensure!(
            process.ready["state"] == "ready",
            "wx-dev did not report readiness"
        );
        ensure!(
            process.ready["pid"]
                .as_u64()
                .is_none_or(|pid| pid == u64::from(process.child.id())),
            "wx-dev child identity changed"
        );
        Ok(process)
    }
    fn stop(&mut self, backend: &Backend, hub: bool) -> Result<()> {
        if let Some(status) = self.child.try_wait()? {
            ensure!(status.success(), "wx-dev exited with {status}");
            return Ok(());
        }
        let path: &[&str] = if hub {
            &["v1", "daemon", "shutdown"]
        } else {
            &["shutdown"]
        };
        // wx-dev's ready receipt includes the hub's complete ownership identity.
        // Lifecycle traffic remains available after worker requests have been stopped.
        let request = backend
            .connection
            .request(reqwest::Method::POST, path)
            .timeout(Duration::from_secs(5))
            .json(&self.ready);
        let shutdown = Backend::discard(request);
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait()? {
                ensure!(status.success(), "wx-dev exited with {status}");
                return shutdown.map_err(Into::into);
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        self.child.kill()?;
        self.child.wait()?;
        Err(anyhow::anyhow!(
            "wx-dev shutdown timed out; child was killed"
        ))
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(Some(_))) {
            return;
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub(super) struct Session {
    hub: Process,
    upstream: Process,
    control: Backend,
    backend: Backend,
    root: PathBuf,
    _temporary: Option<tempfile::TempDir>,
}
impl Session {
    fn start(directory: Option<&Path>) -> Result<Self> {
        let temporary = directory
            .is_none()
            .then(|| {
                let mut builder = tempfile::Builder::new();
                builder.prefix("whochats-simulator-");
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    builder.permissions(std::fs::Permissions::from_mode(0o700));
                }
                builder.tempdir()
            })
            .transpose()?;
        // Let wx-dev create the workspace with its own ownership/ACL rules.
        let root = directory
            .map(Path::to_path_buf)
            .unwrap_or_else(|| temporary.as_ref().unwrap().path().join("workspace"));
        let executable = std::env::var_os("WHOCHATS_WX_DEV").unwrap_or_else(|| "wx-dev".into());
        let upstream = Process::start(&executable, "upstream", &root, None)?;
        let address: SocketAddr = upstream.ready["upstream"]
            .as_str()
            .context("Missing simulator address")?
            .parse()
            .context("Invalid simulator address")?;
        let token = std::fs::read_to_string(root.join("simulator-token"))?;
        let control = Backend::connect(address, token.trim().into(), "simulator".into())?;
        let hub = Process::start(&executable, "hub", &root, Some(address))?;
        let endpoint = url::Url::parse(
            hub.ready["endpoint"]
                .as_str()
                .context("Missing hub endpoint")?,
        )
        .context("Invalid hub endpoint")?;
        let address: SocketAddr = endpoint
            .socket_addrs(|| None)
            .context("Invalid hub address")?
            .into_iter()
            .next()
            .context("Missing hub address")?;
        let token = std::fs::read_to_string(root.join("hub-token"))?;
        let server_id = hub.ready["serverId"]
            .as_str()
            .context("Missing hub server ID")?;
        let backend = Backend::connect(address, token.trim().into(), server_id.into())?;
        Ok(Self {
            hub,
            upstream,
            control,
            backend,
            root,
            _temporary: temporary,
        })
    }
    pub(super) fn shutdown(&mut self) -> Result<()> {
        let local = self.hub.stop(&self.backend, true);
        let remote = self.upstream.stop(&self.control, false);
        local.and(remote)
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        if let Err(error) = self.shutdown() {
            eprintln!("Could not shut down simulator: {error:#}");
        }
    }
}
impl Engine {
    pub fn preview(directory: Option<&Path>) -> super::Result<Self> {
        eprintln!("Preparing simulator preview…");
        let session = Session::start(directory)?;
        let backend = session.backend.clone();
        let engine = Self {
            runtime: Self::runtime()?,
            directory: session.root.join("hub"),
            hub: None,
            backend,
            preview: Some(session),
        };
        let state = engine
            .simulator_directory()
            .unwrap()
            .join("frontend-state.json");
        let local = crate::state::ClientState::load(&state)?;
        if !local.signed_out {
            engine.login_preview(local.account.as_deref().unwrap_or("preview"))?;
        }
        Ok(engine)
    }
    pub(super) fn restart_preview(&mut self) -> Result<()> {
        let session = self.preview.as_mut().context("Missing simulator session")?;
        let mut next = Session::start(Some(&session.root))?;
        next._temporary = session._temporary.take();
        self.backend = next.backend.clone();
        self.preview = Some(next);
        Ok(())
    }
    pub fn simulator_directory(&self) -> Option<&Path> {
        self.preview.as_ref().map(|session| session.root.as_path())
    }
    fn login_preview(&self, account: &str) -> Result<()> {
        let session = self.preview.as_ref().context("Missing simulator session")?;
        let backend = self.backend();
        let accounts: Value = backend.accounts()?;
        if !accounts["items"]
            .as_array()
            .context("Invalid simulator account list")?
            .iter()
            .any(|item| item["id"] == account)
        {
            backend.create_account(account)?;
        }
        let deadline = Instant::now() + Duration::from_secs(300);
        let mut login: Option<String> = None;
        let mut approved_generation = None;
        loop {
            ensure!(Instant::now() < deadline, "Simulator login timed out");
            if let Some(id) = &login {
                let operation: Value = backend
                    .operation(account, id)?
                    .context("Missing simulator login operation")?;
                match operation["state"].as_str() {
                    Some("succeeded") => break,
                    Some("failed" | "expired" | "rejected" | "cancelled" | "needs_login") => {
                        return Err(anyhow::anyhow!(
                            "Simulator login failed: {}",
                            operation["result"]
                        ));
                    }
                    _ => {}
                }
                if operation["result"]["qrAvailable"] == true {
                    let generation = operation["result"]["qrGeneration"]
                        .as_u64()
                        .context("Missing simulator QR generation")?;
                    if approved_generation != Some(generation) {
                        // Approve each challenge once. Repeating scanned/approved can
                        // regress a challenge while the hub is completing sign-in.
                        Backend::discard(
                            session
                                .control
                                .request(reqwest::Method::POST, &["control"])?
                                .json(
                                    &json!({"op":"login", "account":account, "status":"approved"}),
                                ),
                        )?;
                        approved_generation = Some(generation);
                    }
                }
            } else {
                let accounts: Value = backend.accounts()?;
                if accounts["items"]
                    .as_array()
                    .context("Invalid simulator account list")?
                    .iter()
                    .any(|item| item["id"] == account && item["authenticated"] == true)
                {
                    break;
                }
                match backend.login::<Value>(
                    account,
                    false,
                    &format!("preview-{}", uuid::Uuid::new_v4()),
                ) {
                    Ok(operation) => {
                        login = Some(
                            operation["id"]
                                .as_str()
                                .context("Missing simulator login ID")?
                                .into(),
                        )
                    }
                    Err(error) if has_code(&error, "operation_in_progress") => {}
                    Err(error) => return Err(error.into()),
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        loop {
            ensure!(Instant::now() < deadline, "Simulator sync timed out");
            let messages: Value =
                backend.catalog(account, "messages", Some("sim_mei"), Default::default())?;
            if messages["items"]
                .as_array()
                .is_some_and(|items| !items.is_empty())
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }
}

#[cfg(test)]
impl Engine {
    pub(crate) fn inbound_preview(&self, peer: &str, body: String) {
        let control = &self.preview.as_ref().unwrap().control;
        Backend::discard(
            control
                .request(reqwest::Method::POST, &["control"])
                .unwrap()
                .json(&json!({"op":"inbound","account":"preview","peer":peer,"body":body})),
        )
        .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires wx-dev v4.13.0 (make simulator-tools); set WHOCHATS_WX_DEV"]
    fn preview_uses_http_and_releases_both_children_and_temporary_workspace() {
        let mut engine = Engine::preview(None).unwrap();
        let session = engine.preview.as_ref().unwrap();
        let root = session.root.clone();
        let backend = engine.backend();
        let endpoint = backend.connection.endpoint.clone();
        let messages: Value = backend
            .catalog("preview", "messages", Some("sim_mei"), Default::default())
            .unwrap();
        assert_eq!(
            messages["items"][0]["body"],
            "Synthetic conversation ready."
        );
        let avatar = backend.avatar("preview", "sim_mei").unwrap();
        assert_eq!(
            image::guess_format(&avatar).unwrap(),
            image::ImageFormat::Png
        );
        assert_eq!(backend.avatar("preview", "sim_mei").unwrap(), avatar);
        engine.shutdown().unwrap();
        assert!(!root.exists());
        assert!(std::net::TcpListener::bind(endpoint.socket_addrs(|| None).unwrap()[0]).is_ok());
        assert!(matches!(
            backend.accounts::<Value>(),
            Err(super::super::Error::ShuttingDown)
        ));
    }

    #[test]
    #[ignore = "requires wx-dev v4.13.0 (make simulator-tools); set WHOCHATS_WX_DEV"]
    fn preview_reopens_and_sends_once_through_the_http_contract() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("preview");
        let mut engine = Engine::preview(Some(&root)).unwrap();
        let backend = engine.backend();
        let key = uuid::Uuid::new_v4().to_string();
        let content = crate::state::SendContent::Text {
            text: "HTTP integration test".into(),
        };
        let first = backend.send("preview", "sim_mei", &content, &key).unwrap();
        assert!(first["id"].as_str().is_some_and(|id| !id.is_empty()));
        let replay = backend.send("preview", "sim_mei", &content, &key).unwrap();
        assert_eq!(first["id"], replay["id"]);
        let recovered: Value = backend.send_by_key("preview", &key).unwrap();
        assert_eq!(first["id"], recovered["id"]);
        let namespace = backend.cache_namespace().to_owned();
        engine.shutdown().unwrap();
        let engine = Engine::preview(Some(&root)).unwrap();
        assert_eq!(engine.backend().cache_namespace(), namespace);
        let recovered: Value = engine.backend().send_by_key("preview", &key).unwrap();
        assert_eq!(first["id"], recovered["id"]);
    }
    fn wait_for_send(backend: &Backend, key: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let send: Value = backend.send_by_key("preview", key).unwrap();
            match crate::model::send_outcome(&send) {
                Some("accepted") => return send,
                Some("failed" | "rejected" | "needs_review" | "cancelled" | "needs_login") => {
                    panic!("Simulator send failed: {send}")
                }
                _ => {}
            }
            assert!(
                Instant::now() < deadline,
                "Simulator send timed out: {send}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    #[test]
    #[ignore = "requires wx-dev v4.13.0 (make simulator-tools); set WHOCHATS_WX_DEV"]
    fn preview_accepts_text_photo_sticker_and_video_replies() {
        let engine = Engine::preview(None).unwrap();
        let backend = engine.backend();
        let chats: crate::model::Page<crate::model::Chat> = backend
            .catalog("preview", "threads", None, Default::default())
            .unwrap();
        let chat = chats
            .items
            .iter()
            .find(|chat| chat.id == "sim_mei")
            .unwrap();
        backend
            .mark_read(
                "preview",
                &chat.id,
                chat.read_state_version.as_deref().unwrap(),
            )
            .unwrap();
        let messages: crate::model::Page<crate::model::Message> = backend
            .catalog("preview", "messages", Some("sim_mei"), Default::default())
            .unwrap();
        let message = &messages.items[0];
        let reply = crate::state::SendContent::Reply {
            text: "HTTP quote reply".into(),
            draft: crate::replies::Draft {
                reference: crate::replies::Reference {
                    message_id: message.id.clone(),
                    server_id: message.server_id.clone().unwrap(),
                },
                sender: "Mei".into(),
                preview: message.body.clone(),
            },
        };
        let key = uuid::Uuid::new_v4().to_string();
        backend.send("preview", "sim_mei", &reply, &key).unwrap();
        wait_for_send(&backend, &key);

        let mut bytes = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(32, 32)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        let source = backend
            .upload_image("preview", bytes.into_inner(), "image/png")
            .unwrap();
        let key = uuid::Uuid::new_v4().to_string();
        backend
            .send(
                "preview",
                "sim_mei",
                &crate::state::SendContent::Image {
                    reply: reply.reply().cloned(),
                    source_id: source["id"].as_str().unwrap().into(),
                    filename: "photo.png".into(),
                    local_path: None,
                },
                &key,
            )
            .unwrap();
        wait_for_send(&backend, &key);

        // A fresh preview has no Saved stickers. Prepare a synthetic one so this
        // exercises the same sticker job without depending on a user's profile.
        let post = |route: &str, key: &str, body: &Value| -> Value {
            Backend::json(
                backend
                    .account(reqwest::Method::POST, "preview", &[route])
                    .unwrap()
                    .header("Idempotency-Key", key)
                    .json(body),
            )
            .unwrap()
        };
        let preparation = post(
            "sticker-preparations",
            "prepare-test-sticker",
            &json!({"sourceId":source["id"], "fit":false}),
        );
        let id = preparation["id"].as_str().unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let job: Value = backend.job("preview", id).unwrap();
            if job["state"] == "available" {
                break;
            }
            assert!(
                matches!(job["state"].as_str(), Some("queued" | "running"))
                    && Instant::now() < deadline,
                "Sticker preparation failed: {job}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        let sticker = json!({
            "kind":"sticker", "threadId":"sim_mei",
            "source":{"kind":"prepared", "preparationId":id},
            "quote":reply.reply().unwrap().reference
        });
        let key = uuid::Uuid::new_v4().to_string();
        let first = post("sends", &key, &sticker);
        let receipt = wait_for_send(&backend, &key);
        assert_eq!(receipt["result"]["serverAcceptance"], "accepted");
        assert_eq!(post("sends", &key, &sticker)["id"], first["id"]);

        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("movie.mp4");
        let status = Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=64x48:d=1",
                "-c:v",
                "mpeg4",
                "-threads",
                "1",
            ])
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success());
        let source = backend.upload_video("preview", &path).unwrap();
        assert_eq!(source["mediaType"], "video/mp4");
        let key = uuid::Uuid::new_v4().to_string();
        backend
            .send(
                "preview",
                "sim_mei",
                &crate::state::SendContent::Video {
                    reply: reply.reply().cloned(),
                    source_id: source["id"].as_str().unwrap().into(),
                    filename: "movie.mp4".into(),
                    local_path: None,
                    quality: crate::model::VideoSendQuality::Original,
                },
                &key,
            )
            .unwrap();
        wait_for_send(&backend, &key);
        let history: crate::model::Page<crate::model::Message> = backend
            .catalog("preview", "messages", Some("sim_mei"), Default::default())
            .unwrap();
        for kind in [3, 43, 47] {
            assert!(
                history.items.iter().any(|sent| sent.kind == kind
                    && sent.direction == "outgoing"
                    && sent
                        .quote
                        .as_ref()
                        .is_some_and(|quote| quote.matches_original(message, "sim_mei"))),
                "missing quote on outgoing message type {kind}"
            );
        }
    }
    #[test]
    #[ignore = "requires wx-dev v4.13.0 (make simulator-tools); set WHOCHATS_WX_DEV"]
    fn preview_downloads_received_media_through_a_transfer_job() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("preview");
        let mut engine = Engine::preview(Some(&root)).unwrap();
        let backend = engine.backend();
        let control = &engine.preview.as_ref().unwrap().control;
        Backend::discard(control.request(reqwest::Method::POST, &["control"]).unwrap()
            .json(&json!({"op":"receive_media", "account":"preview", "peer":"sim_mei", "kind":"image"}))).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let message = loop {
            let messages: crate::model::Page<crate::model::Message> = backend
                .catalog("preview", "messages", Some("sim_mei"), Default::default())
                .unwrap();
            if let Some(message) = messages
                .items
                .into_iter()
                .find(|message| message.kind == 3 && message.direction == "incoming")
            {
                break message;
            }
            assert!(Instant::now() < deadline, "Received image did not sync");
            std::thread::sleep(Duration::from_millis(100));
        };
        let mut job = backend
            .download_message_media("preview", &message.id, "original")
            .unwrap();
        loop {
            match job["state"].as_str() {
                Some("available") => break,
                Some("failed" | "cancelled" | "needs_login") => panic!("Download failed: {job}"),
                _ => {}
            }
            assert!(Instant::now() < deadline, "Download timed out: {job}");
            std::thread::sleep(Duration::from_millis(100));
            job = backend.job("preview", job["id"].as_str().unwrap()).unwrap();
        }
        let assets: Value = backend.message_media("preview", &message.id).unwrap();
        let asset = assets["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|asset| asset["variant"] == "original" && asset["state"] == "available")
            .unwrap();
        let id = asset["id"].as_str().unwrap();
        let metadata: Value = backend.media_asset("preview", id).unwrap();
        assert_eq!(metadata["id"], id);
        let bytes = backend.media_content("preview", id, false).unwrap();
        assert!(image::load_from_memory(&bytes).is_ok());
        let file = tempfile::NamedTempFile::new().unwrap();
        backend
            .copy_media("preview", id, file.reopen().unwrap())
            .unwrap();
        assert_eq!(std::fs::read(file.path()).unwrap(), bytes);
        let frontend = scratch.path().join("frontend");
        let first =
            crate::stickers::probe_cached_photo(&frontend, &backend, &message.id, true).unwrap();
        let size = first.dimensions();
        drop(first);
        let inline =
            crate::stickers::probe_cached_photo(&frontend, &backend, &message.id, false).unwrap();
        let expected = inline.frames[0].as_bytes(0).unwrap().to_vec();
        drop(inline);
        // Prove the hub retains originals across restarts without any
        // frontend image database or live upstream to redownload them.
        engine.shutdown().unwrap();
        let mut reopened = Engine::preview(Some(&root)).unwrap();
        let session = reopened.preview.as_mut().unwrap();
        session.upstream.stop(&session.control, false).unwrap();
        let local = reopened.backend();
        let before = local.request_count();
        let start = Instant::now();
        assert_eq!(local.media_content("preview", id, false).unwrap(), bytes);
        eprintln!(
            "offline original after restart bytes={} elapsed_us={}",
            bytes.len(),
            start.elapsed().as_micros()
        );
        assert_eq!(local.request_count() - before, 1);
        let warm =
            crate::stickers::probe_cached_photo(&frontend, &local, &message.id, true).unwrap();
        assert_eq!(warm.dimensions(), size);
        assert_eq!(
            local.request_count() - before,
            2,
            "expanded photo should only read local content"
        );
        let start = Instant::now();
        let still =
            crate::stickers::probe_cached_photo(&frontend, &local, &message.id, false).unwrap();
        eprintln!(
            "offline inline still including database reopen elapsed_us={}",
            start.elapsed().as_micros()
        );
        assert_eq!(still.frames[0].as_bytes(0).unwrap(), expected);
        assert_eq!(
            local.request_count() - before,
            2,
            "inline still must skip backend entirely"
        );
    }
}
