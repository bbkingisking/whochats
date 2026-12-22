//! The UI never performs blocking I/O. One worker owns requests and local state;
//! reads may reconnect, but sends are submitted once and recovered by key.
use crate::stickers::{self, ImageKey, ImageLoad, Library, Pixels, StickerDraft};
use crate::{
    backend::{Backend, CatalogQuery},
    model::{Account, CatalogItem, CatalogPage, Chat, Message, Page, send_outcome, update_message},
    state::{ClientState, SendContent, SendStage},
};
mod ack;
mod error;
pub use error::{Error, Result};
use std::collections::{HashMap, VecDeque};

mod foreground;
mod history;
mod login;
mod media;
mod notifications;
mod prefetch;
mod startup;
use startup::{LocalPaths, Startup};
mod store;
pub mod updates;
pub use notifications::Notice;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::{
    path::PathBuf,
    sync::{
        Arc,
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

pub enum Command {
    Logout {
        account: String,
        delete_local: bool,
    },
    ProfileName {
        account: String,
        username: String,
        name: String,
    },
    HistoryReady,
    ReadAckReady,
    CollectionReady,
    BackendEvents {
        account: String,
        events: Vec<Value>,
        applied: tokio::sync::oneshot::Sender<bool>,
    },
    BackendStream {
        account: String,
        error: Option<String>,
        reconcile: bool,
    },
    RetrySend {
        key: String,
        new_key: String,
        created_at: Option<String>,
    },
    SendVideo {
        reply: Option<crate::replies::Draft>,
        thread: String,
        path: PathBuf,
        quality: crate::model::VideoSendQuality,
        key: String,
        created_at: Option<String>,
    },
    SendImage {
        reply: Option<crate::replies::Draft>,
        thread: String,
        path: PathBuf,
        key: String,
        created_at: Option<String>,
    },
    SendClipboardImage {
        reply: Option<crate::replies::Draft>,
        thread: String,
        image: crate::attachments::StagedImage,
        key: String,
        created_at: Option<String>,
    },
    DismissSend(String),
    StageReply {
        thread: String,
        draft: Option<crate::replies::Draft>,
    },
    SendReply {
        thread: String,
        text: String,
        draft: crate::replies::Draft,
        key: String,
        created_at: Option<String>,
    },
    CancelLogin,
    FlushDrafts,
    MarkRead {
        account: String,
        thread: String,
        version: String,
    },
    CreateProfile,
    Login {
        qr: bool,
    },
    Select(String),
    Draft {
        thread: String,
        text: String,
    },
    Send {
        thread: String,
        text: String,
        key: String,
        created_at: Option<String>,
    },
    StickerCollection(String),
    StageSticker {
        thread: String,
        draft: Option<StickerDraft>,
    },
    SendSticker {
        reply: Option<crate::replies::Draft>,
        thread: String,
        draft: StickerDraft,
        key: String,
        created_at: Option<String>,
    },
    PrepareSave(stickers::save::Save),
    SavePrepared {
        id: String,
        result: Result<Arc<stickers::save::Original>, String>,
    },
    ChoosingSave(String),
    SaveTo {
        id: String,
        path: PathBuf,
    },
    SaveFinished {
        id: String,
        result: Result<PathBuf, String>,
    },
    DismissSave(String),
    OpenVideo(ImageKey),
    VideoOpened {
        key: ImageKey,
        result: Result<(), String>,
    },
    StickerImage(ImageKey),
    StickerImageFinished {
        key: ImageKey,
        result: Result<Arc<Pixels>, String>,
    },
    Older {
        account: String,
        thread: String,
        before: String,
    },
    QuotePage {
        account: String,
        thread: String,
        before: String,
        request: String,
        active: Arc<std::sync::atomic::AtomicBool>,
    },
    Refresh,
    Lookup(String),
}
impl Command {
    /// A payload-free name suitable for diagnostics; drafts, credentials and media stay private.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Logout { .. } => "Logout",
            Self::ProfileName { .. } => "ProfileName",
            Self::ReadAckReady => "ReadAckReady",
            Self::HistoryReady => "HistoryReady",
            Self::CollectionReady => "CollectionReady",
            Self::BackendStream { .. } => "BackendStream",
            Self::BackendEvents { .. } => "BackendEvents",
            Self::RetrySend { .. } => "RetrySend",
            Self::SendVideo { .. } => "SendVideo",
            Self::SendImage { .. } => "SendImage",
            Self::SendClipboardImage { .. } => "SendClipboardImage",
            Self::DismissSend(..) => "DismissSend",
            Self::StageReply { .. } => "StageReply",
            Self::SendReply { .. } => "SendReply",
            Self::CancelLogin => "CancelLogin",
            Self::FlushDrafts => "FlushDrafts",
            Self::MarkRead { .. } => "MarkRead",
            Self::CreateProfile => "CreateProfile",
            Self::Login { .. } => "Login",
            Self::Select(..) => "Select",
            Self::Draft { .. } => "Draft",
            Self::Send { .. } => "Send",
            Self::StickerCollection(..) => "StickerCollection",
            Self::StageSticker { .. } => "StageSticker",
            Self::SendSticker { .. } => "SendSticker",
            Self::PrepareSave(..) => "PrepareSave",
            Self::SavePrepared { .. } => "SavePrepared",
            Self::ChoosingSave(..) => "ChoosingSave",
            Self::SaveTo { .. } => "SaveTo",
            Self::SaveFinished { .. } => "SaveFinished",
            Self::DismissSave(..) => "DismissSave",
            Self::OpenVideo(..) => "OpenVideo",
            Self::VideoOpened { .. } => "VideoOpened",
            Self::StickerImage(..) => "StickerImage",
            Self::StickerImageFinished { .. } => "StickerImageFinished",
            Self::Older { .. } => "Older",
            Self::QuotePage { .. } => "QuotePage",
            Self::Refresh => "Refresh",
            Self::Lookup(..) => "Lookup",
        }
    }
}

#[derive(Clone, Default)]
pub struct Snapshot {
    /// Monotonic within this worker, including command and error publications.
    pub revision: u64,
    pub generation: u64,
    pub notices: Arc<Vec<Notice>>,
    pub cached_startup: bool,
    startup_images: Option<std::sync::Weak<SyncSender<ImageKey>>>,
    pub needs_profile: bool,
    pub login: crate::login::Login,
    pub logout_operation: Option<String>,
    pub logout_unconfirmed: bool,
    pub account: Option<Account>,
    pub profile_name: Option<String>,
    pub chats: Vec<Chat>,
    pub selected: Option<String>,
    pub messages: Arc<Vec<Message>>,
    /// Incoming identities first learned by a live refresh of this selection.
    /// Older-page loads and initial history never advance this counter.
    pub incoming_arrivals: u64,
    pub quote_page: Option<(String, Option<String>)>,
    cached_history: Arc<Vec<CachedHistory>>,
    pub older: bool,
    pub local: ClientState,
    pub error: Option<String>,
    pub persistence_error: Option<String>,
    pub stickers: Library,
    pub sticker_images: Arc<HashMap<ImageKey, ImageLoad>>,
    pub media_save: Option<stickers::save::Save>,
    pub opening_videos: Arc<std::collections::HashSet<ImageKey>>,
}
impl Snapshot {
    pub fn reading_startup_images(&self) -> bool {
        self.startup_images.is_some()
    }

    pub fn request_startup_image(&self, key: &ImageKey) -> bool {
        self.startup_images
            .as_ref()
            .and_then(|tx| tx.upgrade())
            .is_some_and(|tx| tx.try_send(key.clone()).is_ok())
    }

    // The preview never supplies credentials, event cursors or live worker state.
    fn presentation(&self, cache: Option<&store::Restored>) -> Snapshot {
        let mut snapshot = self.clone();
        let (Some(cache), Some(id)) = (cache, &snapshot.local.account) else {
            return snapshot;
        };
        if snapshot.local.signed_out
            || snapshot.needs_profile
            || snapshot
                .account
                .as_ref()
                .is_some_and(|a| a.id != *id || a.authenticated)
        {
            return snapshot;
        }
        let account = snapshot.account.get_or_insert_with(|| Account {
            id: id.clone(),
            own_username: None,
            authenticated: false,
            connection: "reconnecting".into(),
        });
        if account.own_username.is_none() {
            account
                .own_username
                .clone_from(&snapshot.local.own_username);
        }
        snapshot.cached_startup = true;
        snapshot.chats = cache.chats.clone();
        snapshot.cached_history = Arc::new(cache.histories.clone());
        if let Some(thread) = snapshot.local.selected.clone()
            && snapshot.chats.iter().any(|chat| chat.id == thread)
            && !snapshot.select_cached(&thread)
        {
            snapshot.selected = Some(thread);
        }
        snapshot
    }

    /// Restore a cached conversation synchronously, before the worker handles selection.
    pub fn select_cached(&mut self, thread: &str) -> bool {
        if self.selected.as_deref() == Some(thread) {
            return true;
        }
        let Some(cached) = self.cached_history.iter().find(|h| h.thread == thread) else {
            return false;
        };
        self.selected = Some(thread.to_owned());
        self.messages = cached.messages.clone();
        self.incoming_arrivals = 0;
        self.older = cached.cursor.is_some();
        true
    }

    /// Keep a displayed cache hit while snapshots for earlier selections drain.
    pub fn retain_selection(&mut self, thread: &str, previous: &Self) {
        if self.account.as_ref().map(|a| &a.id) != previous.account.as_ref().map(|a| &a.id) {
            return;
        }
        let retaining_previous = self.selected.as_deref() != Some(thread)
            && previous.selected.as_deref() == Some(thread);
        if !self.select_cached(thread) && previous.selected.as_deref() == Some(thread) {
            self.selected = previous.selected.clone();
            self.messages = previous.messages.clone();
            self.older = previous.older;
        }
        if retaining_previous {
            self.incoming_arrivals = previous.incoming_arrivals;
        }
    }
}
pub struct Connection {
    pub drafts: crate::drafts::Mailbox,
    pub commands: SyncSender<Command>,
    pub updates: updates::Receiver,
}
#[derive(Clone)]
pub struct Settings {
    pub backend: Backend,
    pub state_file: PathBuf,
}
pub struct Session {
    stopped: Arc<std::sync::atomic::AtomicBool>,
    commands: SyncSender<Command>,
    thread: Option<thread::JoinHandle<()>>,
}
impl Drop for Session {
    fn drop(&mut self) {
        self.stopped
            .store(true, std::sync::atomic::Ordering::Release);
        let _ = self.commands.try_send(Command::FlushDrafts);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
pub fn start(settings: Settings) -> Result<(Connection, Session)> {
    start_with(move || Ok((settings, ())))
}

/// Initialize storage and the backend on the worker, retaining its owner until exit.
pub fn start_with<G: Send + 'static>(
    initialize: impl FnOnce() -> anyhow::Result<(Settings, G)> + Send + 'static,
) -> Result<(Connection, Session)> {
    start_inner(None, initialize, |_| None)
}

pub fn start_embedded(
    initialize: impl FnOnce() -> anyhow::Result<(Settings, crate::backend::Engine)> + Send + 'static,
) -> Result<(Connection, Session)> {
    start_inner(None, initialize, |owner| Some(owner))
}

/// A persistent installation knows both paths before opening the embedded hub.
pub fn start_local(directory: PathBuf, state_file: PathBuf) -> Result<(Connection, Session)> {
    start_inner(
        Some(LocalPaths {
            directory: directory.clone(),
            state: state_file.clone(),
            cache: crate::cache::root(),
        }),
        move || {
            use anyhow::Context;
            let engine = crate::backend::Engine::open(&directory)
                .with_context(|| format!("Could not open backend at {}", directory.display()))?;
            Ok((
                Settings {
                    backend: engine.backend(),
                    state_file,
                },
                engine,
            ))
        },
        |owner| Some(owner),
    )
}

fn start_inner<G: Send + 'static>(
    paths: Option<LocalPaths>,
    initialize: impl FnOnce() -> anyhow::Result<(Settings, G)> + Send + 'static,
    engine: for<'a> fn(&'a mut G) -> Option<&'a mut crate::backend::Engine>,
) -> Result<(Connection, Session)> {
    let (commands, rx) = mpsc::sync_channel(128);
    let (tx, updates) = updates::channel(8);
    let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop = stopped.clone();
    let event_commands = commands.clone();

    let drafts = crate::drafts::Mailbox::default();
    let inbox = drafts.clone();
    let worker_thread = thread::Builder::new()
        .name("whochats-backend".into())
        .spawn(move || {
            log::debug!("Backend worker starting");
            let started = Instant::now();
            let initialized = startup::initialize(paths.as_ref(), initialize, &tx, &inbox);
            let startup::Ready {mut settings, mut owner, _lease, mut startup, published} = match initialized {
                Ok(ready) => ready,
                Err(error) => {
                    log::error!("Backend initialization failed; publishing startup error to UI");
                    let _ = tx.send(Snapshot {
                        error: Some(format!("Could not start Whochats: {error:#}")),
                        ..Snapshot::default()
                    });
                    return;
                }
            };
            if !published && stop.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            let mut next_view = Snapshot::default();
            loop {
                let engine = engine(&mut owner);
                let first = engine.is_some() && next_view.generation == 0 && !published;
                if first {
                    startup.restore(settings.backend.cache_namespace());
                }
                let mut worker = match Worker::open(settings.clone(), &event_commands, next_view, startup) {
                    Ok(worker) => worker,
                    Err(error) => {
                        let _ = tx.send(Snapshot {error: Some(error.to_string()), ..Default::default()});
                        return;
                    }
                };
                if first {
                    // Route the first window before attempting any network reads.
                    let _ = tx.send(worker.view.presentation(worker.startup.as_ref()));
                }
                let mut erase = None;
                log::debug!(
                    "Backend worker ready (elapsed_us={}, outbox={})",
                    started.elapsed().as_micros(),
                    worker.view.local.outbox.len()
                );
                let mut next_poll = Some(Instant::now());
                let mut next_operation = None;
                let mut full_refresh = true;
                let mut profile = None;
                let mut stream: Option<crate::backend::EventStream> = None;
                let mut save_due: Option<Instant> = None;
                while !stop.load(std::sync::atomic::Ordering::Acquire) {
                    match inbox.drain_into(&mut worker.view.local) {
                        Ok(true) => save_due = Some(Instant::now() + Duration::from_millis(300)),
                        Ok(false) => {}
                        Err(error) => worker.view.persistence_error = Some(error.to_string()),
                    }
                    let retry_history = worker.reader.as_ref().and_then(|r| r.deadline());
                    let deadline = [save_due, worker.journal_due, next_poll, next_operation, retry_history].into_iter().flatten().min()
                        .unwrap_or_else(|| Instant::now() + Duration::from_secs(86400));
                    let wait = deadline.saturating_duration_since(Instant::now());
                    let wait = if worker.prefetch.busy() {
                        wait.min(Duration::from_millis(100))
                    } else {
                        wait
                    };
                    match rx.recv_timeout(wait) {
                        Ok(command) => {
                            if stop.load(std::sync::atomic::Ordering::Acquire) {
                                worker.retain_edit(command);
                                break;
                            }
                            match inbox.drain_into(&mut worker.view.local) {
                                Ok(true) => {
                                    save_due = Some(Instant::now() + Duration::from_millis(300))
                                }
                                Ok(false) => {}
                                Err(error) => worker.view.persistence_error = Some(error.to_string()),
                            }
                            if matches!(
                                command,
                                Command::Draft { .. }
                                    | Command::StageSticker { .. }
                                    | Command::StageReply { .. }
                            ) {
                                save_due = Some(Instant::now() + Duration::from_millis(300));
                            }
                            let result = match command {
                                Command::Logout { account, delete_local: true } => {
                                    if !worker.view.account.as_ref().is_some_and(|a| a.id == account && a.authenticated) {
                                        continue;
                                    }
                                    if engine.is_none() {
                                        worker.view.error = Some("Cannot delete data from an externally managed backend.".into());
                                        let _ = tx.send(worker.view.clone());
                                        continue;
                                    };
                                    match worker.logout(&account) {
                                        Err(error) => Err(error),
                                        Ok(()) => {
                                            erase = engine.map(|engine| (engine, account));
                                            break;
                                        }
                                    }
                                }
                                Command::ReadAckReady | Command::HistoryReady | Command::CollectionReady => Ok(()),
                                Command::BackendEvents { account, events, applied } => {
                                    let result = if worker.view.account.as_ref().is_some_and(|a| a.id == account) {
                                        worker.consume_stream(events)
                                    } else { Ok(()) };
                                    let _ = applied.send(result.is_ok());
                                    result
                                }
                                Command::BackendStream { account, error, reconcile }
                                    if worker.view.account.as_ref().is_some_and(|a| a.id == account) => {
                                    if error.is_some() || reconcile {
                                        worker.invalidate_history();
                                    }
                                    if let Some(error) = error {
                                        if error.contains("event_cursor_expired") {
                                            next_poll = Some(Instant::now());
                                        }
                                        worker.view.error = Some(error);
                                        if let Some(account) = &mut worker.view.account {
                                            account.connection = "unavailable".into();
                                        }
                                    } else {
                                        log::debug!("Refreshing after stream activity (reconcile={reconcile})");
                                        if reconcile && worker.initialized && worker.events.is_some() {
                                            let result = worker.poll_mode_with_events(true, false);
                                            worker.view.error = result.err().map(|error| error.to_string());
                                            next_poll = worker.retry_delay().map(|delay| Instant::now() + delay);
                                        } else {
                                            next_poll = Some(Instant::now());
                                            full_refresh |= reconcile;
                                        }
                                    }
                                    Ok(())
                                }
                                command => worker.command(command),
                            };
                            if let Err(error) = result {
                                worker.view.error = Some(error.to_string());
                            }
                        }
                        Err(RecvTimeoutError::Disconnected) => break,
                        Err(RecvTimeoutError::Timeout) => {}
                    }
                    // Busy queues may never time out. Service both deadlines after
                    // commands too, without letting switches postpone draft saves.
                    let now = Instant::now();
                    if save_due.is_some_and(|due| due <= now) || worker.journal_due.is_some_and(|due| due <= now) {
                        if let Err(error) = worker.save() {
                            worker.view.error = Some(error.to_string());
                        }
                        save_due = None;
                    }
                    if let Err(error) = worker.drive_acks() {
                        log::warn!("Read acknowledgement failed ({})", error.kind());
                        worker.view.error = Some(error.to_string());
                    }
                    if next_poll.is_some_and(|due| Instant::now() >= due) {
                        let started = Instant::now();
                        let initial = !worker.initialized;
                        let result = worker.poll_mode(full_refresh);
                        log::debug!("worker poll initial={initial} full={full_refresh} ok={} elapsed_us={}", result.is_ok(), started.elapsed().as_micros());
                        full_refresh = false;
                        if let Err(error) = &result {
                            log::warn!("Backend refresh failed ({})", error.kind());
                        }
                        worker.view.error = result.err().map(|e| e.to_string());
                        if worker.view.error.is_some()
                            && let Some(account) = &mut worker.view.account
                        {
                            account.connection = "unavailable".into();
                        }
                        next_poll = worker.retry_delay().map(|delay| Instant::now() + delay);
                        next_operation = worker.operation_delay().map(|delay| Instant::now() + delay);
                    } else if next_operation.is_some_and(|due| Instant::now() >= due) {
                        match worker.poll_operations() {
                            Ok(refresh_account) => {
                                worker.view.error = None;
                                if refresh_account {
                                    next_poll = Some(Instant::now());
                                    full_refresh = true;
                                }
                                next_operation = worker.operation_delay().map(|delay| Instant::now() + delay);
                            }
                            Err(error) => {
                                log::warn!("Operation status check failed ({})", error.kind());
                                worker.view.error = Some(error.to_string());
                                next_operation = Some(Instant::now() + Duration::from_secs(5));
                            }
                        }
                    }
                    let identity = worker.view.account.as_ref()
                        .filter(|a| a.authenticated && a.connection == "online")
                        .and_then(|a| Some((a.id.clone(), a.own_username.clone()?)));
                    if profile != identity {
                        profile = identity;
                        worker.view.profile_name = None;
                        if let Some((account, username)) = profile.clone() {
                            let backend = worker.settings.backend.clone();
                            let commands = event_commands.clone();
                            thread::spawn(move || {
                                if let Ok(Some(name)) = backend.profile_name(&account, &username) {
                                    let _ = commands.send(Command::ProfileName { account, username, name });
                                }
                            });
                        }
                    }
                    if let Some(account) = worker.view.account.as_ref() {
                        if stream.as_ref().is_none_or(|stream| stream.account != account.id) {
                            stream = None;
                            match worker.settings.backend.watch(account.id.clone(), worker.events.clone(), event_commands.clone()) {
                                Ok(watch) => stream = Some(watch),
                                Err(error) => {
                                    worker.view.error = Some(error.to_string());
                                    next_poll = Some(Instant::now() + Duration::from_secs(5));
                                }
                            }
                        }
                        if let Some(stream) = &stream {
                            stream.checkpoint(worker.events.clone());
                        }
                    } else {
                        stream = None;
                    }
                    // Commands can admit an operation after the last refresh.
                    if next_poll.is_none() {
                        next_poll = worker.retry_delay().map(|delay| Instant::now() + delay);
                    }
                    next_operation = worker.operation_delay().map(|delay| {
                        next_operation.unwrap_or_else(|| Instant::now() + delay)
                    });
                    if let Err(error) = worker.drive_history() {
                        worker.view.error = Some(error.to_string());
                    }
                    // A steady event stream need never leave a timeout for prefetch.
                    worker.drive_prefetch();
                    worker.finish_collection();
                    worker.persist();
                    worker.snapshot_history();
                    worker.view.revision = worker.view.revision.saturating_add(1);
                    let mut snapshot = worker.view.presentation(worker.startup.as_ref());
                    if snapshot.error.is_none() {
                        snapshot.error = worker.reader.as_ref().and_then(|r|r.error.clone());
                    }
                    if tx.send(snapshot).is_err() {
                        break;
                    }
                }
                if let Some((engine, account)) = erase {
                    drop(stream);
                    worker.view.revision += 1;
                    let _ = tx.send(worker.view.clone());
                    next_view = Snapshot {
                        generation: worker.view.generation + 1,
                        revision: worker.view.revision,
                        logout_unconfirmed: !worker.confirm_remote_logout(),
                        ..Default::default()
                    };
                    // Stop all cache writers before removing the profile. Discard old
                    // requests and edits instead of replaying them on the new account.
                    let local = std::mem::take(&mut worker.view.local);
                    drop(worker);
                    if let Err(error) = engine.erase_account(&settings.state_file, &local, &account) {
                        next_view.error = Some(format!("Signed out, but local cleanup could not finish: {error}. Restart Whochats."));
                        next_view.revision += 1;
                        let _ = tx.send(next_view);
                        return;
                    }
                    settings.backend = engine.backend();
                    startup = match Startup::load(&settings.state_file, crate::cache::root()) {
                        Ok(startup) => startup,
                        Err(error) => {
                            next_view.error = Some(error.to_string());
                            let _ = tx.send(next_view);
                            return;
                        }
                    };
                    if let Some(paths) = &paths {
                        startup.local.cache_identity = crate::state::CacheIdentity::read(&paths.directory, settings.backend.cache_namespace());
                    }
                    for _ in rx.try_iter() {}
                    let _ = inbox.drain_into(&mut ClientState::default());
                    continue;
                }
                log::debug!("Backend worker stopping; draining queued edits");
                // Preserve edits queued behind a slow read, but never start queued sends on exit.
                for command in rx.try_iter() {
                    worker.retain_edit(command);
                }
                let _ = inbox.drain_into(&mut worker.view.local);
                if let Err(error) = worker.save() {
                    log::error!("Could not persist state at shutdown ({})", error.kind());
                }
                log::debug!("Backend worker stopped");
                break;
            }
        })?;
    Ok((
        Connection {
            commands: commands.clone(),
            updates,
            drafts,
        },
        Session {
            stopped,
            commands: commands.clone(),
            thread: Some(worker_thread),
        },
    ))
}
struct Worker {
    settings: Settings,
    backend: Option<Backend>,
    view: Snapshot,
    cursor: Option<String>,
    events: Option<String>,
    media: Option<stickers::Pool>,
    initialized: bool,
    automatic_login_started: bool,
    // Oldest visited first. The active conversation lives only in `view`.
    history: VecDeque<CachedHistory>,
    acks: ack::Acks,
    reader: Option<foreground::Reader>,
    dirty: std::collections::HashSet<String>,
    notification_events: notifications::Events,
    prefetch: prefetch::Prefetch,
    journal_due: Option<Instant>,
    collection_loader: media::CollectionLoader,
    stale_avatars: Vec<ImageKey>,
    startup: Option<store::Restored>,
    store: store::Store,
    /// Commits seen per cached conversation since its last history read.
    unconfirmed: HashMap<String, std::collections::HashSet<String>>,
}
const HISTORY_CONVERSATIONS: usize = 50;
const HISTORY_MESSAGES: usize = 10_000;
#[derive(Clone)]
struct CachedHistory {
    thread: String,
    messages: Arc<Vec<Message>>,
    cursor: Option<String>,
}
impl Worker {
    fn open(
        settings: Settings,
        event_commands: &SyncSender<Command>,
        view: Snapshot,
        startup: Startup,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            backend: Some(settings.backend.clone()),
            settings,
            view: Snapshot {
                local: startup.local,
                sticker_images: startup.images,
                ..view
            },
            cursor: None,
            events: None,
            acks: ack::Acks::start(event_commands.clone())?,
            media: Some(stickers::Pool::new(
                event_commands.clone(),
                Default::default(),
            )?),
            initialized: false,
            automatic_login_started: false,
            history: VecDeque::new(),
            reader: foreground::Reader::start(event_commands.clone())
                .map_err(|error| log::warn!("Using synchronous history reads: {error}"))
                .ok(),
            dirty: Default::default(),
            notification_events: notifications::Events::default(),
            prefetch: prefetch::Prefetch::default(),
            journal_due: None,
            collection_loader: media::CollectionLoader::new(event_commands.clone()),
            stale_avatars: startup.stale_avatars,
            startup: startup.restored,
            store: startup.store,
            unconfirmed: HashMap::new(),
        })
    }
    fn retain_edit(&mut self, command: Command) {
        if matches!(
            command,
            Command::Draft { .. } | Command::StageSticker { .. } | Command::StageReply { .. }
        ) {
            let _ = self.command(command);
        }
    }
    fn backend(&self) -> Result<&Backend> {
        self.backend.as_ref().ok_or(Error::BackendUnavailable)
    }
    fn catalog<T: DeserializeOwned>(
        &self,
        kind: &'static str,
        subject: Option<&str>,
        query: CatalogQuery,
    ) -> Result<T> {
        let account = self.view.account.as_ref().ok_or(Error::NoAccount)?;
        Ok(self.backend()?.catalog(&account.id, kind, subject, query)?)
    }
    fn save(&mut self) -> Result<()> {
        log::trace!(
            "Persisting client state (outbox={})",
            self.view.local.outbox.len()
        );
        let started = Instant::now();
        self.journal_due = None;
        let result = self.view.local.save(&self.settings.state_file);
        log::debug!(
            "state save ok={} elapsed_us={}",
            result.is_ok(),
            started.elapsed().as_micros()
        );
        self.view.persistence_error = result
            .as_ref()
            .err()
            .map(|error| format!("Could not save your drafts: {error}"));
        if result.is_ok() {
            self.view.local.cleanup_staged_images();
        }
        result.map_err(Error::State)
    }
    fn retry_delay(&self) -> Option<Duration> {
        if self.view.error.is_some()
            || self.view.account.is_none()
            || (!self.initialized && !self.automatic_login_started)
        {
            return Some(Duration::from_secs(5));
        }
        if self.view.account.as_ref().is_some_and(|a| a.authenticated) && self.events.is_none() {
            return Some(Duration::ZERO);
        }
        None
    }
    fn pending_send(&self, send: &crate::state::PendingSend) -> bool {
        !send.dismissed
            && self
                .view
                .account
                .as_ref()
                .is_some_and(|a| a.id == send.account)
            && matches!(send.stage, SendStage::Pending(_))
    }
    fn login_needs_account(&self) -> bool {
        self.view
            .login
            .operation
            .as_ref()
            .is_some_and(|op| op.state == "succeeded")
            && self.view.account.as_ref().is_some_and(|a| !a.authenticated)
    }
    fn operation_delay(&self) -> Option<Duration> {
        let admitted_login = self.view.local.login.as_ref().is_some_and(|attempt| {
            attempt.operation.is_some()
                && self
                    .view
                    .account
                    .as_ref()
                    .is_some_and(|a| a.id == attempt.account)
        });
        (self.view.logout_operation.is_some()
            || admitted_login
            || self.login_needs_account()
            || self
                .view
                .local
                .outbox
                .iter()
                .any(|send| self.pending_send(send)))
        .then_some(Duration::from_secs(1))
    }
    /// A pending receipt must never schedule a general account/event refresh.
    fn poll_operations(&mut self) -> Result<bool> {
        log::debug!("Checking pending operation status");
        self.poll_logout()?;
        self.poll_login()?;
        if self.login_needs_account() {
            return Ok(true);
        }
        let keys: Vec<_> = self
            .view
            .local
            .outbox
            .iter()
            .filter(|send| self.pending_send(send))
            .map(|send| send.key.clone())
            .collect();
        for key in keys {
            self.lookup(&key)?;
        }
        Ok(false)
    }
    fn poll(&mut self) -> Result<()> {
        self.poll_mode(true)
    }
    fn poll_mode(&mut self, full: bool) -> Result<()> {
        self.poll_mode_with_events(full, true)
    }
    fn poll_mode_with_events(&mut self, full: bool, read_events: bool) -> Result<()> {
        log::trace!(
            "Polling backend (chats={}, messages={}, outbox={})",
            self.view.chats.len(),
            self.view.messages.len(),
            self.view.local.outbox.len()
        );
        if self.view.persistence_error.is_some() {
            let _ = self.save();
        }
        let page: Page<Account> = self.backend()?.accounts()?;
        self.view.needs_profile = page.items.is_empty();
        if self.view.needs_profile {
            self.prefetch.reset();
            self.cancel_reads();
            self.view.account = None;
            self.startup = None;
            return self.create_profile();
        }
        if page.items.len() != 1 || page.next_cursor.is_some() {
            self.prefetch.reset();
            return Err(Error::MultipleAccounts);
        }
        let account = page.items.into_iter().next().ok_or(Error::NoAccount)?;
        if self
            .view
            .local
            .account
            .as_ref()
            .is_some_and(|id| id != &account.id)
        {
            self.prefetch.reset();
            return Err(Error::JournalAccountMismatch);
        }
        let initial = !self.initialized;
        let reconnected = account.connection == "online"
            && self
                .view
                .account
                .as_ref()
                .is_some_and(|old| old.connection != "online");
        let full = full
            || self
                .view
                .account
                .as_ref()
                .is_none_or(|old| old.authenticated != account.authenticated);
        if self
            .view
            .account
            .as_ref()
            .is_none_or(|old| old.id != account.id)
            || !account.authenticated
        {
            self.prefetch.reset();
            self.cancel_reads();
            self.invalidate_history();
        }
        self.view.local.account = Some(account.id.clone());
        if account.authenticated
            && !self.view.local.signed_out
            && let Some(username) = &account.own_username
            && self.view.local.own_username.as_ref() != Some(username)
        {
            self.view.local.own_username = Some(username.clone());
            self.journal_due = Some(Instant::now() + Duration::from_millis(300));
        }
        self.view.account = Some(account);
        self.refresh_startup_avatars();
        self.poll_login()?;
        if self.view.account.as_ref().is_some_and(|a| !a.authenticated) {
            self.prefetch.reset();
            self.sign_in_automatically()?;
            return Ok(());
        }
        if initial && self.events.is_none() {
            self.restore_cache();
            self.check_restored_cursor()?;
        }
        // Establish the baseline before any catalog reads. Changes committed
        // during startup are replayed below, including across multiple pages.
        // A restored cursor instead replays what changed while closed.
        if initial && self.events.is_none() {
            let account = self.view.account.as_ref().ok_or(Error::NoAccount)?;
            self.events = Some(self.event_boundary(&account.id)?);
        }
        let mut warm_unread = initial || full || reconnected;
        if warm_unread {
            self.chats()?;
        }
        if initial {
            let selected = self
                .view
                .local
                .selected
                .clone()
                .filter(|id| self.view.chats.iter().any(|c| &c.id == id));
            if let Some(selected) = selected {
                self.select(selected)?;
            }
            self.recover()?;
            self.initialized = true;
        }
        self.follow_pending();
        let account_id = self
            .view
            .account
            .as_ref()
            .ok_or(Error::NoAccount)?
            .id
            .clone();
        if !read_events {
            if full && self.view.selected.is_some() {
                self.latest(false)?;
            }
            if warm_unread {
                self.prefetch_unread();
            }
            return Ok(());
        }
        let replay_started = Instant::now();
        let mut refresh_selected = full && !initial;
        let events = match self.event_batch(&account_id, self.events.as_deref()) {
            Err(error) if crate::backend::has_code(&error, "event_cursor_expired") => {
                // Establish a fresh boundary before rebuilding, just as at launch.
                // Keep the expired checkpoint until all reads have succeeded.
                let baseline = self.event_boundary(&account_id)?;
                self.prefetch.reset();
                warm_unread = true;
                self.history.clear();
                self.unconfirmed.clear();
                self.cancel_reads();
                // The open stretch missed the same changes. Drop it now: a
                // queued reset must not leave it to be saved or merged again.
                self.view.messages = Arc::new(Vec::new());
                self.cursor = None;
                self.view.older = false;
                self.chats()?;
                if self.view.selected.is_some() {
                    self.latest(true)?;
                }
                refresh_selected = false;
                self.event_batch(&account_id, Some(&baseline))?
            }
            result => result?,
        };
        log::debug!(
            "event read count={} elapsed_us={}",
            events.items.len(),
            replay_started.elapsed().as_micros()
        );
        self.apply_events(
            &account_id,
            &events.items,
            events.next_cursor,
            refresh_selected,
        )?;
        if warm_unread {
            self.prefetch_unread();
        }
        Ok(())
    }
    fn event_boundary(&self, account: &str) -> Result<String> {
        let baseline: Page<Value> = self.backend()?.events(account, None, 100)?;
        baseline.next_cursor.ok_or(Error::EventBoundary)
    }
    fn event_batch(&self, account: &str, after: Option<&str>) -> Result<Page<Value>> {
        // A single hint may cover several pages, with no later wakeup.
        let mut batch: Page<Value> = self.backend()?.events(account, after, 100)?;
        let mut count = batch.items.len();
        let mut previous = after.map(str::to_owned);
        while after.is_some() && count == 100 {
            let cursor = batch.next_cursor.take().ok_or(Error::EventBoundary)?;
            if previous.as_ref() == Some(&cursor) {
                return Err(Error::EventBoundary);
            }
            let page: Page<Value> = self.backend()?.events(account, Some(&cursor), 100)?;
            previous = Some(cursor);
            count = page.items.len();
            batch.items.extend(page.items);
            batch.next_cursor = page.next_cursor;
        }
        Ok(batch)
    }
    fn consume_stream(&mut self, events: Vec<Value>) -> Result<()> {
        if !self.initialized {
            self.poll_mode(true)?;
        }
        let boundary = self
            .events
            .as_deref()
            .and_then(|cursor| cursor.parse::<u64>().ok());
        let events: Vec<_> = events
            .into_iter()
            .filter(|event| {
                event["cursor"]
                    .as_str()
                    .and_then(|cursor| cursor.parse::<u64>().ok())
                    .is_some_and(|cursor| boundary.is_none_or(|boundary| cursor > boundary))
            })
            .collect();
        if events.is_empty() {
            return Ok(());
        }
        let next_cursor = events
            .last()
            .and_then(|event| event["cursor"].as_str())
            .map(str::to_owned);
        let account = self
            .view
            .account
            .as_ref()
            .ok_or(Error::NoAccount)?
            .id
            .clone();
        let account_changed = events.iter().any(|event| {
            event["kind"]
                .as_str()
                .is_some_and(|kind| kind.starts_with("account."))
        });
        if account_changed {
            self.poll_mode_with_events(false, false)?;
        }
        if events
            .iter()
            .any(|event| matches!(event["kind"].as_str(), Some("send.updated" | "job.updated")))
        {
            self.follow_receipts(Some(&events));
        }
        self.apply_events(&account, &events, next_cursor, false)
    }
    fn apply_events(
        &mut self,
        account_id: &str,
        events: &[Value],
        next_cursor: Option<String>,
        full: bool,
    ) -> Result<()> {
        let summaries_changed = events.iter().any(|event| {
            matches!(
                event["kind"].as_str(),
                Some(
                    "message.committed"
                        | "message.updated"
                        | "message.recalled"
                        | "thread.updated"
                        | "thread.read-state"
                        | "group.updated"
                        | "contact.updated"
                        | "contacts.labels.updated"
                        | "metadata.changed"
                )
            )
        });
        if !full && summaries_changed {
            self.chats()?;
        }
        self.notification_events
            .observe(account_id, self.events.is_some(), events);
        let published = self.view.notices.last().map_or(0, |notice| notice.serial);
        if self
            .notification_events
            .needs_summary(published, &self.view.chats)
        {
            // A commit can race the summaries fetched above. Refresh once for
            // this batch before interpreting unread/mute state or preview text.
            // On failure the log remains pending and the event cursor stays put.
            self.chats()?;
        }
        self.view.notices = Arc::new(self.notification_events.notices());
        self.observe_prefetch(events);
        let mut selected_changed = false;
        let mut updated = std::collections::HashSet::new();
        // Point reads return current state. Resolve each identity once, and
        // process removals before any earlier edit of the same message.
        for event in events.iter().rev() {
            let kind = event["kind"].as_str().unwrap_or_default();
            let id = event.pointer("/data/messageId").and_then(Value::as_str);
            let thread = event.pointer("/data/threadId").and_then(Value::as_str);
            let affects_selection = thread.is_none_or(|t| self.view.selected.as_deref() == Some(t));
            if kind.starts_with("message.") {
                // A late commit can fall inside the loaded range without
                // changing lastMessage. Remember it even if prefetch fails.
                if let Some(thread) = thread {
                    if self.history.iter().any(|h| h.thread == thread) {
                        self.dirty.insert(thread.to_owned());
                    }
                } else {
                    self.dirty
                        .extend(self.history.iter().map(|h| h.thread.clone()));
                }
                if affects_selection
                    && matches!(kind, "message.updated" | "message.recalled")
                    && let Some(reader) = &mut self.reader
                {
                    reader.invalidate();
                }
                if affects_selection
                    && (!matches!(kind, "message.updated" | "message.recalled")
                        || id.is_none_or(|id| !self.view.messages.iter().any(|m| m.id == id)))
                {
                    selected_changed = true;
                }
            }
            if kind == "message.committed"
                && let (Some(thread), Some(id)) = (thread, id)
                && (self.view.selected.as_deref() == Some(thread)
                    || self.history.iter().any(|h| h.thread == thread))
            {
                self.unconfirmed
                    .entry(thread.to_owned())
                    .or_default()
                    .insert(id.to_owned());
            }
            let Some(id) = id else {
                continue;
            };
            if !updated.insert(id) {
                continue;
            }
            if kind == "message.recalled" && event["data"]["removed"] == true {
                if self.view.messages.iter().any(|m| m.id == id) {
                    Arc::make_mut(&mut self.view.messages).retain(|m| m.id != id);
                    // Refill when the newest page loses an item.
                    selected_changed = true;
                }
                for history in &mut self.history {
                    if history.messages.iter().any(|m| m.id == id) {
                        Arc::make_mut(&mut history.messages).retain(|m| m.id != id);
                    }
                }
                continue;
            }
            // Commits are covered by the range read. Looking up each known
            // commit during replay could turn a single page into 100 requests.
            if kind == "message.committed" {
                continue;
            }
            let active = self.view.messages.iter().any(|m| m.id == id);
            if active
                || self
                    .history
                    .iter()
                    .any(|h| h.messages.iter().any(|m| m.id == id))
            {
                let message: Message = self.backend()?.message(account_id, id)?;
                if active {
                    update_message(
                        Arc::make_mut(&mut self.view.messages).as_mut_slice(),
                        message.clone(),
                    );
                }
                for history in &mut self.history {
                    if history.messages.iter().any(|m| m.id == id) {
                        update_message(
                            Arc::make_mut(&mut history.messages).as_mut_slice(),
                            message.clone(),
                        );
                    }
                }
            }
        }
        let receipt_changed = self.view.selected.as_ref().is_some_and(|thread| {
            self.dirty.contains(thread)
                && self.view.local.outbox.iter().any(|send| {
                    send.account == account_id
                        && &send.thread == thread
                        && send.stage == SendStage::Accepted
                        && send.awaiting_history
                        && events
                            .iter()
                            .any(|event| receipt_event_matches(send, event))
                })
        });
        if self.view.selected.is_some() && (full || selected_changed || receipt_changed) {
            self.latest(false)?;
        }
        self.events = next_cursor;
        Ok(())
    }
    fn chats(&mut self) -> Result<()> {
        let started = Instant::now();
        let mut items = Vec::new();
        let mut cursor = None;
        loop {
            let page: CatalogPage<Chat> = self.catalog(
                "threads",
                None,
                CatalogQuery {
                    limit: Some(200),
                    cursor,
                },
            )?;
            for item in page.items {
                match item {
                    CatalogItem::Resource(chat) => items.push(chat),
                    CatalogItem::Removed { id, .. } => items.retain(|chat| chat.id != id),
                }
            }
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
            if items.len() > 10000 {
                return Err(Error::TooManyChats);
            }
        }
        log::debug!(
            "thread list count={} elapsed_us={}",
            items.len(),
            started.elapsed().as_micros()
        );
        self.view.chats = items;
        self.store.chats_changed();
        Ok(())
    }
    /// Resume from the previous session's records for this profile. Restored
    /// conversations keep their stale marks; the restored event cursor then
    /// replays edits, recalls and commits made while Whochats was closed.
    fn restore_cache(&mut self) {
        let (Some(backend), Some(account)) = (&self.backend, &self.view.account) else {
            return;
        };
        let Some(mut restored) = self
            .startup
            .take()
            .or_else(|| self.store.restore(backend.cache_namespace(), &account.id))
        else {
            return;
        };
        if restored.histories.is_empty() && restored.chats.is_empty() {
            return;
        }
        // An already open conversation stays authoritative in the view.
        let selected = self.view.selected.clone();
        restored
            .histories
            .retain(|h| Some(&h.thread) != selected.as_ref());
        self.history = restored.histories.into();
        self.trim_history();
        self.dirty.extend(restored.stale);
        self.unconfirmed.extend(restored.unconfirmed);
        if self.view.chats.is_empty() {
            self.view.chats = restored.chats;
        }
        // Without a cursor the restored records cannot be reconciled with
        // changes made while closed. Refresh each one when it is opened.
        match restored.events {
            Some(events) => self.events = Some(events),
            None => self.invalidate_history(),
        }
    }

    /// A cursor beyond the backend's newest event would silently skip
    /// everything up to it. Such a copy is not ours to trust.
    fn check_restored_cursor(&mut self) -> Result<()> {
        let Some(restored) = self.events.as_deref() else {
            return Ok(());
        };
        let account = self
            .view
            .account
            .as_ref()
            .ok_or(Error::NoAccount)?
            .id
            .clone();
        let boundary = self.event_boundary(&account)?;
        let ahead = match (restored.parse::<u64>(), boundary.parse::<u64>()) {
            (Ok(restored), Ok(boundary)) => restored > boundary,
            _ => true,
        };
        if ahead {
            log::warn!(
                "Stored event cursor is ahead of the backend; discarding cached conversations"
            );
            self.history.clear();
            self.dirty.clear();
            self.unconfirmed.clear();
            self.view.chats.clear();
            self.events = Some(boundary);
        }
        Ok(())
    }

    fn persist(&mut self) {
        if !self.initialized {
            return;
        }
        let (Some(backend), Some(account), Some(events)) =
            (&self.backend, &self.view.account, self.events.as_deref())
        else {
            return;
        };
        let mut entries: Vec<_> = self
            .history
            .iter()
            .map(|h| store::Entry {
                thread: &h.thread,
                messages: &h.messages,
                older: h.cursor.as_deref(),
                stale: self.dirty.contains(&h.thread),
                unconfirmed: self.unconfirmed.get(&h.thread),
            })
            .collect();
        if let Some(thread) = &self.view.selected {
            entries.push(store::Entry {
                thread,
                messages: &self.view.messages,
                older: self.cursor.as_deref(),
                stale: self.dirty.contains(thread),
                unconfirmed: self.unconfirmed.get(thread),
            });
        }
        let _ = self.store.sync(
            backend.cache_namespace(),
            &account.id,
            &entries,
            &self.view.chats,
            events,
        );
    }

    /// A finished history read placed every ID it was given: in the fresh
    /// pages, in the kept stretch, or below a dropped prefix.
    fn confirm(&mut self, thread: &str, ids: &std::collections::HashSet<String>) {
        if let Some(pending) = self.unconfirmed.get_mut(thread) {
            pending.retain(|id| !ids.contains(id));
            if pending.is_empty() {
                self.unconfirmed.remove(thread);
            }
        }
    }

    fn invalidate_history(&mut self) {
        self.dirty
            .extend(self.history.iter().map(|h| h.thread.clone()));
        self.dirty.extend(self.view.selected.iter().cloned());
        self.prefetch.reset();
    }

    fn history_current(&self, thread: &str) -> bool {
        let reason = self.history_refresh_reason(thread);
        if let Some(reason) = reason {
            log::debug!("Refreshing cached history reason={reason}");
        }
        reason.is_none()
    }

    fn history_refresh_reason(&self, thread: &str) -> Option<&'static str> {
        if !self.initialized || self.events.is_none() {
            return Some("no_checkpoint");
        }
        let Some(account) = self
            .view
            .account
            .as_ref()
            .filter(|a| a.authenticated && a.connection == "online")
        else {
            return Some("offline");
        };
        if self.dirty.contains(thread) {
            return Some("invalidated");
        }
        // awaiting_history tracks local bubble reconciliation. An accepted
        // send may predate the loaded range, and failed sends may never appear.
        if self.view.local.outbox.iter().any(|s| {
            s.account == account.id && s.thread == thread && !s.dismissed && s.stage.in_progress()
        }) {
            return Some("send_in_progress");
        }
        let Some(chat) = self.view.chats.iter().find(|c| c.id == thread) else {
            return Some("missing_summary");
        };
        let Some(last) = chat.last_message.as_ref().and_then(|m| m.id.as_deref()) else {
            return Some("missing_preview_id");
        };
        if self.view.messages.last().is_none_or(|m| m.id != last) {
            return Some("preview_mismatch");
        }
        None
    }

    fn snapshot_history(&mut self) {
        // Share message Arcs with the UI; it must not wait on the worker to switch.
        let mut history: Vec<_> = self.history.iter().cloned().collect();
        if let Some(thread) = self.view.selected.clone() {
            history.push(CachedHistory {
                thread,
                messages: self.view.messages.clone(),
                cursor: self.cursor.clone(),
            });
        }
        self.dirty
            .retain(|id| history.iter().any(|h| h.thread == *id));
        self.unconfirmed
            .retain(|id, _| history.iter().any(|h| h.thread == *id));
        self.view.cached_history = Arc::new(history);
    }
    fn cache_current(&mut self) {
        if let Some(thread) = self.view.selected.clone() {
            self.history.push_back(CachedHistory {
                thread,
                messages: self.view.messages.clone(),
                cursor: self.cursor.clone(),
            });
        }
        // Until selection changes, the active messages also live in history.
        while self.history.len() >= HISTORY_CONVERSATIONS
            || self.history.iter().map(|h| h.messages.len()).sum::<usize>() > HISTORY_MESSAGES
        {
            if self.history.pop_front().is_none() {
                break;
            }
            log::debug!("history eviction (selection)");
        }
    }
    fn trim_history(&mut self) {
        while self.history.len() + usize::from(self.view.selected.is_some()) > HISTORY_CONVERSATIONS
            || self.history.iter().map(|h| h.messages.len()).sum::<usize>()
                + self.view.messages.len()
                > HISTORY_MESSAGES
        {
            if self.history.pop_front().is_none() {
                break;
            }
            log::debug!("history eviction (budget)");
        }
    }
    fn select(&mut self, thread: String) -> Result<()> {
        self.prefetch.invalidate(&thread);
        if self.view.selected.as_ref() == Some(&thread) {
            return Ok(());
        }
        let cached = self
            .history
            .iter()
            .position(|h| h.thread == thread)
            .and_then(|index| self.history.remove(index));
        log::debug!("Selecting conversation (cache_hit={})", cached.is_some());
        self.cancel_reads();
        self.cache_current();
        self.view.selected = Some(thread.clone());
        self.view.incoming_arrivals = 0;
        if self.view.local.selected.as_ref() != Some(&thread) {
            self.view.local.selected = Some(thread.clone());
            self.journal_due = Some(Instant::now() + Duration::from_millis(300));
        }
        if let Some(cached) = cached {
            self.view.messages = cached.messages;
            self.cursor = cached.cursor;
            self.view.older = self.cursor.is_some();
            if self.history_current(&thread) {
                log::debug!("Cached conversation current, skipping history read");
            } else {
                self.latest(false)?;
            }
        } else {
            self.view.messages = Arc::new(Vec::new());
            self.cursor = None;
            self.view.older = false;
            self.latest(true)?;
        }
        self.trim_history();
        Ok(())
    }
    fn latest(&mut self, reset: bool) -> Result<()> {
        let thread = self.view.selected.as_deref().ok_or(Error::NoChat)?;
        self.dirty.insert(thread.to_owned());
        if let Some(reader) = &mut self.reader {
            reader.latest(reset);
            return Ok(());
        }
        let reset = reset || self.view.messages.is_empty();
        let current = if reset {
            &[][..]
        } else {
            self.view.messages.as_slice()
        };
        let account = &self.view.account.as_ref().ok_or(Error::NoAccount)?.id;
        let required = self.unconfirmed.get(thread).cloned().unwrap_or_default();
        let Some(history) = history::read(
            self.backend()?,
            account,
            thread,
            current,
            self.cursor.as_deref(),
            history::Read::Latest,
            &required,
            || false,
        )?
        else {
            return Ok(());
        };
        let thread = history.thread.clone();
        self.commit_latest(history, reset)?;
        self.confirm(&thread, &required);
        Ok(())
    }

    fn commit_latest(&mut self, history: CachedHistory, reset: bool) -> Result<()> {
        let current = if reset {
            &[][..]
        } else {
            self.view.messages.as_slice()
        };
        self.cursor = history.cursor;
        let next = history.messages;
        let known: std::collections::HashSet<_> =
            current.iter().map(|message| &message.id).collect();
        if !reset {
            self.view.incoming_arrivals = self.view.incoming_arrivals.saturating_add(
                next.iter()
                    .filter(|message| {
                        message.direction == "incoming" && !known.contains(&message.id)
                    })
                    .count() as u64,
            );
        }
        let new_outgoing = next
            .iter()
            .any(|message| message.direction == "outgoing" && !known.contains(&message.id));
        if next != self.view.messages {
            self.view.messages = next;
        }
        self.view.older = self.cursor.is_some();
        // History can advance after the pre-refresh receipt read. Reconcile
        // that race before publishing a snapshot containing both representations.
        if new_outgoing {
            let keys: Vec<_> = self
                .view
                .local
                .outbox
                .iter()
                .filter(|send| {
                    self.view
                        .account
                        .as_ref()
                        .is_some_and(|account| account.id == send.account)
                        && self.view.selected.as_ref() == Some(&send.thread)
                        && (send.stage.in_progress()
                            || (send.stage == SendStage::Accepted && send.awaiting_history))
                        && !self
                            .view
                            .messages
                            .iter()
                            .any(|message| send.matches_message(message))
                })
                .map(|send| send.key.clone())
                .collect();
            for key in keys {
                let _ = self.lookup(&key);
            }
        }
        let mut observed = false;
        for send in &mut self.view.local.outbox {
            if send.awaiting_history
                && self
                    .view
                    .account
                    .as_ref()
                    .is_some_and(|a| a.id == send.account)
                && self.view.selected.as_ref() == Some(&send.thread)
                && let Some(message) = self
                    .view
                    .messages
                    .iter()
                    .find(|message| send.matches_message(message))
            {
                send.message_id = Some(message.id.clone());
                send.awaiting_history = false;
                observed = true;
            }
        }
        self.dirty.remove(&history.thread);
        if observed {
            self.save()?;
        }
        Ok(())
    }
    fn command(&mut self, command: Command) -> Result<()> {
        let name = command.name();
        let started = Instant::now();
        log::debug!("Handling command {name}");
        let result = self.handle_command(command);
        match &result {
            Ok(()) => log::debug!(
                "Command {name} completed in {} ms",
                started.elapsed().as_millis()
            ),
            Err(Error::OpenVideo(reason)) => log::warn!(
                "Command {name} failed after {} ms (OpenVideo) reason={reason:?}",
                started.elapsed().as_millis()
            ),
            Err(error) => log::warn!(
                "Command {name} failed after {} ms ({})",
                started.elapsed().as_millis(),
                error.kind()
            ),
        }
        result
    }
    fn handle_command(&mut self, command: Command) -> Result<()> {
        self.view.error = None;
        match command {
            Command::RetrySend {
                key,
                new_key,
                created_at,
            } => self.retry_send(&key, new_key, created_at),
            Command::DismissSend(key) => {
                self.view.local.dismiss_unsent(&key)?;
                self.save()
            }
            Command::StageReply { thread, draft } => {
                if let Some(draft) = draft {
                    self.view.local.replies.insert(thread, draft);
                } else {
                    self.view.local.replies.remove(&thread);
                }
                Ok(())
            }
            Command::SendVideo {
                reply,
                thread,
                path,
                quality,
                key,
                created_at,
            } => self.send_video(thread, path, quality, reply, key, created_at),
            Command::SendClipboardImage {
                reply,
                thread,
                image,
                key,
                created_at,
            } => {
                let path = image.path().to_owned();
                self.send_image_owned(thread, path, reply, key, created_at, Some(image))
            }
            Command::SendImage {
                reply,
                thread,
                path,
                key,
                created_at,
            } => self.send_image(thread, path, reply, key, created_at),
            Command::SendReply {
                thread,
                text,
                draft,
                key,
                created_at,
            } => self.send_content(thread, SendContent::Reply { text, draft }, key, created_at),
            Command::CancelLogin => self.cancel_login(),
            Command::Logout { account, .. } => self.logout(&account),
            Command::FlushDrafts => Ok(()),
            Command::MarkRead {
                account: target_account,
                thread,
                version,
            } => {
                let account = self.view.account.as_ref().ok_or(Error::NoAccount)?;
                if account.id != target_account {
                    return Ok(());
                }
                self.acks.enqueue(target_account, thread, version);
                Ok(())
            }
            Command::CreateProfile => self.create_profile(),
            Command::Login { qr } => self.begin_login(qr),
            Command::StickerCollection(collection) => self.sticker_collection(collection),
            Command::StageSticker { thread, draft } => {
                if let Some(draft) = draft {
                    self.view.local.sticker_drafts.insert(thread, draft);
                } else {
                    self.view.local.sticker_drafts.remove(&thread);
                }
                Ok(())
            }
            Command::SendSticker {
                reply,
                thread,
                draft,
                key,
                created_at,
            } => self.send_content(
                thread,
                SendContent::Sticker { draft, reply },
                key,
                created_at,
            ),
            Command::PrepareSave(save) => self.prepare_save(save),
            Command::SavePrepared { id, result } => {
                if let Some(save) = &mut self.view.media_save
                    && save.id == id
                {
                    save.phase = match result {
                        Ok(original) => stickers::save::Phase::Ready(original),
                        Err(error) => stickers::save::Phase::Failed(error),
                    };
                }
                Ok(())
            }
            Command::ChoosingSave(id) => {
                if let Some(save) = &mut self.view.media_save
                    && save.id == id
                    && let stickers::save::Phase::Ready(original) = &save.phase
                {
                    save.phase = stickers::save::Phase::Choosing(original.clone());
                }
                Ok(())
            }
            Command::SaveTo { id, path } => self.save_to(id, path),
            Command::SaveFinished { id, result } => {
                if let Some(save) = &mut self.view.media_save
                    && save.id == id
                {
                    save.phase = match result {
                        Ok(path) => stickers::save::Phase::Saved(path),
                        Err(error) => stickers::save::Phase::Failed(error),
                    };
                }
                Ok(())
            }
            Command::DismissSave(id) => {
                if self.view.media_save.as_ref().is_some_and(|s| {
                    s.id == id && !matches!(s.phase, stickers::save::Phase::Saving)
                }) {
                    self.view.media_save = None;
                }
                Ok(())
            }
            Command::OpenVideo(key) => self.open_video(key),
            Command::VideoOpened { key, result } => {
                Arc::make_mut(&mut self.view.opening_videos).remove(&key);
                if self
                    .view
                    .account
                    .as_ref()
                    .is_some_and(|a| a.id == key.account)
                {
                    result.map_err(Error::OpenVideo)?;
                }
                Ok(())
            }
            Command::ProfileName {
                account,
                username,
                name,
            } => {
                if self
                    .view
                    .account
                    .as_ref()
                    .is_some_and(|a| a.id == account && a.own_username.as_ref() == Some(&username))
                {
                    self.view.profile_name = Some(name);
                }
                Ok(())
            }
            Command::StickerImage(key) => self.sticker_image(key),
            Command::StickerImageFinished { key, result } => {
                self.sticker_image_finished(key, result);
                Ok(())
            }
            Command::Draft { thread, text } => {
                if text.is_empty() {
                    self.view.local.drafts.remove(&thread);
                } else {
                    self.view.local.drafts.insert(thread, text);
                }
                Ok(())
            }
            Command::Select(thread) if self.startup.is_some() => {
                self.view.local.selected = Some(thread);
                self.journal_due = Some(Instant::now() + Duration::from_millis(300));
                Ok(())
            }
            Command::Select(thread) => self.select(thread),
            Command::ReadAckReady
            | Command::HistoryReady
            | Command::CollectionReady
            | Command::BackendStream { .. }
            | Command::BackendEvents { .. } => Ok(()),
            Command::Refresh => {
                self.prefetch.reset();
                self.history.clear();
                self.cancel_reads();
                self.poll()?;
                self.save()
            }
            Command::Older {
                account,
                thread,
                before,
            } => self.older(account, thread, before, None),
            Command::QuotePage {
                account,
                thread,
                before,
                request,
                active,
            } => self.older(account, thread, before, Some((request, active))),
            Command::Send {
                thread,
                text,
                key,
                created_at,
            } => self.send(thread, text, key, created_at),
            Command::Lookup(key) => self.lookup(&key),
        }
    }
    fn older(
        &mut self,
        account: String,
        thread: String,
        before: String,
        quote: Option<(String, Arc<std::sync::atomic::AtomicBool>)>,
    ) -> Result<()> {
        let cancelled = || {
            quote
                .as_ref()
                .is_some_and(|(_, active)| !active.load(std::sync::atomic::Ordering::Acquire))
        };
        let valid = self.view.account.as_ref().is_some_and(|a| a.id == account)
            && self.view.selected.as_ref() == Some(&thread)
            && self.view.messages.first().is_some_and(|m| m.id == before)
            && self.cursor.is_some()
            && !cancelled();
        if valid && let Some(reader) = &mut self.reader {
            reader.older(before, quote);
            return Ok(());
        }
        let result = if valid {
            history::read(
                self.backend()?,
                &account,
                &thread,
                &self.view.messages,
                self.cursor.as_deref(),
                history::Read::Older,
                &Default::default(),
                cancelled,
            )
        } else {
            Ok(None)
        };
        if let Some((request, _)) = quote {
            self.view.quote_page = Some((request, result.as_ref().err().map(ToString::to_string)));
            if result.is_err() {
                return Ok(());
            }
        }
        if let Some(history) = result? {
            self.commit_older(history);
        }
        Ok(())
    }

    fn commit_older(&mut self, history: CachedHistory) {
        self.view.messages = history.messages;
        self.cursor = history.cursor;
        self.view.older = self.cursor.is_some();
    }
    fn send(
        &mut self,
        thread: String,
        text: String,
        key: String,
        created_at: Option<String>,
    ) -> Result<()> {
        self.send_content(thread, SendContent::Text { text }, key, created_at)
    }
    fn retry_send(&mut self, key: &str, new_key: String, created_at: Option<String>) -> Result<()> {
        let send = self
            .view
            .local
            .outbox
            .iter()
            .find(|s| s.key == key)
            .ok_or(Error::UnknownSendKey)?
            .clone();
        if !matches!(send.stage, SendStage::Failed(_)) || send.dismissed {
            return Err(Error::SendNotRetryable);
        }
        if self
            .view
            .account
            .as_ref()
            .is_none_or(|a| a.id != send.account || !a.authenticated || a.connection != "online")
        {
            return Err(Error::RetryDisconnected);
        }
        if new_key == key || self.view.local.outbox.iter().any(|s| s.key == new_key) {
            return Err(Error::RetryKeyReused);
        }
        if let SendContent::Image {
            source_id,
            local_path,
            ..
        }
        | SendContent::Video {
            source_id,
            local_path,
            ..
        } = &send.content
            && source_id.is_empty()
            && local_path.is_none()
        {
            return Err(Error::AttachmentUnavailable);
        }
        self.view.local.dismiss_unsent(key)?;
        match send.content {
            SendContent::Video {
                source_id,
                reply,
                local_path: Some(path),
                quality,
                ..
            } if source_id.is_empty() => {
                self.send_video(send.thread, path, quality, reply, new_key, created_at)
            }
            SendContent::Image {
                source_id,
                reply,
                local_path: Some(path),
                ..
            } if source_id.is_empty() => {
                self.send_image(send.thread, path, reply, new_key, created_at)
            }
            content => self.send_content(send.thread, content, new_key, created_at),
        }
    }
    fn send_content(
        &mut self,
        thread: String,
        content: SendContent,
        key: String,
        created_at: Option<String>,
    ) -> Result<()> {
        let account = self.view.account.clone().ok_or(Error::NoAccount)?;
        self.view.local.begin_content_at(
            &account.id,
            &thread,
            content.clone(),
            key.clone(),
            created_at,
        )?;
        self.submit_content(thread, content, key)
    }
    fn submit_content(&mut self, thread: String, content: SendContent, key: String) -> Result<()> {
        let account = self.view.account.clone().ok_or(Error::NoAccount)?;
        if !account.authenticated || account.connection != "online" {
            self.view.local.resolve(
                &key,
                SendStage::Failed("WeChat is disconnected; your draft is kept".into()),
            );
            self.save()?;
            return Ok(());
        }
        // Failure here must prevent network submission.
        if let Err(error) = self.save() {
            self.view
                .local
                .resolve(&key, SendStage::Failed("Could not save send key".into()));
            return Err(error);
        }
        let result = self.backend()?.send(&account.id, &thread, &content, &key);
        let stage = match result {
            Ok(value) => {
                self.record_receipt_identity(&key, &value);
                stage(&value)
            }
            Err(error) => SendStage::Uncertain(error.to_string()),
        };
        self.view.local.resolve(&key, stage);
        self.save()?;
        // Like the upstream desktop client, re-read after admission: completion
        // can race the POST response. Later polls follow the same receipt.
        if self
            .view
            .local
            .outbox
            .iter()
            .any(|send| send.key == key && matches!(send.stage, SendStage::Pending(_)))
        {
            let _ = self.lookup(&key);
        }
        // A refresh failure cannot change the confirmed send outcome.
        if self.view.selected.as_ref() == Some(&thread) {
            if let Err(error) = self.latest(false) {
                self.view.error = Some(error.to_string());
            }
        } else {
            self.prefetch.invalidate(&thread);
            self.dirty.insert(thread);
        }
        Ok(())
    }
    fn record_receipt_identity(&mut self, key: &str, value: &Value) -> bool {
        let message_id = value["localMessageId"]
            .as_str()
            .or_else(|| value.pointer("/result/messageId").and_then(Value::as_str))
            .or_else(|| {
                let ids = value.pointer("/result/messageIds")?.as_array()?;
                (ids.len() == 1).then(|| ids[0].as_str()).flatten()
            })
            .filter(|id| !id.is_empty());
        let server_id = value["serverId"]
            .as_str()
            .or_else(|| value["serverMessageId"].as_str())
            .or_else(|| {
                value
                    .pointer("/result/serverMessageId")
                    .and_then(Value::as_str)
            })
            .filter(|id| !id.is_empty() && *id != "0");
        let Some(send) = self
            .view
            .local
            .outbox
            .iter_mut()
            .find(|send| send.key == key)
        else {
            return false;
        };
        let mut changed = false;
        if let Some(id) = message_id
            && send.message_id.as_deref() != Some(id)
        {
            send.message_id = Some(id.into());
            changed = true;
        }
        if let Some(id) = server_id
            && send.server_id.as_deref() != Some(id)
        {
            send.server_id = Some(id.into());
            changed = true;
        }
        changed
    }
    fn lookup(&mut self, key: &str) -> Result<()> {
        let send = self
            .view
            .local
            .outbox
            .iter()
            .find(|send| send.key == key)
            .ok_or(Error::UnknownSendKey)?;
        let value: Value = if let (
            SendContent::Sticker { .. } | SendContent::Image { .. } | SendContent::Video { .. },
            SendStage::Pending(id),
        ) = (&send.content, &send.stage)
        {
            self.backend()?.job(&send.account, id)?
        } else {
            self.backend()?.send_by_key(&send.account, key)?
        };
        let thread = send.thread.clone();
        let identity_changed = self.record_receipt_identity(key, &value);
        let next = stage(&value);
        if identity_changed
            || self
                .view
                .local
                .outbox
                .iter()
                .any(|send| send.key == key && send.stage != next)
        {
            if next == SendStage::Accepted {
                // Invalidate once on new acceptance or identity, including
                // receipts that complete while another chat is selected.
                self.prefetch.invalidate(&thread);
                self.dirty.insert(thread);
            }
            self.view.local.resolve(key, next);
            self.save()?;
        }
        Ok(())
    }
    fn follow_pending(&mut self) {
        self.follow_receipts(None);
    }

    fn follow_receipts(&mut self, events: Option<&[Value]>) {
        let Some(account) = &self.view.account else {
            return;
        };
        let keys: Vec<_> = self
            .view
            .local
            .outbox
            .iter()
            .filter(|send| {
                send.account == account.id
                    && (matches!(send.stage, SendStage::Pending(_))
                        || (send.stage == SendStage::Accepted
                            && send.awaiting_history
                            && send.message_id.is_none()))
                    && events.is_none_or(|batch| {
                        batch.iter().any(|event| receipt_event_matches(send, event))
                    })
            })
            .map(|send| send.key.clone())
            .collect();
        for key in keys {
            // An unavailable status read does not invalidate a known
            // queued send. Preserve its receipt and check again after reconnect.
            let _ = self.lookup(&key);
        }
    }
    fn recover(&mut self) -> Result<()> {
        let account = self
            .view
            .account
            .as_ref()
            .ok_or(Error::BackendUnavailable)?
            .id
            .clone();
        let keys: Vec<_> = self
            .view
            .local
            .outbox
            .iter()
            .filter(|s| {
                s.account == account
                    && matches!(s.stage, SendStage::Uncertain(_) | SendStage::Pending(_))
            })
            .map(|s| s.key.clone())
            .collect();
        for key in keys {
            let _ = self.lookup(&key);
        }
        Ok(())
    }
}
fn receipt_event_matches(send: &crate::state::PendingSend, event: &Value) -> bool {
    if !matches!(event["kind"].as_str(), Some("send.updated" | "job.updated")) {
        return false;
    }
    let data = &event["data"];
    if let SendStage::Pending(id) = &send.stage
        && let Some(changed) = data["id"].as_str()
    {
        return changed == id;
    }
    if let Some(thread) = data["threadId"]
        .as_str()
        .or_else(|| data["destination"].as_str())
    {
        return thread == send.thread;
    }
    // Download jobs have no destination. Unrecognised
    // payloads still fall back to a receipt check.
    !data["assetId"].is_string()
}

fn stage(value: &Value) -> SendStage {
    match send_outcome(value) {
        Some("queued" | "submitting" | "running") => value
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(|id| SendStage::Pending(id.into()))
            .unwrap_or_else(|| SendStage::Uncertain("Backend omitted the send receipt ID".into())),
        Some("accepted") => SendStage::Accepted,
        Some("failed" | "cancelled" | "unsupported" | "expired") => {
            SendStage::Failed("Backend did not accept the message".into())
        }
        _ => SendStage::Uncertain("Check the conversation; do not resend automatically".into()),
    }
}

#[cfg(test)]
mod tests;
