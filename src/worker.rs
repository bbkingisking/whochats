//! The UI never performs blocking I/O. One worker owns requests and local state;
//! reads may reconnect, but sends are submitted once and recovered by key.
use crate::stickers::{self, ImageKey, ImageLoad, Library, Pixels, StickerDraft};
use crate::{
    backend::{Backend, CatalogQuery},
    model::{Account, Chat, Message, Page, merge_messages, send_outcome},
    state::{ClientState, SendContent, SendStage},
};
mod error;
pub use error::{Error, Result};
use std::collections::{HashMap, VecDeque};

mod login;
mod media;
mod notifications;
mod prefetch;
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
        thread: String,
        path: PathBuf,
        quality: crate::model::VideoSendQuality,
        key: String,
        created_at: Option<String>,
    },
    SendImage {
        thread: String,
        path: PathBuf,
        key: String,
        created_at: Option<String>,
    },
    SendClipboardImage {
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
    pub notices: Arc<Vec<Notice>>,
    pub needs_profile: bool,
    pub login: crate::login::Login,
    pub account: Option<Account>,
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
    let (commands, rx) = mpsc::sync_channel(128);
    let (tx, updates) = updates::channel(8);
    let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop = stopped.clone();
    let event_commands = commands.clone();
    let media_commands = commands.clone();
    let media_stop = stopped.clone();
    let drafts = crate::drafts::Mailbox::default();
    let inbox = drafts.clone();
    let worker_thread = thread::Builder::new()
        .name("whochats-backend".into())
        .spawn(move || {
            log::debug!("Backend worker starting");
            let initialized = (|| {
                let (settings, owner) = initialize()?;
                let lease = crate::state::lease(&settings.state_file)?;
                let media = stickers::Pool::new(media_commands, media_stop)?;
                Ok::<_, anyhow::Error>((settings, owner, lease, media))
            })();
            let (settings, _owner, _lease, media) = match initialized {
                Ok(initialized) => initialized,
                Err(error) => {
                    log::error!("Backend initialization failed; publishing startup error to UI");
                    let _ = tx.send(Snapshot {
                        error: Some(format!("Could not start Whochats: {error:#}")),
                        ..Snapshot::default()
                    });
                    return;
                }
            };
            if stop.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            let local = match ClientState::load(&settings.state_file) {
                Ok(local) => local,
                Err(error) => {
                    log::error!("Client state could not be loaded; preserving journal and publishing error to UI");
                    let _ = tx.send(Snapshot {
                        error: Some(error.to_string()),
                        ..Snapshot::default()
                    });
                    return;
                }
            };
            let mut worker = Worker {
                backend: Some(settings.backend.clone()),
                settings,
                view: Snapshot {
                    local,
                    ..Snapshot::default()
                },
                cursor: None,
                events: None,
                media: Some(media),
                image_order: VecDeque::new(),
                initialized: false,
                automatic_login_started: false,
                history: VecDeque::new(),
                refresh_selected: false,
                notification_events: notifications::Events::default(),
                prefetch: prefetch::Prefetch::default(),
                collection_loader: media::CollectionLoader::default(),
            };
            log::debug!(
                "Backend worker ready (outbox={})",
                worker.view.local.outbox.len()
            );
            let mut next_poll = Some(Instant::now());
            let mut next_operation = None;
            let mut full_refresh = true;
            let mut stream: Option<crate::backend::EventStream> = None;
            let mut save_due: Option<Instant> = None;
            while !stop.load(std::sync::atomic::Ordering::Acquire) {
                match inbox.drain_into(&mut worker.view.local) {
                    Ok(true) => save_due = Some(Instant::now() + Duration::from_millis(300)),
                    Ok(false) => {}
                    Err(error) => worker.view.persistence_error = Some(error.to_string()),
                }
                let deadline = [save_due, next_poll, next_operation].into_iter().flatten().min()
                    .unwrap_or_else(|| Instant::now() + Duration::from_secs(86400));
                let wait = deadline.saturating_duration_since(Instant::now());
                let wait = if worker.prefetch.busy() || worker.collection_loader.busy() {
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
                            Command::BackendEvents { account, events, applied } => {
                                let result = if worker.view.account.as_ref().is_some_and(|a| a.id == account) {
                                    worker.consume_stream(events)
                                } else { Ok(()) };
                                let _ = applied.send(result.is_ok());
                                result
                            }
                            Command::BackendStream { account, error, reconcile }
                                if worker.view.account.as_ref().is_some_and(|a| a.id == account) => {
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
                        if worker.refresh_selected {
                            next_poll = Some(Instant::now());
                            full_refresh = true;
                            worker.refresh_selected = false;
                        }
                        if let Err(error) = result {
                            worker.view.error = Some(error.to_string());
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {
                        if save_due.is_some_and(|due| due <= Instant::now()) {
                            if let Err(error) = worker.save() {
                                worker.view.error = Some(error.to_string());
                            }
                            save_due = None;
                        }
                        worker.prefetch_idle();
                    }
                }
                if next_poll.is_some_and(|due| Instant::now() >= due) {
                    let result = worker.poll_mode(full_refresh);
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
                worker.finish_collection();
                worker.snapshot_history();
                worker.view.revision = worker.view.revision.saturating_add(1);
                if tx.send(worker.view.clone()).is_err() {
                    break;
                }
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
    image_order: VecDeque<ImageKey>,
    initialized: bool,
    automatic_login_started: bool,
    // Oldest visited first. The active conversation lives only in `view`.
    history: VecDeque<CachedHistory>,
    refresh_selected: bool,
    notification_events: notifications::Events,
    prefetch: prefetch::Prefetch,
    collection_loader: media::CollectionLoader,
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
        let result = self.view.local.save(&self.settings.state_file);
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
        (admitted_login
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
            self.view.account = None;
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
        }
        self.view.local.account = Some(account.id.clone());
        self.view.account = Some(account);
        self.poll_login()?;
        if self.view.account.as_ref().is_some_and(|a| !a.authenticated) {
            self.prefetch.reset();
            self.sign_in_automatically()?;
            return Ok(());
        }
        // Full reconciliation is needed at startup and after an explicit refresh.
        if full || initial {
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
            return Ok(());
        }
        let mut events: Page<Value> =
            match self
                .backend()?
                .events(&account_id, self.events.as_deref(), 100)
            {
                Ok(events) => events,
                Err(error) if crate::backend::has_code(&error, "event_cursor_expired") => {
                    self.prefetch.reset();
                    self.events = None;
                    self.history.clear();
                    if !full && !initial {
                        self.chats()?;
                    }
                    if self.view.selected.is_some() {
                        self.latest(true)?;
                    }
                    return Ok(());
                }
                Err(error) => return Err(error.into()),
            };
        // Drain all available pages. A stream hint can cover a burst larger than
        // one page, and there may be no subsequent event to wake us again.
        if self.events.is_some() {
            let mut count = events.items.len();
            while count == 100 {
                let page: Page<Value> =
                    self.backend()?
                        .events(&account_id, events.next_cursor.as_deref(), 100)?;
                count = page.items.len();
                events.items.extend(page.items);
                events.next_cursor = page.next_cursor;
            }
        }
        self.apply_events(
            &account_id,
            &events.items,
            events.next_cursor,
            full || initial,
        )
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
            self.follow_pending();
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
        for event in events {
            if event["kind"] == "message.recalled"
                && event["data"]["removed"] == true
                && let Some(id) = event["data"]["messageId"].as_str()
            {
                Arc::make_mut(&mut self.view.messages).retain(|message| message.id != id);
                for history in &mut self.history {
                    Arc::make_mut(&mut history.messages).retain(|message| message.id != id);
                }
                continue;
            }
            // Recalls and edits can affect loaded history in inactive conversations.
            if let Some(id) = event.pointer("/data/messageId").and_then(Value::as_str)
                && (self.view.messages.iter().any(|m| m.id == id)
                    || self
                        .history
                        .iter()
                        .any(|h| h.messages.iter().any(|m| m.id == id)))
            {
                // Keep the cursor behind a failed edit/recall read so recovery
                // retries it even if no further events arrive.
                let message: Message = self.backend()?.message(account_id, id)?;
                if self.view.messages.iter().any(|m| m.id == id) {
                    self.view.messages =
                        Arc::new(merge_messages(&self.view.messages, vec![message.clone()]));
                }
                for history in &mut self.history {
                    if history.messages.iter().any(|m| m.id == id) {
                        history.messages =
                            Arc::new(merge_messages(&history.messages, vec![message.clone()]));
                    }
                }
            }
        }
        let selected_changed = events.iter().any(|event| {
            event["kind"]
                .as_str()
                .is_some_and(|kind| kind.starts_with("message."))
                && event
                    .pointer("/data/threadId")
                    .and_then(Value::as_str)
                    .is_none_or(|thread| self.view.selected.as_deref() == Some(thread))
        });
        let awaiting_selected_send = self.view.local.outbox.iter().any(|send| {
            send.stage == SendStage::Accepted
                && send.awaiting_history
                && self.view.selected.as_deref() == Some(send.thread.as_str())
        });
        let receipt_changed = events
            .iter()
            .any(|event| matches!(event["kind"].as_str(), Some("send.updated" | "job.updated")));
        if self.view.selected.is_some()
            && (full || selected_changed || (receipt_changed && awaiting_selected_send))
        {
            self.latest(false)?;
        }
        self.events = next_cursor;
        Ok(())
    }
    fn chats(&mut self) -> Result<()> {
        let mut items = Vec::new();
        let mut cursor = None;
        loop {
            let page: Page<Chat> = self.catalog(
                "threads",
                None,
                CatalogQuery {
                    limit: Some(200),
                    cursor,
                },
            )?;
            items.extend(page.items);
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
            if items.len() > 10000 {
                return Err(Error::TooManyChats);
            }
        }
        self.view.chats = items;
        Ok(())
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
        self.cache_current();
        self.view.selected = Some(thread.clone());
        self.view.incoming_arrivals = 0;
        self.view.local.selected = Some(thread);
        if let Some(cached) = cached {
            self.view.messages = cached.messages;
            self.cursor = cached.cursor;
            self.view.older = self.cursor.is_some();
            // Publish the restored view before the next worker poll performs I/O.
            self.refresh_selected = true;
        } else {
            self.view.messages = Arc::new(Vec::new());
            self.cursor = None;
            self.view.older = false;
            self.latest(true)?;
        }
        self.trim_history();
        self.save()
    }
    fn latest(&mut self, reset: bool) -> Result<()> {
        let reset = reset || self.view.messages.is_empty();
        let thread = self.view.selected.as_deref().ok_or(Error::NoChat)?;
        let mut page: Page<Message> = self.catalog(
            "messages",
            Some(thread),
            CatalogQuery {
                limit: Some(50),
                ..Default::default()
            },
        )?;
        if reset {
            self.cursor = page.next_cursor.clone();
        } else {
            // A cached conversation may have gained more than one page while away.
            // Bridge to the loaded range before merging, keeping its older cursor.
            let mut cursor = page.next_cursor.clone();
            while !page
                .items
                .iter()
                .any(|m| self.view.messages.iter().any(|old| old.id == m.id))
            {
                let Some(next_cursor) = cursor else { break };
                let older: Page<Message> = self.catalog(
                    "messages",
                    Some(thread),
                    CatalogQuery {
                        limit: Some(50),
                        cursor: Some(next_cursor),
                    },
                )?;
                cursor = older.next_cursor;
                page.items = merge_messages(&older.items, page.items);
            }
        }
        let current = if reset {
            &[][..]
        } else {
            self.view.messages.as_slice()
        };
        let next = merge_messages(current, page.items);
        if !reset {
            let known: std::collections::HashSet<_> =
                current.iter().map(|message| &message.id).collect();
            self.view.incoming_arrivals = self.view.incoming_arrivals.saturating_add(
                next.iter()
                    .filter(|message| {
                        message.direction == "incoming" && !known.contains(&message.id)
                    })
                    .count() as u64,
            );
        }
        let new_outgoing = next.iter().any(|message| {
            message.direction == "outgoing" && !current.iter().any(|old| old.id == message.id)
        });
        if next != *self.view.messages {
            self.view.messages = Arc::new(next);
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
                thread,
                path,
                quality,
                key,
                created_at,
            } => self.send_video(thread, path, quality, key, created_at),
            Command::SendClipboardImage {
                thread,
                image,
                key,
                created_at,
            } => {
                let path = image.path().to_owned();
                self.send_image_owned(thread, path, key, created_at, Some(image))
            }
            Command::SendImage {
                thread,
                path,
                key,
                created_at,
            } => self.send_image(thread, path, key, created_at),
            Command::SendReply {
                thread,
                text,
                draft,
                key,
                created_at,
            } => self.send_content(thread, SendContent::Reply { text, draft }, key, created_at),
            Command::CancelLogin => self.cancel_login(),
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
                let result = self.backend()?.mark_read(&account.id, &thread, &version);
                self.chats()?;
                result.map(|_| ()).map_err(Error::Backend)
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
                thread,
                draft,
                key,
                created_at,
            } => self.send_content(thread, SendContent::Sticker { draft }, key, created_at),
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
            Command::Select(thread) => self.select(thread),
            Command::BackendStream { .. } | Command::BackendEvents { .. } => Ok(()),
            Command::Refresh => {
                self.prefetch.reset();
                self.history.clear();
                self.backend = None;
                self.events = None;
                self.poll()?;
                if self.view.selected.is_some() {
                    self.latest(true)?;
                }
                self.save()
            }
            Command::Older {
                account,
                thread,
                before,
            } => self.older(account, thread, before, true, None),
            Command::QuotePage {
                account,
                thread,
                before,
                request,
                active,
            } => {
                let error = if active.load(std::sync::atomic::Ordering::Acquire) {
                    self.older(account, thread, before, false, Some(&active))
                        .err()
                        .map(|error| error.to_string())
                } else {
                    None
                };
                self.view.quote_page = Some((request, error));
                Ok(())
            }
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
        reset_expired: bool,
        active: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<()> {
        if self.view.account.as_ref().is_none_or(|a| a.id != account)
            || self.view.selected.as_ref() != Some(&thread)
            || self.view.messages.first().is_none_or(|m| m.id != before)
        {
            return Ok(());
        }
        let thread = thread.as_str();
        let Some(cursor) = self.cursor.as_ref() else {
            return Ok(());
        };
        let page: Page<Message> = match self.catalog(
            "messages",
            Some(thread),
            CatalogQuery {
                limit: Some(50),
                cursor: Some(cursor.clone()),
            },
        ) {
            Ok(page) => page,
            Err(error)
                if crate::backend::has_code(&error, "pagination_cursor_expired")
                    || crate::backend::has_code(&error, "cursor_expired") =>
            {
                return if reset_expired {
                    self.latest(true)
                } else {
                    Err(error)
                };
            }
            Err(error) => return Err(error),
        };
        if active.is_some_and(|active| !active.load(std::sync::atomic::Ordering::Acquire)) {
            return Ok(());
        }
        self.view.messages = Arc::new(merge_messages(&self.view.messages, page.items));
        self.cursor = page.next_cursor;
        self.view.older = self.cursor.is_some();
        Ok(())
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
                local_path: Some(path),
                quality,
                ..
            } if source_id.is_empty() => {
                self.send_video(send.thread, path, quality, new_key, created_at)
            }
            SendContent::Image {
                source_id,
                local_path: Some(path),
                ..
            } if source_id.is_empty() => self.send_image(send.thread, path, new_key, created_at),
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
        if let Err(error) = self.latest(false) {
            self.view.error = Some(error.to_string());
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
            self.view.local.resolve(key, next);
            self.save()?;
        }
        Ok(())
    }
    fn follow_pending(&mut self) {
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
