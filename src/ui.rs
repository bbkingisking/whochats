use crate::appearance::{BG, BORDER, MUTED, PANEL, Palette, TEXT};
mod activity;
mod chats;
mod find;
pub(crate) mod lifecycle;
mod login;
mod logo;
mod media_save;
mod messages;
mod navigation;
mod photos;
mod quote_navigation;
mod stickers;
mod window;
use gpui_kit::{
    component::{
        Disableable, ElementExt, Sizable,
        alert::Alert,
        attachment::{
            Attachment, AttachmentContent, AttachmentDescription, AttachmentMedia,
            AttachmentStatus, AttachmentTitle,
        },
        avatar::Avatar,
        bubble::{Bubble, BubbleContent, BubbleVariant},
        button::{Button, ButtonVariants},
        empty::{Empty as EmptyState, EmptyDescription, EmptyHeader, EmptyTitle},
        input::{
            Input, InputEvent, InputGroup, InputGroupAddon, InputGroupAddonAlignment, InputState,
            Textarea, TextareaState,
        },
        menu::{ContextMenuExt, PopupMenuItem},
        message::{Message as MessageView, MessageAlignment, MessageContent, MessageFooter},
        message_scroller::{MessageScroller, MessageScrollerState},
        resizable::{HandleEdge, resize_handle},
        tab::{Tab, TabBar},
        toolbar::Toolbar,
    },
    prelude::FluentBuilder,
    *,
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::mpsc::{Receiver, SyncSender, TryRecvError},
    time::Duration,
};
use uuid::Uuid;
use whochats::{
    model::Message,
    state::{PendingSend, SendContent, SendStage},
    timeline::{self, Row},
    worker::{Command, Connection, Snapshot},
};
pub(crate) use window::{Error, open};

actions!(
    whochats,
    [
        CloseContactSearch,
        CancelQuoteNavigation,
        PasteImage,
        OpenFind,
        CloseFind,
        NextFind,
        PreviousFind,
        OpenSwitcher,
        CloseSwitcher,
        SwitcherNext,
        SwitcherPrevious,
        ConfirmSwitcher,
        NextUnread
    ]
);

const MESSAGE_MAX_WIDTH: f32 = 600.;
const SIDEBAR_FOOTER_HEIGHT: f32 = 79.;
const MESSAGE_LIMIT_NOTICE: &str = "Text wasn’t inserted. Message limit: 65,536 UTF-8 bytes.";
const MESSAGE_TOO_LONG_NOTICE: &str =
    "This draft exceeds 65,536 UTF-8 bytes. Shorten it before sending.";

enum Selection {
    Initial,
    None,
    Chat(String),
}
enum Submission {
    Idle,
    Sending { key: String },
}
#[derive(PartialEq, Eq)]
enum RowIdentity {
    Date(Option<jiff::civil::Date>),
    Message(String),
    Local(String),
}
struct ReadingPosition {
    thread: String,
    row: RowIdentity,
    offset: Pixels,
}
fn row_identity(row: &Row) -> RowIdentity {
    match row {
        Row::Date(date) => RowIdentity::Date(*date),
        Row::Message(message) => RowIdentity::Message(message.id.clone()),
        Row::Local(send) => RowIdentity::Local(send.key.clone()),
    }
}
#[derive(Clone)]
struct SidebarResize;

impl Render for SidebarResize {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

pub struct ChatWindow {
    sidebar_collapsed: bool,
    sidebar_width: Pixels,
    colors: Palette,
    draft_mailbox: whochats::drafts::Mailbox,
    tx: SyncSender<Command>,
    rx: Option<Receiver<Snapshot>>,
    view: Snapshot,
    selection: Selection,
    submission: Submission,
    drafts: HashMap<String, String>,
    replies: HashMap<String, whochats::replies::Draft>,
    selected_messages: HashSet<String>,
    input: Entity<TextareaState>,
    scroller: Entity<MessageScrollerState>,
    new_messages: activity::NewMessages,
    quote_navigation: quote_navigation::Navigation,
    quote_focus: FocusHandle,
    quote_return_focus: Option<FocusHandle>,
    _scroll_events: Subscription,
    reading_positions: VecDeque<ReadingPosition>,
    chat_list: Entity<gpui_kit::component::list::ListState<chats::Chats>>,
    show_contact_search: bool,
    contact_search: Entity<InputState>,
    navigation: navigation::Navigation,
    switcher_input: Entity<InputState>,
    _switcher_events: Subscription,
    find: find::Find,
    find_input: Entity<InputState>,
    _find_events: Subscription,
    _search_events: Subscription,
    _chat_events: Subscription,
    _preferences: Vec<Subscription>,
    activity: activity::Activity,
    rows: std::sync::Arc<Vec<Row>>,
    timezone: jiff::tz::TimeZone,
    today: jiff::civil::Date,
    clock_check: std::time::Instant,
    immediate: Vec<PendingSend>,
    cleared_drafts: HashSet<String>,
    notice: Option<String>,
    stickers: stickers::StickerUi,
    save_dialog: Option<String>,
    confirmed_save: Option<String>,
    pending_save: Option<Command>,
    pending_photo: Option<whochats::stickers::ImageKey>,
    opening_login: Option<Task<()>>,
    reauth_active: std::sync::Arc<std::sync::atomic::AtomicBool>,
    login_window: Option<(
        WindowHandle<gpui_kit::component::Root>,
        Entity<login::LoginWindow>,
    )>,
    _input_limit_events: Subscription,
    _events: Subscription,
    _pump: Option<Task<()>>,
}
impl ChatWindow {
    fn dismiss_notice(&mut self, cx: &mut Context<Self>) -> bool {
        if self.notice.take().is_none() {
            return false;
        }
        log::debug!("Dismissed composer notice");
        cx.notify();
        true
    }

    fn close_contact_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        log::debug!("Closing contact search and clearing sidebar filter");
        self.show_contact_search = false;
        self.contact_search
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.chat_list.update(cx, |list, cx| {
            list.set_query("", window, cx);
            list.focus(window, cx);
        });
        cx.notify();
    }

    pub fn new(
        connection: Connection,
        colors: Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let timezone = jiff::tz::TimeZone::system();
        let today = jiff::Timestamp::now()
            .to_zoned_datetime(timezone.clone())
            .date();
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .with_max_bytes(whochats::state::MAX_MESSAGE_TEXT_BYTES)
                .placeholder("Write a message…")
                .auto_grow(1, 6)
                .submit_on_enter(true)
        });
        let input_limit_events = cx.subscribe_in(
            &input,
            window,
            |this, _, _: &gpui_kit::base::input::InputLimitReached, _, cx| {
                log::debug!("Composer edit rejected: message byte limit reached");
                this.notice = Some(MESSAGE_LIMIT_NOTICE.into());
                cx.notify();
            },
        );
        let scroller = cx.new(|cx| MessageScrollerState::new(0, cx));
        let mut font_size = crate::settings::Settings::get(cx).font_size;
        let preferences = vec![
            cx.observe_global::<crate::settings::Preferences>(move |this, cx| {
                let updated = crate::settings::Settings::get(cx).font_size;
                if updated != font_size {
                    font_size = updated;
                    this.scroller
                        .update(cx, |scroller, cx| scroller.remeasure(cx));
                }
                cx.notify();
            }),
            cx.observe_window_activation(window, |_, window, cx| {
                if window.is_window_active() {
                    crate::settings::reload(cx);
                }
            }),
        ];
        let scroll_events = cx.observe(&scroller, |this, scroller, cx| {
            if !scroller.read(cx).is_scrolled_up() && this.new_messages.clear() {
                cx.notify();
            }
        });
        let owner = cx.entity().downgrade();
        let chat_list = cx.new(|cx| {
            gpui_kit::component::list::ListState::new(chats::Chats::new(owner), window, cx)
        });
        let contact_search =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search contacts…"));
        let switcher_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Switch conversation…"));
        let switcher_events = cx.subscribe_in(
            &switcher_input,
            window,
            |this, _, event: &InputEvent, _, cx| {
                if let InputEvent::Change = event {
                    this.refresh_switcher(cx);
                    cx.notify();
                }
            },
        );
        let root_focus = cx.focus_handle();
        root_focus.focus(window, cx);
        let find_input = cx.new(|cx| InputState::new(window, cx).placeholder("Find text…"));
        let find_events =
            cx.subscribe_in(&find_input, window, |this, _, event: &InputEvent, _, cx| {
                if let InputEvent::Change = event {
                    this.refresh_find(cx);
                    this.reveal_find(cx);
                }
            });
        let search_events = cx.subscribe_in(
            &contact_search,
            window,
            |this, input, event: &InputEvent, window, cx| {
                if let InputEvent::Change = event {
                    let query = input.read(cx).value();
                    this.chat_list.update(cx, |list, cx| {
                        list.set_query(&query, window, cx);
                    });
                }
            },
        );
        let chat_events = cx.subscribe_in(&chat_list, window, |this, list, event, window, cx| {
            use gpui_kit::component::list::ListEvent;
            if let ListEvent::Select(index) | ListEvent::Confirm(index) = event {
                let delegate = list.read(cx).delegate();
                if this.view.account.as_ref().map(|account| &account.id)
                    == delegate.account.as_ref()
                {
                    if let Some(chat) = delegate.items.get(index.row) {
                        this.select(chat.id.clone(), window, cx);
                    }
                }
            }
            this.sync_chat_list(window, cx);
        });
        let events = cx.subscribe_in(
            &input,
            window,
            |this, state, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    if matches!(
                        this.notice.as_deref(),
                        Some(MESSAGE_LIMIT_NOTICE | MESSAGE_TOO_LONG_NOTICE)
                    ) {
                        this.notice = None;
                    }
                    if let Selection::Chat(thread) = &this.selection {
                        let text = state.read(cx).value().to_string();
                        if text.len() > whochats::state::MAX_MESSAGE_TEXT_BYTES {
                            this.notice = Some(MESSAGE_TOO_LONG_NOTICE.into());
                        }
                        this.drafts.insert(thread.clone(), text.clone());
                        this.command(Command::Draft {
                            thread: thread.clone(),
                            text,
                        });
                        cx.notify();
                    }
                }
                InputEvent::PressEnter { shift: false, .. } => this.send(window, cx),
                _ => {}
            },
        );
        let pump = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
                if this
                    .update_in(cx, |this, window, cx| this.drain(window, cx))
                    .is_err()
                {
                    break;
                }
            }
        });
        Self {
            sidebar_collapsed: false,
            sidebar_width: px(288.),
            colors,
            draft_mailbox: connection.drafts,
            tx: connection.commands,
            rx: Some(connection.updates),
            view: Snapshot::default(),
            selection: Selection::Initial,
            submission: Submission::Idle,
            drafts: HashMap::new(),
            replies: HashMap::new(),
            selected_messages: HashSet::new(),
            input,
            scroller,
            new_messages: activity::NewMessages::default(),
            quote_navigation: quote_navigation::Navigation::default(),
            quote_focus: root_focus,
            quote_return_focus: None,
            _scroll_events: scroll_events,
            reading_positions: VecDeque::new(),
            chat_list,
            show_contact_search: false,
            contact_search,
            navigation: navigation::Navigation::default(),
            switcher_input,
            _switcher_events: switcher_events,
            find: find::Find::default(),
            find_input,
            _find_events: find_events,
            _search_events: search_events,
            _chat_events: chat_events,
            _preferences: preferences,
            activity: activity::Activity::default(),
            rows: Default::default(),
            timezone,
            today,
            clock_check: std::time::Instant::now(),
            immediate: Vec::new(),
            cleared_drafts: HashSet::new(),
            notice: None,
            stickers: stickers::StickerUi::default(),
            pending_photo: None,
            save_dialog: None,
            confirmed_save: None,
            pending_save: None,
            opening_login: None,
            reauth_active: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            login_window: None,
            _input_limit_events: input_limit_events,
            _events: events,
            _pump: Some(pump),
        }
    }
    fn command(&mut self, command: Command) -> bool {
        let update = match command {
            Command::StageReply { thread, draft } => {
                whochats::drafts::Update::Reply { thread, draft }
            }
            Command::Draft { thread, text } => whochats::drafts::Update::Text { thread, text },
            Command::StageSticker { thread, draft } => {
                whochats::drafts::Update::Sticker { thread, draft }
            }
            other => return self.send_command(other),
        };
        match self.draft_mailbox.push(update) {
            Ok(true) => match self.tx.try_send(Command::FlushDrafts) {
                Ok(()) | Err(std::sync::mpsc::TrySendError::Full(_)) => true,
                Err(_) => {
                    self.notice = Some(
                        "Draft worker stopped; keep this window open to retain your edits.".into(),
                    );
                    false
                }
            },
            Ok(false) => true,
            Err(error) => {
                self.notice = Some(error.to_string());
                false
            }
        }
    }
    fn send_command(&mut self, command: Command) -> bool {
        let name = command.name();
        log::debug!("Queueing command {name}");
        match self.tx.try_send(command) {
            Ok(()) => true,
            Err(error) => {
                log::warn!(
                    "Could not queue command {name}: {}",
                    match error {
                        std::sync::mpsc::TrySendError::Full(_) => "queue full",
                        std::sync::mpsc::TrySendError::Disconnected(_) => "worker disconnected",
                    }
                );
                self.notice = Some(
                    "Backend worker is busy or stopped. Your text remains in the composer.".into(),
                );
                false
            }
        }
    }
    fn drain(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        media_save::flush(&self.tx, &mut self.pending_save);
        self.finish_save(window, cx);
        let mut changed = false;
        loop {
            match self
                .rx
                .as_ref()
                .expect("attached view owns receiver")
                .try_recv()
            {
                Ok(snapshot) => {
                    self.apply(snapshot, window, cx);
                    changed = true;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if self.notice.is_none() {
                        self.notice = Some(
                            "Backend worker stopped. Close and reopen Whochats to reconnect."
                                .into(),
                        );
                        changed = true;
                    }
                    break;
                }
            }
        }
        self.refresh_calendar(cx);
        self.poll_view_requests(window, cx);
        self.advance_quote_navigation(window, cx);
        let active = match &self.selection {
            Selection::Chat(thread)
                if window.is_window_active() && self.view.selected.as_ref() == Some(thread) =>
            {
                Some(thread.as_str())
            }
            _ => None,
        };
        crate::notifications::update(&self.view, active, cx);
        if changed {
            cx.notify();
        }
    }
    fn apply(&mut self, mut snapshot: Snapshot, window: &mut Window, cx: &mut Context<Self>) {
        log::trace!(
            "Applying snapshot revision={} chats={} messages={} authenticated={} error={}",
            snapshot.revision,
            snapshot.chats.len(),
            snapshot.messages.len(),
            snapshot
                .account
                .as_ref()
                .is_some_and(|account| account.authenticated),
            snapshot.error.is_some()
        );
        if snapshot.chats.len() != self.view.chats.len()
            || snapshot.messages.len() != self.view.messages.len()
            || snapshot
                .account
                .as_ref()
                .map(|account| (account.authenticated, account.connection.as_str()))
                != self
                    .view
                    .account
                    .as_ref()
                    .map(|account| (account.authenticated, account.connection.as_str()))
            || snapshot.error != self.view.error
        {
            log::debug!(
                "View changed: chats={} messages={} authenticated={} online={} error={}",
                snapshot.chats.len(),
                snapshot.messages.len(),
                snapshot
                    .account
                    .as_ref()
                    .is_some_and(|account| account.authenticated),
                snapshot
                    .account
                    .as_ref()
                    .is_some_and(|account| account.connection == "online"),
                snapshot.error.is_some()
            );
        }
        self.reconcile_navigation(&snapshot, window, cx);
        let initialize_list =
            matches!(self.selection, Selection::Initial) && snapshot.account.is_some();
        #[cfg(target_os = "linux")]
        if let Some(unread) = cx.try_global::<crate::tray::Unread>() {
            unread.update(&snapshot.chats);
        }
        let needs_login = snapshot.account.as_ref().is_some_and(|a| !a.authenticated);
        if needs_login {
            if let Some((_, login)) = &self.login_window {
                login.update(cx, |login, cx| login.set_snapshot(snapshot.clone(), cx));
            } else if self.opening_login.is_none() {
                let opening = self::window::open_sign_in(
                    login::Source::Reauthenticate {
                        commands: self.tx.clone(),
                        snapshot: snapshot.clone(),
                        active: self.reauth_active.clone(),
                    },
                    cx,
                );
                let active = self.reauth_active.clone();
                self.opening_login = Some(cx.spawn(async move |this, cx| {
                    let result = opening.await;
                    if !active.load(std::sync::atomic::Ordering::Acquire) {
                        if let Ok((handle, _)) = result {
                            cx.update(|cx| {
                                let _ = handle.update(cx, |_, window, _| window.remove_window());
                            });
                        }
                        return;
                    }
                    let _ = this.update(cx, |this, cx| {
                        this.opening_login = None;
                        match result {
                            Ok((handle, login)) => {
                                if this.view.account.as_ref().is_some_and(|a| !a.authenticated) {
                                    login.update(cx, |login, cx| {
                                        login.set_snapshot(this.view.clone(), cx)
                                    });
                                    this.login_window = Some((handle, login));
                                } else {
                                    let _ =
                                        handle.update(cx, |_, window, _| window.remove_window());
                                }
                            }
                            Err(error) => this.notice = Some(error.to_string()),
                        }
                        cx.notify();
                    });
                }));
            }
        } else if let Some((handle, _)) = self.login_window.take() {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
        self.stickers.update_images(&snapshot);
        if matches!(self.selection, Selection::None)
            && self.view.selected.is_none()
            && let Some(id) = &snapshot.selected
        {
            self.selection = Selection::Chat(id.clone());
            let draft = self.drafts.get(id).cloned().unwrap_or_default();
            self.input
                .update(cx, |input, cx| input.set_value(draft, window, cx));
        }
        if matches!(self.selection, Selection::Initial) && snapshot.account.is_some() {
            self.replies = snapshot.local.replies.clone();
            self.drafts = snapshot.local.drafts.clone();
            self.selection = match &snapshot.selected {
                Some(id) => Selection::Chat(id.clone()),
                None => Selection::None,
            };
            let draft = snapshot
                .selected
                .as_ref()
                .and_then(|id| self.drafts.get(id))
                .cloned()
                .unwrap_or_default();
            self.input
                .update(cx, |input, cx| input.set_value(draft, window, cx));
        }
        if let Submission::Sending { key } = &self.submission
            && let Some(send) = snapshot.local.outbox.iter().find(|s| &s.key == key)
            && !send.stage.in_progress()
        {
            self.submission = Submission::Idle;
        }
        let cleared = lifecycle::settle_drafts(
            &self.view,
            &snapshot,
            &mut self.drafts,
            &mut self.replies,
            &self.cleared_drafts,
        );
        if matches!(&self.selection, Selection::Chat(thread) if cleared.contains(thread)) {
            self.input
                .update(cx, |input, cx| input.set_value("", window, cx));
        }
        if let Selection::Chat(thread) = &self.selection {
            snapshot.retain_selection(thread, &self.view);
        }
        self.selected_messages
            .retain(|id| snapshot.messages.iter().any(|message| &message.id == id));
        let changed_chat = self.view.selected != snapshot.selected;
        let changed_account =
            self.view.account.as_ref().map(|a| &a.id) != snapshot.account.as_ref().map(|a| &a.id);
        if changed_account || changed_chat {
            self.new_messages.clear();
        } else {
            self.new_messages.update(
                self.view.incoming_arrivals,
                snapshot.incoming_arrivals,
                self.scroller.read(cx).is_scrolled_up(),
            );
        }
        if changed_account {
            self.reading_positions.clear();
        } else if changed_chat {
            self.save_reading_position(cx);
        }
        self.immediate.retain(|send| {
            !snapshot
                .local
                .outbox
                .iter()
                .any(|known| known.key == send.key)
        });
        if changed_chat || changed_account {
            self.find = find::Find::default();
            self.find_input
                .update(cx, |input, cx| input.set_value("", window, cx));
        }
        self.view = snapshot;
        if self.navigation.open {
            self.refresh_switcher(cx);
        }
        self.refresh_find(cx);
        self.sync_chat_list(window, cx);
        if initialize_list {
            self.chat_list.update(cx, |list, cx| list.focus(window, cx));
        }
        if changed_chat {
            self.pending_photo = None;
        }
        self.finish_photo(window, cx);
        self.finish_save(window, cx);
        self.sync_rows(changed_chat, cx);
        self.advance_quote_navigation(window, cx);
    }
    fn save_reading_position(&mut self, cx: &App) {
        // Intermediate snapshots during rapid switching may never have rendered rows.
        if self.rows.is_empty() {
            return;
        }
        let Some(thread) = self.view.selected.clone() else {
            return;
        };
        self.reading_positions.retain(|p| p.thread != thread);
        let scroller = self.scroller.read(cx);
        let top = scroller.logical_scroll_top();
        if !scroller.is_following_tail()
            && let Some(row) = self.rows.get(top.item_ix)
        {
            self.reading_positions.push_back(ReadingPosition {
                thread,
                row: row_identity(row),
                offset: top.offset_in_item,
            });
        }
        while self.reading_positions.len() > 50 {
            self.reading_positions.pop_front();
        }
    }
    fn refresh_calendar(&mut self, cx: &mut Context<Self>) {
        if self.clock_check.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.clock_check = std::time::Instant::now();
        let timezone = jiff::tz::TimeZone::system();
        let today = jiff::Timestamp::now()
            .to_zoned_datetime(timezone.clone())
            .date();
        let timezone_changed = timezone != self.timezone;
        if timezone_changed || today != self.today {
            self.timezone = timezone;
            self.today = today;
            if timezone_changed {
                self.sync_rows(false, cx);
            }
            cx.notify();
        }
    }
    fn sync_rows(&mut self, reset: bool, cx: &mut Context<Self>) {
        let next = match (&self.selection, &self.view.account) {
            (Selection::Chat(thread), Some(account))
                if self.view.selected.as_ref() == Some(thread) =>
            {
                timeline::with_dates(
                    timeline::rows(
                        &self.view.messages,
                        &self.view.local.outbox,
                        &self.immediate,
                        &account.id,
                        thread,
                    ),
                    &self.timezone,
                )
            }
            _ => Vec::new(),
        };
        if reset {
            let position = self
                .reading_positions
                .iter()
                .find(|p| Some(&p.thread) == self.view.selected.as_ref())
                .and_then(|p| {
                    next.iter()
                        .position(|row| row_identity(row) == p.row)
                        .map(|item_ix| ListOffset {
                            item_ix,
                            offset_in_item: p.offset,
                        })
                });
            self.scroller.update(cx, |s, cx| {
                s.reset(next.len(), cx);
                if let Some(position) = position {
                    s.scroll_to_offset(position, cx);
                } else {
                    s.scroll_to_end(cx);
                }
            });
        } else if *self.rows != next {
            let old = &self.rows;
            let prefix = old.iter().zip(&next).take_while(|(a, b)| a == b).count();
            let suffix = old
                .iter()
                .rev()
                .zip(next.iter().rev())
                .take(old.len().min(next.len()) - prefix)
                .take_while(|(a, b)| a == b)
                .count();
            self.scroller.update(cx, |s, cx| {
                let anchor = (!s.is_following_tail())
                    .then(|| activity::reading_anchor(old, &next, s.logical_scroll_top()))
                    .flatten();
                s.splice(prefix..old.len() - suffix, next.len() - prefix - suffix, cx);
                if let Some(anchor) = anchor {
                    s.scroll_to_offset(anchor, cx);
                }
            });
        }
        if *self.rows != next {
            self.rows = std::sync::Arc::new(next);
        }
    }
    fn show_submission(&mut self, send: PendingSend, cx: &mut Context<Self>) {
        self.submission = Submission::Sending {
            key: send.key.clone(),
        };
        self.cleared_drafts.insert(send.key.clone());
        self.immediate.push(send);
        self.notice = None;
        self.sync_rows(false, cx);
        self.scroller.update(cx, |s, cx| s.scroll_to_end(cx));
    }
    fn select(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        log::debug!("UI conversation selection requested");
        if matches!(&self.selection,Selection::Chat(current) if current==&id) {
            return;
        }
        if self.command(Command::Select(id.clone())) {
            self.find = find::Find::default();
            self.find_input
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.quote_navigation.reset();
            self.new_messages.clear();
            self.save_reading_position(cx);
            let cached = self.view.select_cached(&id);
            self.selected_messages.clear();
            self.selection = Selection::Chat(id.clone());
            self.pending_photo = None;
            if cached {
                self.sync_rows(true, cx);
            }
            self.notice = None;
            let draft = self.drafts.get(&id).cloned().unwrap_or_default();
            self.input
                .update(cx, |input, cx| input.set_value(draft, window, cx));
            cx.notify();
        }
    }
    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.submission, Submission::Idle) {
            return;
        }
        let Selection::Chat(thread) = &self.selection else {
            return;
        };
        let Some(account) = &self.view.account else {
            return;
        };
        if !account.authenticated || account.connection != "online" {
            self.notice = Some("WeChat is disconnected. Your draft is kept.".into());
            cx.notify();
            return;
        }
        let text = self.input.read(cx).value().to_string();
        if text.trim().is_empty() {
            return;
        }
        if text.len() > whochats::state::MAX_MESSAGE_TEXT_BYTES {
            self.notice = Some(MESSAGE_TOO_LONG_NOTICE.into());
            cx.notify();
            return;
        }
        let content = match self.replies.get(thread) {
            Some(draft) => SendContent::Reply {
                text: text.clone(),
                draft: draft.clone(),
            },
            None => SendContent::Text { text: text.clone() },
        };
        if self
            .view
            .local
            .outbox
            .iter()
            .chain(&self.immediate)
            .any(|send| {
                &send.thread == thread
                    && !send.dismissed
                    && send.account == account.id
                    && send.content == content
                    && (send.stage.in_progress() || matches!(send.stage, SendStage::Uncertain(_)))
            })
        {
            self.notice = Some(
                "This message has an unresolved send. Check its outcome before sending it again."
                    .into(),
            );
            cx.notify();
            return;
        }
        let thread = thread.clone();
        let account = account.id.clone();
        let key = Uuid::new_v4().to_string();
        let created_at = Some(jiff::Timestamp::now().to_string());
        let command = match &content {
            SendContent::Reply { text, draft } => Command::SendReply {
                thread: thread.clone(),
                text: text.clone(),
                draft: draft.clone(),
                key: key.clone(),
                created_at: created_at.clone(),
            },
            _ => Command::Send {
                thread: thread.clone(),
                text,
                key: key.clone(),
                created_at: created_at.clone(),
            },
        };
        if self.command(command) {
            self.show_submission(
                PendingSend::new(&account, &thread, content, key).with_created_at(created_at),
                cx,
            );
            self.replies.remove(&thread);
            self.drafts.remove(&thread);
            self.input
                .update(cx, |input, cx| input.set_value("", window, cx));
        }
        cx.notify();
    }
    fn local_message(&self, send: &PendingSend, cx: &mut Context<Self>) -> AnyElement {
        let settled = send.stage == SendStage::Accepted;
        let problem = matches!(send.stage, SendStage::Failed(_) | SendStage::Uncertain(_));
        let content = match &send.content {
            SendContent::Text { text } | SendContent::Reply { text, .. } => div()
                .min_w_0()
                .max_w_full()
                .whitespace_normal()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .line_height(px(22.))
                .child(text.clone())
                .into_any_element(),
            SendContent::Sticker { draft } => self.pending_sticker(draft),
            SendContent::Video { filename, .. } | SendContent::Image { filename, .. } => {
                Attachment::new()
                    .status(if settled {
                        AttachmentStatus::Complete
                    } else if matches!(send.stage, SendStage::Failed(_)) {
                        AttachmentStatus::Failed
                    } else {
                        AttachmentStatus::Pending
                    })
                    .content(
                        AttachmentContent::new()
                            .title(AttachmentTitle::new(filename.clone()))
                            .description(AttachmentDescription::new(
                                if matches!(send.content, SendContent::Video { .. }) {
                                    "Video"
                                } else {
                                    "Photo"
                                },
                            )),
                    )
                    .into_any_element()
            }
        };
        let color = if settled {
            self.colors.outgoing
        } else {
            self.colors.pending
        };
        let border = if problem {
            0xc4b28a
        } else {
            self.colors.pending_border
        };
        let key = send.key.clone();
        let content = div()
            .min_w_0()
            .max_w_full()
            .flex()
            .flex_col()
            .gap_2()
            .when_some(
                match &send.content {
                    SendContent::Reply { draft, .. } => Some(draft),
                    _ => None,
                },
                |content, draft| {
                    content.child(quote_block(
                        &draft.sender,
                        &draft.preview,
                        self.colors.accent,
                    ))
                },
            )
            .child(content)
            .when(matches!(send.stage, SendStage::Uncertain(_)), |content| {
                content.child(
                    button(SharedString::from(format!("lookup-{key}")), "Check outcome").on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.command(Command::Lookup(key.clone()));
                            cx.notify();
                        }),
                    ),
                )
            });
        let surface = if matches!(send.content, SendContent::Sticker { .. }) {
            content.into_any_element()
        } else {
            Bubble::new()
                .max_w_full()
                .flex_shrink_1()
                .with_variant(BubbleVariant::Tinted)
                .content(
                    BubbleContent::new()
                        .map(|bubble| bubble_tail_surface(bubble, true, color, Some(border)))
                        .text_color(rgb(TEXT))
                        .bg(rgb(color))
                        .border_1()
                        .border_color(rgb(border))
                        .when(!settled, |bubble| bubble.border_dashed())
                        .child(content),
                )
                .into_any_element()
        };
        let row = div().min_w_0().max_w_full().child(
            MessageView::new()
                .id(SharedString::from(format!("pending-{}", send.key)))
                .role(Role::ListItem)
                .alignment(MessageAlignment::End)
                .px_6()
                .py_3()
                .footer(
                    MessageFooter::new()
                        .text_color(rgb(if problem { 0xc4b28a } else { MUTED }))
                        .child(send.stage.label()),
                )
                .content(MessageContent::new().child(message_width(surface))),
        );
        let text = match &send.content {
            SendContent::Text { text } | SendContent::Reply { text, .. } => Some(text.clone()),
            SendContent::Sticker { .. } | SendContent::Image { .. } | SendContent::Video { .. } => {
                None
            }
        };
        let uncertain = matches!(send.stage, SendStage::Uncertain(_));
        let failed = matches!(send.stage, SendStage::Failed(_));
        let key = send.key.clone();
        let owner = cx.entity().downgrade();
        row.id(SharedString::from(format!("local-actions-{key}")))
            .context_menu(move |mut menu, _, _| {
                menu = menu.min_w(px(210.));
                if let Some(text) = &text {
                    let text = text.clone();
                    menu = menu.item(
                        PopupMenuItem::new("Copy Text")
                            .icon(gpui_kit::assets::IconName::Copy)
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(text.clone()))
                            }),
                    );
                }
                if failed {
                    let owner = owner.clone();
                    let key = key.clone();
                    menu = menu.item(
                        PopupMenuItem::new("Retry")
                            .icon(gpui_kit::assets::IconName::RotateCw)
                            .on_click(move |_, window, cx| {
                                let _ = owner
                                    .update(cx, |this, cx| this.retry_failed(&key, window, cx));
                            }),
                    );
                }
                if uncertain || failed {
                    let owner = owner.clone();
                    let key = key.clone();
                    menu = menu.item(
                        PopupMenuItem::new(if failed {
                            "Dismiss"
                        } else {
                            "Dismiss from view"
                        })
                        .icon(gpui_kit::assets::IconName::EyeOff)
                        .on_click(move |_, _, cx| {
                            let _ = owner.update(cx, |this, cx| {
                                this.command(Command::DismissSend(key.clone()));
                                cx.notify();
                            });
                        }),
                    );
                }
                menu
            })
            .into_any_element()
    }
    fn retry_failed(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(send) = self
            .view
            .local
            .outbox
            .iter()
            .find(|s| s.key == key && matches!(s.stage, SendStage::Failed(_)) && !s.dismissed)
            .cloned()
        else {
            return;
        };
        if self
            .view
            .account
            .as_ref()
            .is_none_or(|a| a.id != send.account || !a.authenticated || a.connection != "online")
        {
            self.notice = Some("WeChat is disconnected; retry when connected".into());
            cx.notify();
            return;
        }
        if matches!(&send.content, SendContent::Image { source_id, local_path: None, .. } if source_id.is_empty())
        {
            self.choose_attachment(window, cx);
            return;
        }
        if matches!(&send.content, SendContent::Video { source_id, local_path: None, .. } if source_id.is_empty())
        {
            self.choose_attachment(window, cx);
            return;
        }
        let new_key = Uuid::new_v4().to_string();
        let created_at = Some(jiff::Timestamp::now().to_string());
        if self.command(Command::RetrySend {
            key: key.into(),
            new_key: new_key.clone(),
            created_at: created_at.clone(),
        }) {
            let _ = self.view.local.dismiss_unsent(key);
            self.show_submission(
                PendingSend::new(&send.account, &send.thread, send.content, new_key)
                    .with_created_at(created_at),
                cx,
            );
        }
        cx.notify();
    }
    fn sidebar_logo(&self) -> impl IntoElement {
        let connected = self
            .view
            .account
            .as_ref()
            .is_some_and(|account| account.authenticated && account.connection == "online");
        let status = if connected {
            "Connected"
        } else {
            "Disconnected"
        };
        div()
            .id("sidebar-logo")
            .size(px(38.))
            .flex_shrink_0()
            .tooltip(move |window, cx| {
                gpui_kit::component::tooltip::Tooltip::new(status).build(window, cx)
            })
            .child(logo::element(self.colors.accent, PANEL))
    }
    fn sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let toggle = Button::new("toggle-conversations")
            .ghost()
            .w(px(40.))
            .h(px(40.))
            .text_color(rgb(TEXT))
            .icon(if self.sidebar_collapsed {
                gpui_kit::assets::IconName::PanelLeftOpen
            } else {
                gpui_kit::assets::IconName::PanelLeftClose
            })
            .tooltip(if self.sidebar_collapsed {
                "Expand conversations"
            } else {
                "Collapse conversations"
            })
            .accessibility_label(if self.sidebar_collapsed {
                "Expand conversations"
            } else {
                "Collapse conversations"
            })
            .on_click(cx.listener(|this, _, _, cx| {
                this.sidebar_collapsed = !this.sidebar_collapsed;
                this.chat_list.update(cx, |_, cx| cx.notify());
                cx.notify();
            }));
        let footer = div()
            .debug_selector(|| "sidebar-footer".into())
            .h(px(SIDEBAR_FOOTER_HEIGHT))
            .border_t_1()
            .border_color(rgb(BORDER))
            .px_5()
            .flex_shrink_0()
            .flex()
            .items_center()
            .when(self.sidebar_collapsed, |footer| footer.justify_center())
            .when(!self.sidebar_collapsed, |footer| {
                footer
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("toggle-contact-search")
                            .icon(gpui_kit::assets::IconName::Search)
                            .ghost()
                            .w(px(40.))
                            .h(px(40.))
                            .text_color(rgb(TEXT))
                            .tooltip(if self.show_contact_search {
                                "Hide contact search"
                            } else {
                                "Search contacts"
                            })
                            .accessibility_label("Toggle contact search")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.show_contact_search = !this.show_contact_search;
                                if this.show_contact_search {
                                    this.contact_search
                                        .update(cx, |input, cx| input.focus(window, cx));
                                } else {
                                    this.close_contact_search(window, cx);
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("settings")
                            .icon(gpui_kit::assets::IconName::Settings)
                            .ghost()
                            .w(px(40.))
                            .h(px(40.))
                            .text_color(rgb(TEXT))
                            .tooltip("Settings")
                            .accessibility_label("Settings")
                            .on_click(|_, window, cx| crate::settings_window::open(window, cx)),
                    )
            })
            .child(toggle);
        if self.sidebar_collapsed {
            return div()
                .w(px(94.))
                .h_full()
                .flex_shrink_0()
                .bg(rgb(PANEL))
                .border_r_1()
                .border_color(rgb(BORDER))
                .flex()
                .flex_col()
                .child(
                    div()
                        .px_5()
                        .h(px(78.))
                        .border_b_1()
                        .border_color(rgb(BORDER))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(self.sidebar_logo()),
                )
                .child(
                    gpui_kit::component::list::List::new(&self.chat_list)
                        .small()
                        .flex_1()
                        .min_h_0()
                        .px_4(),
                )
                .child(self.navigation_controls(cx))
                .child(footer)
                .into_any_element();
        }
        div()
            .id("conversations-sidebar")
            .relative()
            .w(self.sidebar_width)
            .max_w(relative(0.5))
            .h_full()
            .flex_shrink_0()
            .bg(rgb(PANEL))
            .border_r_1()
            .border_color(rgb(BORDER))
            .flex()
            .flex_col()
            .child(
                div()
                    .pl(px(28.))
                    .pr_5()
                    .h(px(78.))
                    .border_b_1()
                    .border_color(rgb(BORDER))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .min_w_0()
                            .child(self.sidebar_logo())
                            .child(
                                div()
                                    .min_w_0()
                                    .text_xl()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .truncate()
                                    .child(crate::app::NAME),
                            ),
                    ),
            )
            .child(
                gpui_kit::component::list::List::new(&self.chat_list)
                    .search_placeholder("Search contacts…")
                    .small()
                    .flex_1()
                    .min_h_0()
                    .px_4(),
            )
            .when(self.show_contact_search, |sidebar| {
                sidebar.child(
                    div()
                        .key_context("ContactSearch")
                        .on_action(cx.listener(|this, _: &CloseContactSearch, window, cx| {
                            this.close_contact_search(window, cx);
                        }))
                        .px_4()
                        .py_2()
                        .flex_shrink_0()
                        .child(Input::new(&self.contact_search).small().cleanable(true)),
                )
            })
            .child(self.navigation_controls(cx))
            .child(footer)
            .child(
                resize_handle("conversations-resize", Axis::Horizontal)
                    .inside(HandleEdge::Trailing)
                    .on_drag(SidebarResize, |drag, _, _, cx| cx.new(|_| drag.clone()))
                    .on_click(cx.listener(|this, event: &ClickEvent, _, cx| {
                        if event.click_count() == 2 {
                            this.sidebar_width = px(288.);
                            cx.notify();
                        }
                    })),
            )
            .into_any_element()
    }
    fn conversation(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.view.account.is_none() {
            return empty_state("Starting Whochats…", "Preparing sign-in…")
                .flex_1()
                .h_full()
                .when_some(self.view.error.clone(), |pane, error| {
                    pane.child(Alert::error("startup-error", error).banner())
                })
                .into_any_element();
        }
        if self.view.account.as_ref().is_some_and(|a| !a.authenticated) {
            return empty_state("Signing in…", "Continue in the sign-in window.")
                .flex_1()
                .h_full()
                .into_any_element();
        }
        let Selection::Chat(id) = &self.selection else {
            return empty_state(
                "Your conversations, quietly.",
                "Choose a chat to read and reply.",
            )
            .flex_1()
            .h_full()
            .when_some(self.view.error.clone(), |pane, error| {
                pane.child(Alert::error("conversation-error", error).banner())
            })
            .into_any_element();
        };
        let title = self
            .view
            .chats
            .iter()
            .find(|c| &c.id == id)
            .map(|c| c.title().to_owned())
            .unwrap_or_else(|| "Conversation".into());
        let ready = self.view.selected.as_ref() == Some(id);
        let rows = self.rows.clone();
        let jump_label: SharedString = if self.new_messages.count() > 0 {
            format!("Jump to present · {} new", self.new_messages.count()).into()
        } else {
            "Jump to present".into()
        };
        let history = if ready {
            MessageScroller::new("history", self.scroller.clone(), {
                let view = cx.entity().downgrade();
                move |index, _, cx| {
                    view.update(cx, |this, cx| match rows.get(index) {
                        Some(Row::Message(message)) => {
                            let bubble = if message.is_sticker() {
                                this.sticker_message(message, cx)
                            } else if message.kind == 3 {
                                this.photo_message(message, cx)
                            } else if matches!(message.kind, 43 | 62) {
                                this.video_message(message, cx)
                            } else if message.kind == 49
                                && message.link.is_some()
                                && message.recall.is_none()
                            {
                                this.link_message(message, cx)
                            } else {
                                this.message_row(message, this.colors, cx)
                            };
                            this.message_menu(message, bubble, cx)
                        }
                        Some(Row::Local(send)) => this.local_message(send, cx),
                        Some(Row::Date(date)) => {
                            date_separator(*date, this.today).into_any_element()
                        }
                        None => div().into_any_element(),
                    })
                    .unwrap_or_else(|_| div().into_any_element())
                }
            })
            .with_jump_button_label(jump_label.clone())
            .with_jump_button_renderer(move |button| button.label(jump_label.clone()))
            .with_row_style(StyleRefinement::default().pb(px(0.)).px(px(0.)))
            .flex_1()
            .min_h_0()
            .into_any_element()
        } else {
            div()
                .flex_1()
                .p_8()
                .text_color(rgb(MUTED))
                .child("Loading conversation…")
                .into_any_element()
        };
        let composer_text = self.input.read(cx).value();
        let can_send = matches!(self.submission, Submission::Idle)
            && !composer_text.trim().is_empty()
            && composer_text.len() <= whochats::state::MAX_MESSAGE_TEXT_BYTES
            && self
                .view
                .account
                .as_ref()
                .is_some_and(|a| a.authenticated && a.connection == "online");
        div()
            .relative()
            .on_prepaint({
                let owner = cx.entity().downgrade();
                move |bounds, _, cx| {
                    cx.defer(move |cx| {
                        let _ = owner.update(cx, |this, cx| {
                            if this.stickers.pane_bounds != Some(bounds) {
                                this.stickers.pane_bounds = Some(bounds);
                                cx.notify();
                            }
                        });
                    });
                }
            })
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(78.))
                    .justify_between()
                    .px_6()
                    .flex()
                    .items_center()
                    .border_b_1()
                    .border_color(rgb(BORDER))
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::SEMIBOLD)
                            .min_w_0()
                            .truncate()
                            .child(title),
                    )
                    .child(
                        Button::new("open-find")
                            .ghost()
                            .label("Find")
                            .tooltip("Find in loaded messages · Ctrl/Cmd+F")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_find(&OpenFind, window, cx)
                            })),
                    ),
            )
            .child(self.find_bar(cx))
            .child(self.selection_toolbar(cx))
            .child(self.quote_navigation_status(cx))
            .child(history)
            .child(self.reply_preview(cx))
            .child(self.save_status(cx))
            .when_some(
                self.notice
                    .clone()
                    .or(self.view.persistence_error.clone())
                    .or(self.view.error.clone()),
                |pane, error| {
                    pane.child(
                        div()
                            .debug_selector(|| "composer-alert".into())
                            .w_full()
                            .child(
                                Alert::error("chat-error", error)
                                    .icon(gpui_kit::assets::IconName::TriangleAlert)
                                    .banner()
                                    .when(self.notice.is_some(), |alert| {
                                        alert.on_close(cx.listener(|this, _, _, cx| {
                                            this.dismiss_notice(cx);
                                        }))
                                    }),
                            ),
                    )
                },
            )
            .child(
                div()
                    .debug_selector(|| "chat-composer".into())
                    .relative()
                    .child({
                        let owner = cx.entity().downgrade();
                        canvas(
                            move |bounds, _, cx| {
                                let owner = owner.clone();
                                cx.defer(move |cx| {
                                    let _ = owner.update(cx, |this, cx| {
                                        if this.stickers.composer_bounds != Some(bounds) {
                                            this.stickers.composer_bounds = Some(bounds);
                                            cx.notify();
                                        }
                                    });
                                });
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                    })
                    .child(
                        div()
                            .key_context("Composer")
                            .on_action(cx.listener(Self::paste_image))
                            .on_action(cx.listener(Self::open_find))
                            .border_t_1()
                            .border_color(rgb(BORDER))
                            .px_4()
                            .py_3()
                            .child(
                                InputGroup::new("composer")
                                    .w_full()
                                    .disabled(!ready)
                                    .input(Textarea::new(&self.input).min_h(px(40.)))
                                    .addon(
                                        InputGroupAddon::new("composer-actions")
                                            .child(
                                                Button::new("attach-media")
                                                    .icon(gpui_kit::assets::IconName::Plus)
                                                    .ghost()
                                                    .w(px(40.))
                                                    .h(px(40.))
                                                    .text_color(rgb(MUTED))
                                                    .tooltip("Attach image or video")
                                                    .accessibility_label("Attach image or video")
                                                    .disabled(
                                                        !ready
                                                            || self.replies.contains_key(id)
                                                            || !matches!(
                                                                self.submission,
                                                                Submission::Idle
                                                            ),
                                                    )
                                                    .on_click(cx.listener(
                                                        |this, _, window, cx| {
                                                            this.choose_attachment(window, cx)
                                                        },
                                                    )),
                                            )
                                            .child(self.sticker_popover(
                                                !ready
                                                    || !matches!(self.submission, Submission::Idle),
                                                cx,
                                            )),
                                    )
                                    .addon(
                                        InputGroupAddon::new("composer-submit")
                                            .align(InputGroupAddonAlignment::InlineEnd)
                                            .child(
                                                if !composer_text.trim().is_empty()
                                                    || matches!(
                                                        self.submission,
                                                        Submission::Sending { .. }
                                                    )
                                                {
                                                    let label = if matches!(
                                                        self.submission,
                                                        Submission::Sending { .. }
                                                    ) {
                                                        "Sending…"
                                                    } else {
                                                        "Send message"
                                                    };
                                                    Button::new("send")
                                                        .icon(gpui_kit::assets::IconName::Send)
                                                        .ghost()
                                                        .w(px(40.))
                                                        .h(px(40.))
                                                        .text_color(rgb(self.colors.accent))
                                                        .tooltip(label)
                                                        .accessibility_label(label)
                                                        .disabled(!can_send)
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.send(window, cx)
                                                            },
                                                        ))
                                                } else {
                                                    Button::new("voice-message")
                                                        .icon(gpui_kit::assets::IconName::Mic)
                                                        .ghost()
                                                        .w(px(40.))
                                                        .h(px(40.))
                                                        .text_color(rgb(MUTED))
                                                        .tooltip(
                                                            "Voice messages aren’t available yet",
                                                        )
                                                        .accessibility_label(
                                                            "Voice messages aren’t available yet",
                                                        )
                                                        .disabled(true)
                                                },
                                            ),
                                    ),
                            ),
                    ),
            )
            .into_any_element()
    }
}
impl Render for ChatWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("chat-window")
            .key_context(
                if self.quote_navigation.is_seeking() && !self.show_contact_search {
                    "ChatWindow QuoteNavigation"
                } else if self.find.open {
                    "ChatWindow ConversationFindActive"
                } else {
                    "ChatWindow"
                },
            )
            .on_action(
                cx.listener(|this, _: &gpui_kit::component::input::Escape, _, cx| {
                    if this.navigation.open || !this.dismiss_notice(cx) {
                        cx.propagate();
                    }
                }),
            )
            .on_action(cx.listener(Self::open_switcher))
            .on_action(cx.listener(Self::next_unread))
            .on_action(cx.listener(Self::close_find))
            .track_focus(&self.quote_focus)
            .on_action(cx.listener(|this, _: &CancelQuoteNavigation, window, cx| {
                if this.quote_navigation.cancel() {
                    this.advance_quote_navigation(window, cx);
                    cx.notify();
                } else {
                    cx.propagate();
                }
            }))
            .relative()
            .size_full()
            .flex()
            .on_drop(cx.listener(Self::drop_attachment))
            .on_drag_move::<SidebarResize>(cx.listener(
                |this, event: &DragMoveEvent<SidebarResize>, _, cx| {
                    this.sidebar_width =
                        (event.event.position.x - event.bounds.left()).clamp(px(220.), px(480.));
                    cx.notify();
                },
            ))
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .font(crate::fonts::ui_font(cx))
            .text_base()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" && !this.navigation.open {
                    if this.dismiss_notice(cx) {
                        cx.stop_propagation();
                        return;
                    }
                    this.stickers.close();
                    this.pending_photo = None;
                    this.selected_messages.clear();
                    cx.notify();
                }
            }))
            .child(self.sidebar(cx))
            .child(self.conversation(cx))
            .when(self.navigation.open, |root| root.child(self.switcher(cx)))
    }
}
fn button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Button {
    Button::new(id).label(label).small()
}

fn empty_state(title: &str, description: &str) -> EmptyState {
    EmptyState::new().header(
        EmptyHeader::new()
            .title(EmptyTitle::new().child(title.to_owned()))
            .description(EmptyDescription::new().child(description.to_owned())),
    )
}

// Keep the tip on the avatar's bottom baseline. It fits within the existing
// row gap; the one-pixel overlap joins filled and bordered surfaces cleanly.
fn bubble_tail_surface<E: Styled + ParentElement>(
    surface: E,
    outgoing: bool,
    color: u32,
    border: Option<u32>,
) -> E {
    let mut surface = surface.relative();
    surface.style().overflow.x = Some(Overflow::Visible);
    surface.style().overflow.y = Some(Overflow::Visible);
    let surface = if outgoing {
        surface.rounded_br(px(0.))
    } else {
        surface.rounded_bl(px(0.))
    };
    surface.child(
        canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                let (left, right) = (bounds.left(), bounds.right());
                let (top, bottom) = (bounds.top(), bounds.bottom());
                let (start, tip, bend) = if outgoing {
                    (
                        point(left, top),
                        point(right, bottom),
                        point(
                            left + bounds.size.width * 0.05,
                            top + bounds.size.height * 0.9,
                        ),
                    )
                } else {
                    (
                        point(right, top),
                        point(left, bottom),
                        point(
                            left + bounds.size.width * 0.95,
                            top + bounds.size.height * 0.9,
                        ),
                    )
                };
                let join = point(start.x, bottom);
                let mut fill = PathBuilder::fill();
                fill.move_to(start);
                fill.curve_to(tip, bend);
                fill.line_to(join);
                fill.close();
                if let Ok(path) = fill.build() {
                    window.paint_path(path, rgb(color));
                }
                if let Some(border) = border {
                    let mut edge = PathBuilder::stroke(px(1.));
                    edge.move_to(start);
                    edge.curve_to(tip, bend);
                    edge.line_to(join);
                    if let Ok(path) = edge.build() {
                        window.paint_path(path, rgb(border));
                    }
                }
            },
        )
        .absolute()
        .bottom_0()
        .w(px(7.))
        .h(px(10.))
        .map(|tail| {
            if outgoing {
                tail.right(px(-6.))
            } else {
                tail.left(px(-6.))
            }
        }),
    )
}

fn date_separator(date: Option<jiff::civil::Date>, today: jiff::civil::Date) -> impl IntoElement {
    let line = || div().flex_1().h(px(1.)).bg(rgb(BORDER));
    div()
        .id(SharedString::from(format!("date-{date:?}")))
        .px_6()
        .py_3()
        .flex()
        .items_center()
        .gap_3()
        .text_xs()
        .text_color(rgb(MUTED))
        .child(line())
        .child(timeline::date_label(date, today))
        .child(line())
}

fn message_width(content: impl IntoElement) -> Div {
    div()
        .min_w_0()
        .max_w(relative(0.78))
        .child(div().min_w_0().max_w(px(MESSAGE_MAX_WIDTH)).child(content))
}

fn quote_block(sender: &str, preview: &str, accent: u32) -> Div {
    div()
        .min_w_0()
        .max_w_full()
        .overflow_hidden()
        .border_l_2()
        .border_color(rgb(accent))
        .pl_3()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .text_xs()
                .text_color(rgb(accent))
                .min_w_0()
                .max_w_full()
                .truncate()
                .child(sender.to_owned()),
        )
        .child(
            div()
                .text_xs()
                .text_color(rgb(MUTED))
                .min_w_0()
                .max_w_full()
                .truncate()
                .child(preview.to_owned()),
        )
}
