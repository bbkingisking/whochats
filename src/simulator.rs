//! Feature-only ownership and bootstrap for the self-contained preview.
use super::{Engine, has_code};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    fs::File,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{runtime::Runtime, sync::oneshot, task::JoinHandle};
use wechat_simulator::{engine::Engine as Upstream, service, workspace};

// Declared last in Engine so the backend and its leases drop before the workspace.
pub(super) struct Session {
    root: PathBuf,
    address: SocketAddr,
    upstream: Arc<Upstream>,
    runtime: Runtime,
    server: JoinHandle<std::io::Result<()>>,
    stop: Option<oneshot::Sender<()>>,
    _lease: File,
    _temporary: Option<wechat_platform::PrivateTempDir>,
}

impl Session {
    fn start(directory: Option<&Path>) -> Result<Self> {
        let temporary = directory
            .is_none()
            .then(|| wechat_platform::private_tempdir("whochats-simulator-"))
            .transpose()?;
        let root =
            workspace::prepare(directory.unwrap_or_else(|| temporary.as_ref().unwrap().path()))?;
        let lease = workspace::lease(&root, "upstream")?;
        let upstream = Arc::new(Upstream::open(&root.join("upstream.sqlite"))?);
        let token = workspace::token(&root, "simulator-token")?;
        let (router, _) = service::router(upstream.clone(), &token)?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("whochats-simulator")
            .build()?;
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
        let address = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let listener = {
            let _entered = runtime.enter();
            tokio::net::TcpListener::from_std(listener)?
        };
        let (stop, stopped) = oneshot::channel();
        let server = runtime.spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await
        });
        Ok(Self {
            root,
            address,
            upstream,
            runtime,
            server,
            stop: Some(stop),
            _lease: lease,
            _temporary: temporary,
        })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        self.runtime.block_on(async {
            if tokio::time::timeout(Duration::from_secs(5), &mut self.server)
                .await
                .is_err()
            {
                self.server.abort();
                let _ = (&mut self.server).await;
            }
        });
    }
}

impl Engine {
    /// Start the unmodified upstream simulator and log in through the normal sync path.
    pub fn preview(directory: Option<&Path>, account: &str) -> Result<Self> {
        eprintln!("Preparing simulator preview…");
        let session = Session::start(directory)?;
        let mut engine = Self::open_simulator(
            &session.root,
            session.address,
            &session.root.join("simulator-token"),
        )?;
        engine.preview = Some(session);
        engine.login_preview(account)?;
        engine.seed_preview_link(account)?;
        engine.runtime.block_on(engine.backend.core.sync(account))?;
        engine.wait_preview_link(account)?;
        Ok(engine)
    }

    fn seed_preview_link(&self, account: &str) -> Result<()> {
        let request: Value =
            serde_json::from_str(include_str!("../fixtures/shared-links/xiaohongshu.json"))?;
        self.preview
            .as_ref()
            .context("Simulator session is missing")?
            .upstream
            .control(serde_json::from_value(json!({
                "op": "seed_shared_link", "account": account, "peer": "filehelper",
                "key": "preview-xiaohongshu-dragon-v1", "title": request["title"],
                "description": request["description"], "url": request["url"],
                "thumbnail": include_bytes!("../fixtures/shared-links/xiaohongshu.jpg").as_slice(),
            }))?)?;
        Ok(())
    }

    fn wait_preview_link(&self, account: &str) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            for peer in ["filehelper", "sim_mei"] {
                let messages: Value =
                    self.backend
                        .catalog(account, "messages", Some(peer), Default::default())?;
                if messages["items"].as_array().is_some_and(|items| {
                    items
                        .iter()
                        .any(|m| m["link"]["title"] == "这才是龙的基本特征，惊不惊喜，意不意外")
                }) {
                    return Ok(());
                }
            }
            ensure!(
                Instant::now() < deadline,
                "Simulator shared link did not sync"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Populate the temporary upstream fixture, then wait for normal sync projection.
    pub fn seed_preview_contacts(&self, account: &str, count: u32) -> Result<()> {
        ensure!(count <= 500, "Simulator contact count must be at most 500");
        if count == 0 {
            return Ok(());
        }
        let session = self
            .preview
            .as_ref()
            .context("Contact seeding requires a self-contained simulator")?;
        eprintln!("Seeding {count} simulator contacts and conversations…");
        session.upstream.control(serde_json::from_value(json!({
            "op": "seed_contacts", "account": account, "count": count,
        }))?)?;
        let backend = self.backend();
        let deadline = Instant::now() + Duration::from_secs(180);
        let mut reported = None;
        loop {
            let mut cursor = None;
            let mut loaded = 0;
            loop {
                let page: Value = backend.catalog(
                    account,
                    "threads",
                    None,
                    wechat_core::CatalogQuery {
                        limit: Some(200),
                        cursor,
                        ..Default::default()
                    },
                )?;
                for chat in page["items"]
                    .as_array()
                    .context("Invalid simulator chat list")?
                {
                    if chat["id"]
                        .as_str()
                        .is_some_and(|id| id.starts_with("preview_contact_"))
                        && chat["displayName"].as_str().is_some_and(|name| {
                            !name.is_empty() && !name.starts_with("preview_contact_")
                        })
                    {
                        loaded += 1;
                    }
                }
                cursor = page["nextCursor"].as_str().map(str::to_owned);
                if cursor.is_none() {
                    break;
                }
            }
            if reported != Some(loaded) {
                eprintln!("Synced {loaded}/{count} preview conversations");
                reported = Some(loaded);
            }
            if loaded >= count {
                break;
            }
            ensure!(
                Instant::now() < deadline,
                "Simulator contact sync timed out ({loaded}/{count})"
            );
            std::thread::sleep(Duration::from_millis(200));
        }
        Ok(())
    }

    pub fn simulator_directory(&self) -> Option<&Path> {
        self.preview.as_ref().map(|session| session.root.as_path())
    }

    fn login_preview(&self, account: &str) -> Result<()> {
        let session = self
            .preview
            .as_ref()
            .context("Simulator session is missing")?;
        let backend = self.backend();
        let accounts: Value = backend.accounts()?;
        if !accounts["items"]
            .as_array()
            .context("Invalid account list")?
            .iter()
            .any(|item| item["id"] == account)
        {
            backend.create_account(account)?;
        }
        let deadline = Instant::now() + Duration::from_secs(300);
        let mut login: Option<String> = None;
        loop {
            ensure!(Instant::now() < deadline, "Simulator login timed out");
            if let Some(id) = &login {
                let operation: Value = backend
                    .operation(account, id)?
                    .context("Simulator login disappeared")?;
                match operation["state"].as_str() {
                    Some("succeeded") => break,
                    Some("failed" | "expired" | "rejected" | "cancelled" | "needs_login") => {
                        bail!("Simulator login failed: {}", operation["result"])
                    }
                    _ => {}
                }
                if operation["result"]["qrAvailable"] == true {
                    for status in ["scanned", "approved"] {
                        session.upstream.control(serde_json::from_value(json!({
                            "op":"login", "account":account, "status":status
                        }))?)?;
                    }
                }
            } else {
                let accounts: Value = backend.accounts()?;
                if accounts["items"]
                    .as_array()
                    .unwrap()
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
                        login = Some(operation["id"].as_str().context("Missing login ID")?.into())
                    }
                    Err(error) if has_code(&error, "operation_in_progress") => {}
                    Err(error) => return Err(error),
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        loop {
            ensure!(
                Instant::now() < deadline,
                "Simulator initial sync timed out"
            );
            let messages: Value =
                backend.catalog(account, "messages", Some("sim_mei"), Default::default())?;
            if messages["items"]
                .as_array()
                .is_some_and(|items| !items.is_empty())
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message_count(engine: &Engine) -> usize {
        let messages: Value = engine
            .backend()
            .catalog("preview", "messages", Some("sim_mei"), Default::default())
            .unwrap();
        messages["items"].as_array().unwrap().len()
    }

    #[test]
    fn temporary_preview_uses_upstream_fixtures_and_removes_its_server_and_workspace() {
        let engine = Engine::preview(None, "preview").unwrap();
        let session = engine.preview.as_ref().unwrap();
        let root = session.root.clone();
        let address = session.address;
        assert_eq!(message_count(&engine), 1);
        let avatar = engine.backend().avatar("preview", "sim_mei").unwrap();
        assert_eq!(
            image::guess_format(&avatar).unwrap(),
            image::ImageFormat::Png
        );
        assert_eq!(
            engine.backend().avatar("preview", "sim_mei").unwrap(),
            avatar
        );
        let messages: Value = engine
            .backend()
            .catalog("preview", "messages", Some("sim_mei"), Default::default())
            .unwrap();
        assert_eq!(
            messages["items"][0]["body"],
            "Synthetic conversation ready."
        );
        let transfers: Value = engine
            .backend()
            .catalog(
                "preview",
                "messages",
                Some("filehelper"),
                Default::default(),
            )
            .unwrap();
        assert_eq!(transfers["items"].as_array().unwrap().len(), 1);
        assert_eq!(transfers["items"][0]["appMessageType"], 5);
        assert_eq!(
            transfers["items"][0]["link"]["title"],
            "这才是龙的基本特征，惊不惊喜，意不意外"
        );
        let backend = engine.backend();
        let message = transfers["items"][0]["id"].as_str().unwrap();
        let assets: Value = backend.message_media("preview", message).unwrap();
        let asset = assets["items"][0]["id"].as_str().unwrap();
        backend
            .download_message_media("preview", message, "thumbnail")
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let state: Value = backend.media_asset("preview", asset).unwrap();
            if state["state"] == "available" {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "Thumbnail did not download: {state}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(
            backend.media_content("preview", asset, false).unwrap(),
            include_bytes!("../fixtures/shared-links/xiaohongshu.jpg")
        );
        assert!(root.join("simulator-token").is_file());
        drop(engine);
        assert!(!root.exists());
        assert!(std::net::TcpListener::bind(address).is_ok());
    }

    #[test]
    fn persistent_preview_reopens_without_seeding_duplicate_history() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("preview");
        let engine = Engine::preview(Some(&root), "preview").unwrap();
        let count = message_count(&engine);
        drop(engine);
        let engine = Engine::preview(Some(&root), "preview").unwrap();
        assert_eq!(message_count(&engine), count);
        let transfers: Value = engine
            .backend()
            .catalog(
                "preview",
                "messages",
                Some("filehelper"),
                Default::default(),
            )
            .unwrap();
        assert_eq!(transfers["items"].as_array().unwrap().len(), 1);
        drop(engine);
        assert!(root.join("hub/registry.sqlite").is_file());
    }
    #[test]
    fn bulk_direct_contacts_sync_across_pages_accept_replies_and_seed_only_once() {
        let scratch = tempfile::tempdir().unwrap();
        let directory = scratch.path().join("preview");
        let engine = Engine::preview(Some(&directory), "preview").unwrap();
        engine.seed_preview_contacts("preview", 205).unwrap();
        let backend = engine.backend();
        let page: Value = backend
            .catalog(
                "preview",
                "threads",
                None,
                wechat_core::CatalogQuery {
                    limit: Some(200),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(page["items"].as_array().unwrap().len(), 200);
        assert!(page["nextCursor"].is_string());
        let messages = || -> Value {
            backend
                .catalog(
                    "preview",
                    "messages",
                    Some("preview_contact_0001"),
                    Default::default(),
                )
                .unwrap()
        };
        let before = messages();
        assert_eq!(before["items"].as_array().unwrap().len(), 6);
        assert!(
            before["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| message["direction"] == "outgoing")
        );
        engine.seed_preview_contacts("preview", 205).unwrap();
        assert_eq!(messages()["items"], before["items"]);
        let receipt = backend
            .send(
                "preview",
                "preview_contact_0001",
                &crate::state::SendContent::Text {
                    text: "A reply to the seeded contact".into(),
                },
                "preview-contact-reply",
            )
            .unwrap();
        assert!(matches!(
            crate::model::send_outcome(&receipt),
            Some("queued" | "accepted")
        ));
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let receipt: Value = backend
                .send_by_key("preview", "preview-contact-reply")
                .unwrap();
            if crate::model::send_outcome(&receipt) == Some("accepted")
                && messages()["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|message| message["body"] == "A reply to the seeded contact")
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "Seeded contact reply did not sync"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        drop(backend);
        drop(engine);
        let engine = Engine::preview(Some(&directory), "preview").unwrap();
        engine.seed_preview_contacts("preview", 205).unwrap();
        let messages: Value = engine
            .backend()
            .catalog(
                "preview",
                "messages",
                Some("preview_contact_0001"),
                Default::default(),
            )
            .unwrap();
        assert_eq!(messages["items"].as_array().unwrap().len(), 7);
    }
}
