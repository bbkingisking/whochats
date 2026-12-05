use crate::appearance::Palette;
mod activity;
mod login;
mod messages;
mod photos;
mod stickers;
use gpui_kit::{
    component::{
        Disableable,
        avatar::Avatar,
        bubble::{Bubble, BubbleContent, BubbleVariant},
        button::{Button, ButtonVariants},
        input::{InputEvent, Textarea, TextareaState},
        menu::{ContextMenuExt, PopupMenuItem},
        message::{Message as MessageView, MessageAlignment, MessageContent, MessageFooter},
        message_scroller::{MessageScroller, MessageScrollerState},
    },
    prelude::FluentBuilder,
    *,
};
use std::{
    collections::{HashMap, HashSet},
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

const BG: u32 = 0x181616;
const PANEL: u32 = 0x0d0c0c;
const BORDER: u32 = 0x302d2d;
const TEXT: u32 = 0xc5c9c5;
const MUTED: u32 = 0xa6a69c;

enum Selection {
    Initial,
    None,
    Chat(String),
}
enum Submission {
    Idle,
    Sending { key: String },
}
pub struct ChatWindow {
    colors: Palette,
    message_font_weight: FontWeight,
    compact: bool,
    title: SharedString,
    draft_mailbox: whochats::drafts::Mailbox,
    tx: SyncSender<Command>,
    rx: Receiver<Snapshot>,
    view: Snapshot,
    selection: Selection,
    submission: Submission,
    drafts: HashMap<String, String>,
    replies: HashMap<String, whochats::replies::Draft>,
    selected_messages: HashSet<String>,
    input: Entity<TextareaState>,
    scroller: Entity<MessageScrollerState>,
    activity: activity::Activity,
    rows: std::sync::Arc<Vec<Row>>,
    immediate: Vec<PendingSend>,
    cleared_drafts: HashSet<String>,
    notice: Option<String>,
    stickers: stickers::StickerUi,
    pending_photo: Option<whochats::stickers::ImageKey>,
    login_image: Option<std::sync::Arc<RenderImage>>,
    _events: Subscription,
    _pump: Task<()>,
}
impl ChatWindow {
    pub fn new(
        connection: Connection,
        colors: Palette,
        message_font_weight: FontWeight,
        compact: bool,
        title: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Write a message…")
                .auto_grow(1, 6)
                .submit_on_enter(true)
        });
        let scroller = cx.new(|cx| MessageScrollerState::new(0, cx));
        let events = cx.subscribe_in(
            &input,
            window,
            |this, state, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    if let Selection::Chat(thread) = &this.selection {
                        let text = state.read(cx).value().to_string();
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
            colors,
            message_font_weight,
            compact,
            title: title.into(),
            draft_mailbox: connection.drafts,
            tx: connection.commands,
            rx: connection.updates,
            view: Snapshot::default(),
            selection: Selection::Initial,
            submission: Submission::Idle,
            drafts: HashMap::new(),
            replies: HashMap::new(),
            selected_messages: HashSet::new(),
            input,
            scroller,
            activity: activity::Activity::default(),
            rows: Default::default(),
            immediate: Vec::new(),
            cleared_drafts: HashSet::new(),
            notice: None,
            stickers: stickers::StickerUi::default(),
            pending_photo: None,
            login_image: None,
            _events: events,
            _pump: pump,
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
        match self.tx.try_send(command) {
            Ok(()) => true,
            Err(_) => {
                self.notice = Some(
                    "Backend worker is busy or stopped. Your text remains in the composer.".into(),
                );
                false
            }
        }
    }
    fn drain(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut changed = false;
        loop {
            match self.rx.try_recv() {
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
        self.poll_view_requests(window, cx);
        if changed {
            cx.notify();
        }
    }
    fn apply(&mut self, snapshot: Snapshot, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(target_os = "linux")]
        if let Some(unread) = cx.try_global::<crate::tray::Unread>() {
            unread.update(&snapshot.chats);
        }
        let changed_qr = match (&self.view.login.qr, &snapshot.login.qr) {
            (Some(old), Some(new)) => !std::sync::Arc::ptr_eq(old, new),
            (None, None) => false,
            _ => true,
        };
        if changed_qr {
            self.login_image = snapshot
                .login
                .qr
                .as_ref()
                .map(|pixels| std::sync::Arc::new(RenderImage::new(pixels.frames.clone())));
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
        // A manual lookup can also resolve a previously lost response, after
        // the immediate submission UI has ended. Clear only its matching draft.
        for send in &snapshot.local.outbox {
            let was_accepted = self
                .view
                .local
                .outbox
                .iter()
                .any(|old| old.key == send.key && old.stage == SendStage::Accepted);
            if send.stage == SendStage::Accepted
                && !was_accepted
                && !self.cleared_drafts.contains(&send.key)
                && self
                    .drafts
                    .get(&send.thread)
                    .is_some_and(|text| send.content.matches_text(text))
            {
                self.drafts.remove(&send.thread);
                if matches!(&self.selection, Selection::Chat(id) if id == &send.thread) {
                    self.input
                        .update(cx, |input, cx| input.set_value("", window, cx));
                }
            }
        }
        for send in &snapshot.local.outbox {
            if send.stage == SendStage::Accepted
                && !self.cleared_drafts.contains(&send.key)
                && let SendContent::Reply { draft, .. } = &send.content
                && self.replies.get(&send.thread) == Some(draft)
            {
                self.replies.remove(&send.thread);
            }
        }
        self.selected_messages
            .retain(|id| snapshot.messages.iter().any(|message| &message.id == id));
        let changed_chat = self.view.selected != snapshot.selected;
        self.immediate.retain(|send| {
            !snapshot
                .local
                .outbox
                .iter()
                .any(|known| known.key == send.key)
        });
        self.view = snapshot;
        if changed_chat {
            self.pending_photo = None;
        }
        self.finish_photo(window, cx);
        self.sync_rows(changed_chat, cx);
    }
    fn sync_rows(&mut self, reset: bool, cx: &mut Context<Self>) {
        let next = match (&self.selection, &self.view.account) {
            (Selection::Chat(thread), Some(account))
                if self.view.selected.as_ref() == Some(thread) =>
            {
                timeline::rows(
                    &self.view.messages,
                    &self.view.local.outbox,
                    &self.immediate,
                    &account.id,
                    thread,
                )
            }
            _ => Vec::new(),
        };
        if reset {
            self.scroller.update(cx, |s, cx| {
                s.reset(next.len(), cx);
                s.scroll_to_end(cx);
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
                s.splice(prefix..old.len() - suffix, next.len() - prefix - suffix, cx);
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
        if matches!(&self.selection,Selection::Chat(current) if current==&id) {
            return;
        }
        if self.command(Command::Select(id.clone())) {
            self.selected_messages.clear();
            self.selection = Selection::Chat(id.clone());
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
        let command = match &content {
            SendContent::Reply { text, draft } => Command::SendReply {
                thread: thread.clone(),
                text: text.clone(),
                draft: draft.clone(),
                key: key.clone(),
            },
            _ => Command::Send {
                thread: thread.clone(),
                text,
                key: key.clone(),
            },
        };
        if self.command(command) {
            self.show_submission(PendingSend::new(&account, &thread, content, key), cx);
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
                .text_sm()
                .font_weight(self.message_font_weight)
                .line_height(px(22.))
                .child(text.clone())
                .into_any_element(),
            SendContent::Sticker { draft } => self.pending_sticker(draft),
            SendContent::Video { filename, .. } => div()
                .text_sm()
                .child(format!("Video · {filename}"))
                .into_any_element(),
            SendContent::Image { filename, .. } => div()
                .text_sm()
                .child(format!("Photo · {filename}"))
                .into_any_element(),
        };
        let key = send.key.clone();
        let row = div().child(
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
                .content(
                    MessageContent::new().bubble(
                        Bubble::new().with_variant(BubbleVariant::Tinted).content(
                            BubbleContent::new()
                                .text_color(rgb(TEXT))
                                .bg(rgb(if settled {
                                    self.colors.outgoing
                                } else {
                                    self.colors.pending
                                }))
                                .border_1()
                                .border_color(rgb(if problem {
                                    0xc4b28a
                                } else {
                                    self.colors.pending_border
                                }))
                                .when(!settled, |bubble| bubble.border_dashed())
                                .flex()
                                .flex_col()
                                .gap_2()
                                .when_some(
                                    match &send.content {
                                        SendContent::Reply { draft, .. } => Some(draft),
                                        _ => None,
                                    },
                                    |bubble, draft| {
                                        bubble.child(quote_block(
                                            &draft.sender,
                                            &draft.preview,
                                            self.colors.accent,
                                        ))
                                    },
                                )
                                .child(content)
                                .when(matches!(send.stage, SendStage::Uncertain(_)), |bubble| {
                                    bubble.child(
                                        button(
                                            SharedString::from(format!("lookup-{key}")),
                                            "Check outcome",
                                        )
                                        .on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                this.command(Command::Lookup(key.clone()));
                                                cx.notify();
                                            }),
                                        ),
                                    )
                                }),
                        ),
                    ),
                ),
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
        if self.command(Command::RetrySend {
            key: key.into(),
            new_key: new_key.clone(),
        }) {
            let _ = self.view.local.dismiss_unsent(key);
            self.show_submission(
                PendingSend::new(&send.account, &send.thread, send.content, new_key),
                cx,
            );
        }
        cx.notify();
    }
    fn sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let rows = self.view.chats.iter().map(|chat| {
            let id = chat.id.clone();
            let menu_thread = chat.id.clone();
            let owner = cx.entity().downgrade();
            let selected = matches!(&self.selection,Selection::Chat(current) if current==&id);
            let initial = chat.title().chars().next().unwrap_or('?').to_string();
            let avatar = self
                .image_key(
                    whochats::stickers::ImageTarget::Avatar(chat.id.clone()),
                    false,
                )
                .and_then(|key| {
                    self.request_sticker_image(&key);
                    self.stickers.rendered.get(&key).cloned()
                });
            div()
                .id(SharedString::from(format!("chat-{}", chat.id)))
                .role(Role::Button)
                .aria_label(SharedString::from(chat.title().to_owned()))
                .w_full()
                .p_3()
                .flex()
                .gap_3()
                .items_center()
                .cursor_pointer()
                .rounded_md()
                .bg(rgb(if selected {
                    self.colors.selected_chat
                } else {
                    PANEL
                }))
                .hover(|s| s.bg(rgb(0x252323)))
                .on_click(
                    cx.listener(move |this, _, window, cx| this.select(id.clone(), window, cx)),
                )
                .child(
                    div()
                        .size(px(38.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_lg()
                        .overflow_hidden()
                        .bg(rgb(self.colors.selected_chat))
                        .text_color(rgb(self.colors.accent))
                        .child(match avatar {
                            Some(image) => img(image)
                                .size(px(38.))
                                .object_fit(ObjectFit::Cover)
                                .into_any_element(),
                            None => div().child(initial).into_any_element(),
                        }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(TEXT))
                                .truncate()
                                .child(chat.title().to_owned()),
                        )
                        .child(
                            div().text_xs().text_color(rgb(MUTED)).truncate().child(
                                chat.last_message
                                    .as_ref()
                                    .map(|m| m.text.clone())
                                    .unwrap_or_else(|| "No messages yet".into()),
                            ),
                        ),
                )
                .when(chat.unread_count > 0, |row| {
                    row.child(
                        div()
                            .px_2()
                            .py_1()
                            .rounded_full()
                            .bg(rgb(self.colors.accent))
                            .text_color(rgb(PANEL))
                            .text_xs()
                            .child(chat.unread_count.to_string()),
                    )
                })
                .context_menu(move |menu, _, cx| {
                    // Resolve the target at opening time, independently of selection.
                    let state = owner
                        .update(cx, |this, _| {
                            let account = this.view.account.as_ref()?.id.clone();
                            let chat =
                                this.view.chats.iter().find(|chat| chat.id == menu_thread)?;
                            Some((account, chat.unread_count, chat.read_state_version.clone()))
                        })
                        .ok()
                        .flatten();
                    let enabled = state
                        .as_ref()
                        .is_some_and(|(_, unread, version)| *unread > 0 && version.is_some());
                    let target = menu_thread.clone();
                    let owner = owner.clone();
                    menu.min_w(px(200.)).item(
                        PopupMenuItem::new("Mark as read")
                            .icon(gpui_kit::assets::IconName::CircleCheck)
                            .disabled(!enabled)
                            .on_click(move |_, _, cx| {
                                let Some((account, _, Some(version))) = &state else {
                                    return;
                                };
                                let _ = owner.update(cx, |this, cx| {
                                    if this
                                        .view
                                        .account
                                        .as_ref()
                                        .is_some_and(|current| &current.id == account)
                                    {
                                        this.command(Command::MarkRead {
                                            account: account.clone(),
                                            thread: target.clone(),
                                            version: version.clone(),
                                        });
                                        cx.notify();
                                    }
                                });
                            }),
                    )
                })
        });
        div()
            .w(px(if self.compact { 188. } else { 288. }))
            .h_full()
            .flex_shrink_0()
            .bg(rgb(PANEL))
            .border_r_1()
            .border_color(rgb(BORDER))
            .flex()
            .flex_col()
            .child(
                div().p_5().flex().flex_col().gap_2().child(
                    div()
                        .text_xl()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(self.title.clone()),
                ),
            )
            .child(
                div()
                    .px_5()
                    .py_2()
                    .text_xs()
                    .text_color(rgb(0x938aa9))
                    .child("CONVERSATIONS"),
            )
            .child(
                div()
                    .id("chat-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_2()
                    .children(rows),
            )
            .into_any_element()
    }
    fn conversation(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.view.needs_profile {
            return div()
                .flex_1()
                .h_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_4()
                .child(div().text_2xl().child("Welcome to Whochats"))
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(MUTED))
                        .child("Create a local profile, then sign in with your phone."),
                )
                .child(
                    button("create-profile", "Create local profile").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.command(Command::CreateProfile);
                            cx.notify();
                        },
                    )),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(0xc4746e))
                        .child(self.view.error.clone().unwrap_or_default()),
                )
                .into_any_element();
        }
        if self.view.account.as_ref().is_some_and(|a| !a.authenticated) {
            return self.login_panel(cx);
        }
        let Selection::Chat(id) = &self.selection else {
            return div()
                .flex_1()
                .h_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_3()
                .child(div().text_2xl().child("Your conversations, quietly."))
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(MUTED))
                        .child("Choose a chat to read and reply."),
                )
                .child(
                    div()
                        .mt_4()
                        .px_6()
                        .max_w(px(520.))
                        .text_sm()
                        .text_color(rgb(0xc4746e))
                        .child(self.view.error.clone().unwrap_or_default()),
                )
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
        let history = if ready {
            MessageScroller::new("history", self.scroller.clone(), {
                let view = cx.entity().downgrade();
                move |index, _, cx| {
                    view.update(cx, |this, cx| match rows.get(index) {
                        Some(Row::Message(message)) => {
                            let mut displayed = message.clone();
                            if let Some(sender) = message.sender_id.as_deref() {
                                if let Some(chat) =
                                    this.view.chats.iter().find(|chat| chat.id == sender)
                                {
                                    displayed.sender_id = Some(chat.title().to_owned());
                                }
                            }
                            let message = &displayed;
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
                                this.link_message(message)
                            } else {
                                message_row(message, this.colors, this.message_font_weight)
                            };
                            this.message_menu(message, bubble, cx)
                        }
                        Some(Row::Local(send)) => this.local_message(send, cx),
                        None => div().into_any_element(),
                    })
                    .unwrap_or_else(|_| div().into_any_element())
                }
            })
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
        let can_send = matches!(self.submission, Submission::Idle)
            && !self.input.read(cx).value().trim().is_empty()
            && self
                .view
                .account
                .as_ref()
                .is_some_and(|a| a.authenticated && a.connection == "online");
        div()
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
                            .child(title),
                    ),
            )
            .child(self.selection_toolbar(cx))
            .child(history)
            .child(self.sticker_panel(cx))
            .child(self.reply_preview(cx))
            .when_some(
                self.notice
                    .clone()
                    .or(self.view.persistence_error.clone())
                    .or(self.view.error.clone()),
                |pane, error| {
                    pane.child(
                        div()
                            .px_6()
                            .py_2()
                            .text_xs()
                            .text_color(rgb(0xc4746e))
                            .child(error),
                    )
                },
            )
            .child(
                div()
                    .border_t_1()
                    .border_color(rgb(BORDER))
                    .px_4()
                    .py_3()
                    .flex()
                    .items_center()
                    .gap_3()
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
                                    || !matches!(self.submission, Submission::Idle),
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.choose_attachment(window, cx)
                            })),
                    )
                    .child(
                        Button::new("stickers-toggle")
                            .icon(gpui_kit::assets::IconName::Sticker)
                            .ghost()
                            .w(px(40.))
                            .h(px(40.))
                            .text_color(rgb(MUTED))
                            .tooltip("Stickers")
                            .accessibility_label("Stickers")
                            .disabled(!ready || self.replies.contains_key(id))
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_stickers(cx))),
                    )
                    .child(
                        div().flex_1().min_w_0().px_3().child(
                            Textarea::new(&self.input)
                                .appearance(false)
                                .bordered(false)
                                .disabled(!ready)
                                .w_full(),
                        ),
                    )
                    .child(
                        if !self.input.read(cx).value().trim().is_empty()
                            || matches!(self.submission, Submission::Sending { .. })
                        {
                            let label = if matches!(self.submission, Submission::Sending { .. }) {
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
                                .on_click(cx.listener(|this, _, window, cx| this.send(window, cx)))
                        } else {
                            Button::new("voice-message")
                                .icon(gpui_kit::assets::IconName::Mic)
                                .ghost()
                                .w(px(40.))
                                .h(px(40.))
                                .text_color(rgb(MUTED))
                                .tooltip("Voice messages aren’t available yet")
                                .accessibility_label("Voice messages aren’t available yet")
                                .disabled(true)
                        },
                    ),
            )
            .into_any_element()
    }
}
impl Render for ChatWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("chat-window")
            .size_full()
            .flex()
            .on_drop(cx.listener(Self::drop_attachment))
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .font(crate::fonts::ui_font(cx))
            .text_base()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    this.stickers.close();
                    this.pending_photo = None;
                    this.selected_messages.clear();
                    cx.notify();
                }
            }))
            .child(self.sidebar(cx))
            .child(self.conversation(cx))
    }
}
fn button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    div()
        .id(id)
        .role(Role::Button)
        .px_3()
        .py_2()
        .rounded_md()
        .text_xs()
        .cursor_pointer()
        .bg(rgb(0x302e2e))
        .text_color(rgb(TEXT))
        .hover(|s| s.bg(rgb(0x3c3a36)))
        .child(label.into())
}
fn message_shell(message: &Message, content: impl IntoElement) -> AnyElement {
    message_component(message, content)
}

fn message_component(message: &Message, content: impl IntoElement) -> AnyElement {
    let outgoing = message.direction == "outgoing";
    let sender = if outgoing {
        "You"
    } else {
        message.sender_id.as_deref().unwrap_or("Contact")
    };
    let hover: SharedString = format!("message-hover-{}", message.id).into();
    let row = MessageView::new()
        .id(SharedString::from(format!("message-{}", message.id)))
        .role(Role::ListItem)
        .alignment(if outgoing {
            MessageAlignment::End
        } else {
            MessageAlignment::Start
        })
        .px_6()
        .py_3()
        .when(!outgoing, |row| {
            row.avatar(Avatar::new().name(sender.to_owned()).size_8())
        })
        .content(
            MessageContent::new().child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .when(outgoing, |row| row.flex_row_reverse())
                    .child(div().min_w_0().max_w(relative(0.78)).child(content))
                    .child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .whitespace_nowrap()
                            .invisible()
                            .group_hover(&hover, |time| time.visible())
                            .child(message.time()),
                    ),
            ),
        );
    div().w_full().group(hover).child(row).into_any_element()
}
fn message_row(message: &Message, colors: Palette, weight: FontWeight) -> AnyElement {
    message_row_with_thumbnail(message, colors, weight, None)
}
fn message_row_with_thumbnail(
    message: &Message,
    colors: Palette,
    weight: FontWeight,
    thumbnail: Option<std::sync::Arc<RenderImage>>,
) -> AnyElement {
    let outgoing = message.direction == "outgoing";
    if let Some(link) = message
        .link
        .as_ref()
        .filter(|_| message.kind == 49 && message.recall.is_none())
    {
        let url = link.browser_url().map(str::to_owned);
        let mut tile = div()
            .id(SharedString::from(format!("shared-link-{}", message.id)))
            .w(px(320.))
            .max_w_full()
            .p_4()
            .rounded(px(14.))
            .bg(rgb(if outgoing { colors.outgoing } else { 0x252222 }))
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(link.title.clone().unwrap_or_else(|| "Shared link".into())),
            );
        if let Some(image) = thumbnail {
            tile = tile.child(
                img(image)
                    .w_full()
                    .h(px(160.))
                    .object_fit(ObjectFit::Contain),
            );
        }
        if let Some(description) = &link.description {
            tile = tile.child(div().text_sm().child(description.clone()));
        }
        if let Some(url) = url {
            tile = tile
                .cursor_pointer()
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(colors.accent))
                        .child(url.clone()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(MUTED))
                        .child("Open in browser ↗"),
                )
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    cx.open_url(&url);
                });
        }
        return message_shell(message, tile);
    }
    message_component(
        message,
        Bubble::new()
            .max_w_full()
            .with_variant(if outgoing {
                BubbleVariant::Tinted
            } else {
                BubbleVariant::Secondary
            })
            .content(
                BubbleContent::new()
                    .bg(rgb(if outgoing { colors.outgoing } else { 0x252222 }))
                    .text_color(rgb(TEXT))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .when_some(message.quote.as_ref(), |bubble, quote| {
                        bubble.child(quote_block(quote.sender(), quote.excerpt(), colors.accent))
                    })
                    .child(
                        div()
                            .text_sm()
                            .font_weight(weight)
                            .line_height(px(22.))
                            .child(message.display_body()),
                    ),
            ),
    )
}

fn quote_block(sender: &str, preview: &str, accent: u32) -> Div {
    div()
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
                .child(sender.to_owned()),
        )
        .child(
            div()
                .text_xs()
                .text_color(rgb(MUTED))
                .truncate()
                .child(preview.to_owned()),
        )
}
