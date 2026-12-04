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
use wechat_simulator::{Control, engine::Engine as Upstream, service, workspace};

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
    /// Start a private upstream and seed the embedded core through its normal login/sync path.
    pub fn preview(directory: Option<&Path>, account: &str) -> Result<Self> {
        eprintln!("Preparing simulator preview…");
        let session = Session::start(directory)?;
        let mut engine = Self::open_simulator(
            &session.root,
            session.address,
            &session.root.join("simulator-token"),
        )?;
        engine.preview = Some(session);
        engine.seed_preview(account)?;
        Ok(engine)
    }

    pub fn simulator_directory(&self) -> Option<&Path> {
        self.preview.as_ref().map(|session| session.root.as_path())
    }

    fn seed_preview(&self, account: &str) -> Result<()> {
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
        let marker = session
            .root
            .join("hub/accounts")
            .join(account)
            .join("whochats-seeded-v1");
        if !marker.try_exists()? {
            for i in 0..12 {
                session.upstream.control(Control::Inbound {
                    account: account.into(),
                    peer: if i < 9 { "sim_mei" } else { "sim_daniel" }.into(),
                    body: [
                        "Simulator connected — this is a synthetic conversation.",
                        "내일 같이 점심 먹을래? 🙂",
                        "Try sending a reply from Whochats.",
                    ][i % 3]
                        .into(),
                    self_sent: i % 4 == 0,
                    notify: true,
                    sender: None,
                })?;
            }
            std::fs::write(marker, "seeded\n")?;
        }
        // Seed an app message through the synthetic upstream; sync decodes the same
        // type-49 XML used by received XHS video cards.
        let fixture = rusqlite::Connection::open(session.root.join("upstream.sqlite"))?;
        // The image was exported from the client's cache. Only image bytes are
        // bundled; the CDN identity and encryption key below are synthetic.
        use wechat_protocol::media::{
            MediaDescriptor, MediaQuality, PreparedUpload, UploadedMedia,
        };
        let bytes = include_bytes!("../fixtures/xhs-video-thumbnail.jpg");
        let prepared = PreparedUpload::with_material(
            bytes,
            MediaQuality::Original,
            "xhs-video-thumbnail.jpg",
            "filehelper",
            &[7; 16],
            "aabbccddeeff00112233445566778899",
        )?;
        let thumbnail_id = format!("simm_{}", prepared.file_key);
        let thumbnail_key = "07".repeat(16);
        let thumbnail_size = prepared.plaintext_bytes;
        let metadata = UploadedMedia {
            descriptor: MediaDescriptor {
                file_id: thumbnail_id.clone(),
                aes_key: prepared.aes_key.clone(),
                quality: MediaQuality::Thumbnail,
                expected_bytes: Some(thumbnail_size.into()),
                expected_md5: Some(prepared.md5.clone()),
                strict_size: true,
                expires_at: None,
            },
            plaintext_bytes: thumbnail_size,
            md5: prepared.md5.clone(),
            sha256: prepared.sha256.clone(),
            file_name: prepared.file_name.clone(),
            width: Some(360),
            height: Some(480),
        };
        fixture.execute(
            "INSERT OR IGNORE INTO media_objects(account,id,quality,metadata,encrypted) VALUES(?1,?2,3,?3,?4)",
            rusqlite::params![account, thumbnail_id, serde_json::to_string(&metadata)?, prepared.encrypted],
        )?;
        let content = format!(
            "<msg><appmsg><type>4</type><title>又到了一条光腿神器</title><des>感觉这个更自然一点呢，重量240克，感觉还挺厚实的呀，希望外层结实一点#光腿神器</des><url>https://www.xiaohongshu.com/discovery/item/6b118866000000000f031858</url><appattach><cdnthumburl>{thumbnail_id}</cdnthumburl><cdnthumbaeskey>{thumbnail_key}</cdnthumbaeskey><cdnthumblength>{thumbnail_size}</cdnthumblength></appattach></appmsg></msg>"
        );
        drop(fixture);
        let state = backend.core.account_state(account)?;
        let token = std::fs::read_to_string(session.root.join("simulator-token"))?;
        let response: Value = reqwest::blocking::Client::builder()
            .no_proxy().build()?
            .post(format!("http://{}/rpc", session.address))
            .bearer_auth(token.trim())
            .json(&json!({
                "op":"send_app_msg",
                "session":{"account":account,"generation":u64::from_le_bytes(state.cookie.as_slice().try_into()?)},
                "destination":"filehelper", "client_id":"whochats-xhs-video-v3",
                "created_at":1700000300u32, "subtype":4,
                "content": content
            })).send()?.error_for_status()?.json()?;
        ensure!(
            response["accepted"] == true,
            "Simulator rejected preview card"
        );
        // SendAppMsg stores remote history without echoing it into sync. Add a
        // fixture echo (as a second device would) so the frontend receives it.
        let server_id = response["server_id"]
            .as_str()
            .context("Simulator card has no server ID")?;
        let mut fixture = rusqlite::Connection::open(session.root.join("upstream.sqlite"))?;
        let tx = fixture.transaction()?;
        tx.execute(
            "INSERT INTO changes(account,sequence,command)
             SELECT ?1,(SELECT COALESCE(MAX(sequence),0)+1 FROM changes WHERE account=?1),m.command
             FROM messages m WHERE m.account=?1 AND m.server_id=?2
             AND NOT EXISTS(SELECT 1 FROM changes c WHERE c.account=?1 AND c.command=m.command)",
            rusqlite::params![account, server_id],
        )?;
        tx.commit()?;
        session.upstream.control(Control::Notify {
            account: account.into(),
            count: 1,
        })?;
        loop {
            ensure!(
                Instant::now() < deadline,
                "Simulator initial sync timed out"
            );
            let threads: Value = backend.catalog(account, "threads", None, Default::default())?;
            if threads["items"]
                .as_array()
                .is_some_and(|items| items.len() >= 2)
            {
                let messages: Value =
                    backend.catalog(account, "messages", Some("filehelper"), Default::default())?;
                if messages["items"].as_array().is_some_and(|items| {
                    items.iter().any(|m| {
                        m["serverId"] == server_id && m["link"]["title"] == "又到了一条光腿神器"
                    })
                }) {
                    break;
                }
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
    fn temporary_preview_seeds_chats_and_removes_its_server_and_workspace() {
        let engine = Engine::preview(None, "preview").unwrap();
        let session = engine.preview.as_ref().unwrap();
        let root = session.root.clone();
        let address = session.address;
        assert!(message_count(&engine) >= 10);
        let messages: Value = engine
            .backend()
            .catalog(
                "preview",
                "messages",
                Some("filehelper"),
                Default::default(),
            )
            .unwrap();
        let cards: Vec<_> = messages["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["link"]["title"] == "又到了一条光腿神器")
            .collect();
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0]["appMessageType"], 4);
        assert_eq!(
            cards[0]["link"]["url"],
            "https://www.xiaohongshu.com/discovery/item/6b118866000000000f031858"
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
        drop(engine);
        assert!(root.join("hub/registry.sqlite").is_file());
    }
}
