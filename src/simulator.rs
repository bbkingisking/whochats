//! Feature-only ownership and bootstrap for the self-contained preview.
use super::{Engine, Error, Result, has_code};
use serde_json::{Value, json};
use std::{
    fs::File,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{runtime::Runtime, sync::oneshot, task::JoinHandle};
use wechat_core::Core;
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
    fn open_simulator(
        directory: &Path,
        address: std::net::SocketAddr,
        token_file: &Path,
    ) -> Result<Self> {
        use wechat_simulator::{adapter::SimulatorUpstream, workspace};
        let token =
            std::fs::read_to_string(token_file).map_err(|source| Error::SimulatorToken {
                path: token_file.into(),
                source,
            })?;
        let upstream = Arc::new(SimulatorUpstream::new(address, token.trim().to_owned())?);
        let root = workspace::prepare(directory)?;
        let lease = workspace::lease(&root, "hub")?;
        let path = workspace::hub_directory(&root)?;
        let mut engine = Self::start(|| {
            let core =
                Core::with_upstream(Arc::new(wechat_store::Store::open(&path)?), None, upstream)?;
            // Synthetic profiles use the simulator's fixture encryption key.
            core.configure_profile_format_key(&[9; 16])?;
            Ok(core)
        })?;
        engine._simulator_lease = Some(lease);
        Ok(engine)
    }

    /// Start the unmodified upstream simulator and log in through the normal sync path.
    pub fn preview(directory: Option<&Path>) -> Result<Self> {
        eprintln!("Preparing simulator preview…");
        let session = Session::start(directory)?;
        let mut engine = Self::open_simulator(
            &session.root,
            session.address,
            &session.root.join("simulator-token"),
        )?;
        engine.preview = Some(session);
        engine.login_preview("preview")?;
        Ok(engine)
    }

    pub fn simulator_directory(&self) -> Option<&Path> {
        self.preview.as_ref().map(|session| session.root.as_path())
    }

    fn login_preview(&self, account: &str) -> Result<()> {
        let session = self.preview.as_ref().ok_or(Error::SimulatorSession)?;
        let backend = self.backend();
        let accounts: Value = backend.accounts()?;
        if !accounts["items"]
            .as_array()
            .ok_or(Error::SimulatorResponse("account list"))?
            .iter()
            .any(|item| item["id"] == account)
        {
            backend.create_account(account)?;
        }
        let deadline = Instant::now() + Duration::from_secs(300);
        let mut login: Option<String> = None;
        loop {
            if Instant::now() >= deadline {
                return Err(Error::SimulatorLoginTimeout);
            }
            if let Some(id) = &login {
                let operation: Value = backend
                    .operation(account, id)?
                    .ok_or(Error::SimulatorResponse("missing login operation"))?;
                match operation["state"].as_str() {
                    Some("succeeded") => break,
                    Some("failed" | "expired" | "rejected" | "cancelled" | "needs_login") => {
                        return Err(Error::SimulatorLogin(operation["result"].clone()));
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
                        login = Some(
                            operation["id"]
                                .as_str()
                                .ok_or(Error::SimulatorResponse("missing login ID"))?
                                .into(),
                        )
                    }
                    Err(error) if has_code(&error, "operation_in_progress") => {}
                    Err(error) => return Err(error),
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        loop {
            if Instant::now() >= deadline {
                return Err(Error::SimulatorSyncTimeout);
            }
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
        let engine = Engine::preview(None).unwrap();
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
        assert!(root.join("simulator-token").is_file());
        drop(engine);
        assert!(!root.exists());
        assert!(std::net::TcpListener::bind(address).is_ok());
    }

    #[test]
    fn persistent_preview_reopens_without_seeding_duplicate_history() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("preview");
        let engine = Engine::preview(Some(&root)).unwrap();
        let count = message_count(&engine);
        drop(engine);
        let engine = Engine::preview(Some(&root)).unwrap();
        assert_eq!(message_count(&engine), count);
        drop(engine);
        assert!(root.join("hub/registry.sqlite").is_file());
    }
}
