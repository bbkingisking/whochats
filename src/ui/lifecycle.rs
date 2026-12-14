//! The native window is disposable; the worker connection and unsent edits are not.
use super::*;
use gpui_kit::component::WindowExt;

actions!(whochats, [CloseWindow, Quit]);

#[derive(Default)]
struct Windows {
    main: Option<(AnyWindowHandle, WeakEntity<ChatWindow>)>,
    hidden: Option<Retained>,
    opening: bool,
    pending: Option<PendingTarget>,
}
impl Global for Windows {}

#[derive(Clone)]
struct PendingTarget {
    target: crate::notifications::Target,
    started: std::time::Instant,
}

enum TargetResult {
    Accepted,
    Busy,
    Invalid,
}

pub(super) struct Retained {
    connection: Option<Connection>,
    snapshot: Snapshot,
    selection: Selection,
    submission: Submission,
    drafts: HashMap<String, String>,
    replies: HashMap<String, whochats::replies::Draft>,
    immediate: Vec<PendingSend>,
    cleared: HashSet<String>,
    positions: VecDeque<ReadingPosition>,
    sidebar_collapsed: bool,
    sidebar_width: Pixels,
    notice: Option<String>,
    pending_save: Option<Command>,
    confirmed_save: Option<String>,
}

/// The same acceptance rules apply with or without a native window. A late
/// acknowledgement must never clear a newer draft or a different reply target.
pub(super) fn settle_drafts(
    previous: &Snapshot,
    snapshot: &Snapshot,
    drafts: &mut HashMap<String, String>,
    replies: &mut HashMap<String, whochats::replies::Draft>,
    cleared: &HashSet<String>,
) -> Vec<String> {
    let mut changed = Vec::new();
    for send in &snapshot.local.outbox {
        if send.stage != SendStage::Accepted || cleared.contains(&send.key) {
            continue;
        }
        let was_accepted = previous
            .local
            .outbox
            .iter()
            .any(|old| old.key == send.key && old.stage == SendStage::Accepted);
        if !was_accepted
            && drafts
                .get(&send.thread)
                .is_some_and(|text| send.content.matches_text(text))
        {
            drafts.remove(&send.thread);
            changed.push(send.thread.clone());
        }
        if let SendContent::Reply { draft, .. } = &send.content
            && replies.get(&send.thread) == Some(draft)
        {
            replies.remove(&send.thread);
        }
    }
    changed
}

impl Retained {
    fn receive(&mut self, mut snapshot: Snapshot) {
        settle_drafts(
            &self.snapshot,
            &snapshot,
            &mut self.drafts,
            &mut self.replies,
            &self.cleared,
        );
        if let Submission::Sending { key } = &self.submission
            && snapshot
                .local
                .outbox
                .iter()
                .any(|send| &send.key == key && !send.stage.in_progress())
        {
            self.submission = Submission::Idle;
        }
        if let Selection::Chat(thread) = &self.selection {
            snapshot.retain_selection(thread, &self.snapshot);
        }
        self.immediate.retain(|send| {
            !snapshot
                .local
                .outbox
                .iter()
                .any(|known| known.key == send.key)
        });
        media_save::awaiting_ack(&mut self.confirmed_save, snapshot.media_save.as_ref());
        self.snapshot = snapshot;
    }

    fn drain(&mut self) {
        if let Some(connection) = &self.connection {
            media_save::flush(&connection.commands, &mut self.pending_save);
        }
        loop {
            let result = self
                .connection
                .as_ref()
                .expect("hidden session owns connection")
                .updates
                .try_recv();
            match result {
                Ok(snapshot) => self.receive(snapshot),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.notice = Some(
                        "Backend worker stopped. Quit and restart Whochats to reconnect.".into(),
                    );
                    break;
                }
            }
        }
    }

    pub(super) fn build(mut self, window: &mut Window, cx: &mut Context<ChatWindow>) -> ChatWindow {
        self.drain();
        let connection = self
            .connection
            .take()
            .expect("connection is handed back once");
        let mut view = ChatWindow::new(connection, crate::appearance::PALETTE, window, cx);
        view.selection = self.selection;
        view.submission = self.submission;
        view.drafts = self.drafts;
        view.replies = self.replies;
        view.immediate = self.immediate;
        view.cleared_drafts = self.cleared;
        view.reading_positions = self.positions;
        view.sidebar_collapsed = self.sidebar_collapsed;
        view.sidebar_width = self.sidebar_width;
        view.notice = self.notice;
        view.pending_save = self.pending_save;
        view.confirmed_save = self.confirmed_save;
        view.view = self.snapshot.clone();
        let draft = match &view.selection {
            Selection::Chat(thread) => view.drafts.get(thread).cloned().unwrap_or_default(),
            _ => String::new(),
        };
        view.input
            .update(cx, |input, cx| input.set_value(draft, window, cx));
        view.apply(self.snapshot, window, cx);
        view.sync_rows(true, cx);
        view.chat_list.update(cx, |list, cx| list.focus(window, cx));
        view
    }
}

impl ChatWindow {
    fn detach(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Retained {
        self.save_reading_position(cx);
        self.quote_navigation.reset();
        self._pump.take();
        self.reauth_active
            .store(false, std::sync::atomic::Ordering::Release);
        // Finish the already queued native open so its cancellation guard can
        // remove it even after this old view has gone away.
        if let Some(opening) = self.opening_login.take() {
            opening.detach();
        }
        if let Some((handle, _)) = self.login_window.take() {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
        // Cancel attachment confirmation and other temporary window-bound UI.
        window.close_all_dialogs(cx);
        self.pending_photo = None;
        let _ = self.tx.try_send(Command::FlushDrafts);
        Retained {
            connection: Some(Connection {
                commands: self.tx.clone(),
                updates: self.rx.take().expect("visible session owns connection"),
                drafts: self.draft_mailbox.clone(),
            }),
            snapshot: std::mem::take(&mut self.view),
            selection: std::mem::replace(&mut self.selection, Selection::None),
            submission: std::mem::replace(&mut self.submission, Submission::Idle),
            drafts: std::mem::take(&mut self.drafts),
            replies: std::mem::take(&mut self.replies),
            immediate: std::mem::take(&mut self.immediate),
            cleared: std::mem::take(&mut self.cleared_drafts),
            positions: std::mem::take(&mut self.reading_positions),
            sidebar_collapsed: self.sidebar_collapsed,
            sidebar_width: self.sidebar_width,
            notice: self.notice.take(),
            pending_save: self.pending_save.take(),
            confirmed_save: self.confirmed_save.take(),
        }
    }
}

fn can_keep_running(preference: crate::settings::Closing, tray_available: bool) -> bool {
    preference == crate::settings::Closing::KeepRunning && tray_available
}

fn tray_available(cx: &App) -> bool {
    #[cfg(target_os = "linux")]
    {
        crate::tray::usable(cx)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = cx;
        false
    }
}

pub(super) fn init(mut updates: tokio::sync::watch::Receiver<()>, cx: &mut App) {
    // GPUI otherwise quits automatically after the last native window closes,
    // even when our own close observer retains the hidden session.
    cx.set_quit_mode(QuitMode::Explicit);
    cx.set_global(Windows::default());
    cx.bind_keys([
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-w"
            } else {
                "ctrl-w"
            },
            CloseWindow,
            None,
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-q"
            } else {
                "ctrl-q"
            },
            Quit,
            None,
        ),
    ]);
    cx.on_action(|_: &Quit, cx| cx.quit());
    cx.on_action(|_: &CloseWindow, cx| close_active(cx));
    cx.on_window_closed(|cx, closed| {
        cx.update_global::<Windows, _>(|windows, _| {
            if windows
                .main
                .as_ref()
                .is_some_and(|(handle, _)| handle.window_id() == closed)
            {
                windows.main = None;
            }
        });
        let state = cx.global::<Windows>();
        if cx.windows().is_empty() && state.hidden.is_none() && !state.opening {
            cx.quit();
        }
    })
    .detach();
    cx.spawn(async move |cx| {
        loop {
            updates.borrow_and_update();
            cx.update(tick);
            if updates.changed().await.is_err() {
                cx.update(tick);
                break;
            }
        }
    })
    .detach();
}

pub(crate) fn wake(cx: &mut App) {
    if cx.try_global::<Windows>().is_some() {
        tick(cx);
    }
}

fn tick(cx: &mut App) {
    #[cfg(target_os = "linux")]
    {
        let requests = crate::tray::requests(cx);
        if requests
            .iter()
            .any(|request| matches!(request, crate::tray::Request::Quit))
        {
            cx.quit();
            return;
        }
        if requests
            .iter()
            .any(|request| matches!(request, crate::tray::Request::Open))
        {
            open(cx);
        }
    }
    let snapshot = cx.update_global::<Windows, _>(|windows, _| {
        windows.hidden.as_mut().map(|hidden| {
            hidden.drain();
            hidden.snapshot.clone()
        })
    });
    if let Some(snapshot) = &snapshot {
        crate::notifications::update(snapshot, None, cx);
    }
    #[cfg(target_os = "linux")]
    if let Some(snapshot) = snapshot
        && let Some(unread) = cx.try_global::<crate::tray::Unread>()
    {
        unread.update(&snapshot.chats);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = snapshot;
    // The host can disappear after a successful close. Restore a visible path
    // rather than leave an unreachable process running indefinitely.
    if cx.global::<Windows>().hidden.is_some() && !tray_available(cx) {
        open(cx);
    }
    retry_target(cx);
}

pub(super) fn attach(view: &Entity<ChatWindow>, window: &mut Window, cx: &mut App) {
    log::debug!("Main window attached");
    let weak = view.downgrade();
    cx.update_global::<Windows, _>(|windows, _| {
        windows.main = Some((window.window_handle(), weak.clone()));
        windows.opening = false;
    });
    window.on_window_should_close(cx, move |window, cx| {
        weak.update(cx, |view, cx| request_close(view, window, cx))
            .unwrap_or(true)
    });
    if let Some(pending) = cx.global::<Windows>().pending.clone() {
        let result = if pending.started.elapsed() >= Duration::from_secs(10) {
            TargetResult::Invalid
        } else {
            view.update(cx, |view, cx| {
                select_target(view, &pending.target, window, cx)
            })
        };
        if !matches!(result, TargetResult::Busy) {
            cx.update_global::<Windows, _>(|windows, _| windows.pending = None);
        }
    }
}

fn target_exists(snapshot: &Snapshot, target: &crate::notifications::Target) -> bool {
    snapshot
        .account
        .as_ref()
        .is_some_and(|account| account.id == target.account && account.authenticated)
        && snapshot.chats.iter().any(|chat| chat.id == target.thread)
}

fn select_target(
    view: &mut ChatWindow,
    target: &crate::notifications::Target,
    window: &mut Window,
    cx: &mut Context<ChatWindow>,
) -> TargetResult {
    if !target_exists(&view.view, target) {
        return TargetResult::Invalid;
    }
    view.select(target.thread.clone(), window, cx);
    if matches!(&view.selection, Selection::Chat(thread) if thread == &target.thread) {
        view.input.read(cx).focus_handle(cx).focus(window, cx);
        TargetResult::Accepted
    } else {
        TargetResult::Busy
    }
}

pub(super) fn retry_target(cx: &mut App) {
    apply_pending_target(false, cx);
}

fn apply_pending_target(activate: bool, cx: &mut App) {
    let Some(pending) = cx.global::<Windows>().pending.clone() else {
        return;
    };
    if pending.started.elapsed() >= Duration::from_secs(10) {
        cx.update_global::<Windows, _>(|windows, _| windows.pending = None);
        return;
    }
    if let Some((handle, view)) = cx.global::<Windows>().main.clone() {
        let result = handle.update(cx, |_, window, cx| {
            if activate {
                window.activate_window();
            }
            view.update(cx, |view, cx| {
                select_target(view, &pending.target, window, cx)
            })
        });
        if matches!(
            result,
            Ok(Ok(TargetResult::Accepted | TargetResult::Invalid))
        ) {
            cx.update_global::<Windows, _>(|windows, _| windows.pending = None);
        }
    }
}

/// A notification can name only a known conversation in the current account.
/// The pending target survives asynchronous window recreation, not account changes.
pub(crate) fn open_conversation(target: crate::notifications::Target, cx: &mut App) {
    log::debug!("Notification conversation activation requested");
    let windows = cx.global::<Windows>();
    let valid = windows
        .main
        .as_ref()
        .and_then(|(_, view)| view.upgrade())
        .is_some_and(|view| target_exists(&view.read(cx).view, &target))
        || windows
            .hidden
            .as_ref()
            .is_some_and(|hidden| target_exists(&hidden.snapshot, &target));
    if !valid {
        return;
    }
    cx.update_global::<Windows, _>(|windows, _| {
        windows.pending = Some(PendingTarget {
            target,
            started: std::time::Instant::now(),
        })
    });
    if cx.global::<Windows>().hidden.is_some() {
        open(cx);
        return;
    }
    cx.activate(true);
    apply_pending_target(true, cx);
}

fn request_close(view: &mut ChatWindow, window: &mut Window, cx: &mut Context<ChatWindow>) -> bool {
    crate::settings::reload(cx);
    if can_keep_running(
        crate::settings::Settings::get(cx).closing,
        tray_available(cx),
    ) {
        log::debug!("Closing main window; retaining session in tray");
        let hidden = view.detach(window, cx);
        cx.update_global::<Windows, _>(|windows, _| windows.hidden = Some(hidden));
    } else {
        log::debug!("Closing main window; quitting application");
        cx.quit();
    }
    true
}

fn close_active(cx: &mut App) {
    let Some(active) = cx.active_window() else {
        return;
    };
    close_window(active, cx);
}

fn close_window(active: AnyWindowHandle, cx: &mut App) {
    let main = cx.global::<Windows>().main.clone();
    if let Some((handle, view)) = main
        && handle == active
    {
        let _ = handle.update(cx, |_, window, cx| {
            let close = view
                .update(cx, |view, cx| request_close(view, window, cx))
                .unwrap_or(true);
            if close {
                window.remove_window();
            }
        });
    } else if crate::settings_window::is_settings_window(active, cx) {
        let _ = active.update(cx, |_, window, _| window.remove_window());
    } else {
        // Sign-in and reauthentication use the same quit policy as native close.
        cx.quit();
    }
}

/// Shared activation path for the tray and future launch/notification actions.
pub(crate) fn open(cx: &mut App) {
    log::debug!("Main window activation requested");
    let main = cx.global::<Windows>().main.clone();
    if let Some((handle, _)) = main {
        if handle
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
        {
            cx.activate(true);
            return;
        }
    }
    let should_open = cx.update_global::<Windows, _>(|windows, _| {
        if windows.opening || windows.hidden.is_none() {
            false
        } else {
            windows.opening = true;
            true
        }
    });
    if !should_open {
        // Before login, activating the app should still find its sign-in window.
        if let Some(window) = cx.windows().first().copied() {
            let _ = window.update(cx, |_, window, _| window.activate_window());
            cx.activate(true);
        }
        return;
    }
    let opening = super::window::reopen_conversations(cx);
    cx.spawn(async move |cx| {
        if let Err(error) = opening.await {
            cx.update(|cx| {
                cx.update_global::<Windows, _>(|windows, _| {
                    windows.opening = false;
                    if let Some(hidden) = &mut windows.hidden {
                        hidden.notice = Some(error.to_string());
                    }
                });
                if !tray_available(cx) {
                    cx.quit();
                }
            });
        }
    })
    .detach();
}

pub(super) fn take_hidden(cx: &mut App) -> Retained {
    cx.update_global::<Windows, _>(|windows, _| {
        windows.hidden.take().expect("reopen owns hidden session")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[::core::prelude::v1::test]
    fn notification_activation_requires_a_known_chat_in_the_authenticated_account() {
        let mut snapshot = Snapshot::default();
        snapshot.account = Some(
            serde_json::from_value(
                serde_json::json!({"id":"account","authenticated":true,"connection":"online"}),
            )
            .unwrap(),
        );
        snapshot.chats = vec![serde_json::from_value(serde_json::json!({"id":"chat"})).unwrap()];
        let mut target = crate::notifications::Target {
            account: "account".into(),
            thread: "chat".into(),
        };
        assert!(target_exists(&snapshot, &target));
        target.account = "old-account".into();
        assert!(!target_exists(&snapshot, &target));
        target.account = "account".into();
        target.thread = "missing-chat".into();
        assert!(!target_exists(&snapshot, &target));
        target.thread = "chat".into();
        snapshot.account.as_mut().unwrap().authenticated = false;
        assert!(!target_exists(&snapshot, &target));
    }

    fn hidden() -> (
        Retained,
        whochats::worker::updates::Sender,
        std::sync::mpsc::Receiver<Command>,
    ) {
        let (updates, receiver) = whochats::worker::updates::channel(8);
        let (commands, requests) = std::sync::mpsc::sync_channel(8);
        let mut snapshot = Snapshot::default();
        snapshot.selected = Some("chat".into());
        (
            Retained {
                connection: Some(Connection {
                    commands,
                    updates: receiver,
                    drafts: Default::default(),
                }),
                snapshot,
                selection: Selection::Chat("chat".into()),
                submission: Submission::Idle,
                drafts: HashMap::from([("chat".into(), "latest edit".into())]),
                replies: HashMap::new(),
                immediate: Vec::new(),
                cleared: HashSet::new(),
                positions: VecDeque::new(),
                sidebar_collapsed: false,
                sidebar_width: px(288.),
                notice: None,
                pending_save: None,
                confirmed_save: None,
            },
            updates,
            requests,
        )
    }

    #[::core::prelude::v1::test]
    fn hidden_confirmed_save_waits_for_worker_ack_without_reopening_picker() {
        use whochats::stickers::{
            ImageKey, ImageTarget,
            save::{Original, Phase, Save},
        };
        let (mut hidden, updates, requests) = hidden();
        let artifact = std::sync::Arc::new(Original {
            file: tempfile::NamedTempFile::new().unwrap(),
            filename: "photo.jpg".into(),
        });
        hidden.snapshot.media_save = Some(Save {
            id: "save".into(),
            key: ImageKey {
                account: "account".into(),
                target: ImageTarget::Photo {
                    message: "message".into(),
                    expanded: true,
                },
                animated: false,
            },
            thread: "chat".into(),
            phase: Phase::Choosing(artifact),
        });
        hidden.confirmed_save = Some("save".into());
        hidden.pending_save = Some(Command::SaveTo {
            id: "save".into(),
            path: "/tmp/received.jpg".into(),
        });
        hidden.drain();
        assert!(hidden.pending_save.is_none());
        assert!(matches!(
            requests.try_recv().unwrap(),
            Command::SaveTo { .. }
        ));
        // Handoff may precede the worker's next snapshot. Retain the marker
        // after the command leaves the mailbox, so reopen still skips a picker.
        assert!(media_save::awaiting_ack(
            &mut hidden.confirmed_save,
            hidden.snapshot.media_save.as_ref()
        ));
        let mut next = hidden.snapshot.clone();
        next.media_save.as_mut().unwrap().phase = Phase::Saving;
        updates.try_send(next).unwrap();
        hidden.drain();
        assert!(hidden.confirmed_save.is_none());
    }

    #[::core::prelude::v1::test]
    fn closing_requires_both_the_preference_and_a_usable_reopen_path() {
        use crate::settings::Closing;
        assert!(can_keep_running(Closing::KeepRunning, true));
        assert!(!can_keep_running(Closing::KeepRunning, false));
        assert!(!can_keep_running(Closing::Quit, true));
        assert!(!can_keep_running(Closing::Quit, false));
    }

    #[::core::prelude::v1::test]
    fn hidden_session_drains_the_same_connection_without_replacing_latest_ui_edits() {
        let (mut hidden, updates, requests) = hidden();
        let connection = hidden.connection.as_ref().unwrap();
        connection
            .drafts
            .push(whochats::drafts::Update::Text {
                thread: "chat".into(),
                text: "latest edit".into(),
            })
            .unwrap();
        connection.commands.try_send(Command::FlushDrafts).unwrap();
        assert!(matches!(requests.try_recv().unwrap(), Command::FlushDrafts));
        let mut state = whochats::state::ClientState::default();
        connection.drafts.drain_into(&mut state).unwrap();
        assert_eq!(state.drafts["chat"], "latest edit");
        for index in 0..8 {
            let mut snapshot = Snapshot::default();
            snapshot.selected = Some("chat".into());
            snapshot
                .local
                .drafts
                .insert("chat".into(), format!("stale {index}"));
            snapshot.error = Some(index.to_string());
            updates.try_send(snapshot).unwrap();
        }
        hidden.drain();
        assert_eq!(hidden.snapshot.error.as_deref(), Some("7"));
        assert_eq!(hidden.drafts["chat"], "latest edit");
        // Handoff transfers the original receiver, not a resubscription or worker.
        let returned = hidden.connection.take().unwrap();
        updates.try_send(Snapshot::default()).unwrap();
        assert!(returned.updates.try_recv().is_ok());
        returned.commands.try_send(Command::FlushDrafts).unwrap();
        assert!(matches!(requests.try_recv().unwrap(), Command::FlushDrafts));
    }

    #[::core::prelude::v1::test]
    fn hidden_acceptance_keeps_newer_drafts_and_reconciles_immediate_pending_sends() {
        let (mut hidden, _, _) = hidden();
        let mut send = PendingSend::new(
            "account",
            "chat",
            SendContent::Text {
                text: "older message".into(),
            },
            "key".into(),
        );
        hidden.immediate.push(send.clone());
        hidden.submission = Submission::Sending {
            key: send.key.clone(),
        };
        send.stage = SendStage::Accepted;
        let mut snapshot = Snapshot::default();
        snapshot.selected = Some("chat".into());
        snapshot.local.outbox.push(send.clone());
        hidden.receive(snapshot.clone());
        assert_eq!(hidden.drafts["chat"], "latest edit");
        assert!(hidden.immediate.is_empty());
        assert!(matches!(hidden.submission, Submission::Idle));
        hidden.drafts.insert("chat".into(), "older message".into());
        // Replayed acceptance cannot clear a later edit with identical text.
        hidden.receive(snapshot);
        assert_eq!(hidden.drafts["chat"], "older message");
    }
    #[cfg(target_os = "linux")]
    #[::core::prelude::v1::test]
    #[ignore = "requires a desktop session; uses synthetic snapshots only"]
    fn main_window_reopens_with_one_connection_and_drafts_then_quits_from_the_tray_path() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let completed = Arc::new(AtomicBool::new(false));
        let timed_out = Arc::new(AtomicBool::new(false));
        let done = completed.clone();
        let timeout = timed_out.clone();
        let directory = tempfile::tempdir().unwrap();
        let settings_path = directory.path().join("settings.yaml");
        let (updates, receiver) = whochats::worker::updates::channel(8);
        let (commands, requests) = std::sync::mpsc::sync_channel(8);
        let mailbox = whochats::drafts::Mailbox::default();
        let connection = Connection {
            commands,
            updates: receiver,
            drafts: mailbox.clone(),
        };
        gpui_kit::application()
            .with_assets(crate::assets::Assets)
            .run(move |cx| {
                cx.spawn(async move |cx| {
                    cx.background_executor()
                        .timer(Duration::from_secs(10))
                        .await;
                    timeout.store(true, Ordering::Release);
                    cx.update(|cx| cx.quit());
                })
                .detach();
                let opening = super::super::window::open(connection, cx);
                cx.spawn(async move |cx| {
                    opening.await.unwrap();
                    let available = cx.update(|cx| {
                        cx.set_global(crate::settings::Preferences::for_test(settings_path));
                        crate::tray::install_test_bridge(cx)
                    });
                    let mut snapshot = Snapshot::default();
                    snapshot.account = Some(whochats::model::Account {
                        id: "synthetic".into(),
                        authenticated: true,
                        connection: "online".into(),
                    });
                    snapshot.selected = Some("chat".into());
                    snapshot.chats = serde_json::from_value(serde_json::json!([
                        {"id":"chat"}, {"id":"other-chat"}
                    ])).unwrap();
                    updates.send(snapshot.clone()).unwrap();
                    cx.background_executor()
                        .timer(Duration::from_millis(500))
                        .await;
                    let first = cx.update(|cx| {
                        let (handle, view) = cx.global::<Windows>().main.clone().unwrap();
                        handle
                            .update(cx, |_, window, cx| {
                                view.update(cx, |view, cx| {
                                    view.input.update(cx, |input, cx| {
                                        input.set_value("draft across close", window, cx);
                                        cx.emit(InputEvent::Change);
                                    })
                                })
                                .unwrap();
                            })
                            .unwrap();
                        handle
                    });
                    cx.background_executor()
                        .timer(Duration::from_millis(100))
                        .await;
                    // Exercise the common native-close callback policy in a real window.
                    cx.update(|cx| {
                        let (handle, view) = cx.global::<Windows>().main.clone().unwrap();
                        handle
                            .update(cx, |_, window, cx| {
                                assert!(
                                    view.update(cx, |view, cx| request_close(view, window, cx))
                                        .unwrap()
                                );
                                window.remove_window();
                            })
                            .unwrap();
                    });
                    snapshot
                        .local
                        .drafts
                        .insert("chat".into(), "stale journal".into());
                    snapshot.error = Some("received while hidden".into());
                    updates.send(snapshot.clone()).unwrap();
                    cx.background_executor()
                        .timer(Duration::from_millis(250))
                        .await;
                    cx.update(|cx| {
                        assert!(cx.windows().is_empty());
                        let hidden = cx.global::<Windows>().hidden.as_ref().unwrap();
                        assert_eq!(
                            hidden.snapshot.error.as_deref(),
                            Some("received while hidden")
                        );
                        assert_eq!(hidden.drafts["chat"], "draft across close");
                        let mut state = whochats::state::ClientState::default();
                        mailbox.drain_into(&mut state).unwrap();
                        assert_eq!(state.drafts["chat"], "draft across close");
                        assert!(
                            requests
                                .try_iter()
                                .any(|command| matches!(command, Command::FlushDrafts))
                        );
                        open_conversation(crate::notifications::Target { account: "synthetic".into(), thread: "other-chat".into() }, cx);
                    });
                    cx.background_executor()
                        .timer(Duration::from_millis(350))
                        .await;
                    cx.update(|cx| {
                        let (handle, view) = cx.global::<Windows>().main.clone().unwrap();
                        assert_ne!(handle, first);
                        view.update(cx, |view, cx| {
                            assert_eq!(view.drafts["chat"], "draft across close");
                            assert!(matches!(&view.selection, Selection::Chat(thread) if thread == "other-chat"));
                            assert_eq!(view.input.read(cx).value().as_str(), "");
                            while view.tx.try_send(Command::FlushDrafts).is_ok() {}
                        })
                        .unwrap();
                        open_conversation(crate::notifications::Target { account: "old-account".into(), thread: "chat".into() }, cx);
                        assert!(cx.global::<Windows>().pending.is_none());
                        open_conversation(crate::notifications::Target { account: "synthetic".into(), thread: "chat".into() }, cx);
                        assert!(cx.global::<Windows>().pending.is_some());
                        view.update(cx, |view, _| assert!(matches!(&view.selection, Selection::Chat(thread) if thread == "other-chat"))).unwrap();
                    });
                    assert!(requests.try_iter().count() > 0);
                    cx.background_executor().timer(Duration::from_millis(250)).await;
                    cx.update(|cx| {
                        assert!(cx.global::<Windows>().pending.is_none());
                        let (handle, view) = cx.global::<Windows>().main.clone().unwrap();
                        view.update(cx, |view, cx| {
                            assert!(matches!(&view.selection, Selection::Chat(thread) if thread == "chat"));
                            assert_eq!(view.input.read(cx).value().as_str(), "draft across close");
                        }).unwrap();
                        assert!(requests.try_iter().any(|command| matches!(command, Command::Select(thread) if thread == "chat")));
                        // Exercise the shortcut's route without depending on the
                        // compositor granting this synthetic window activation.
                        close_window(handle, cx);
                    });
                    cx.background_executor()
                        .timer(Duration::from_millis(150))
                        .await;
                    cx.update(|cx| assert!(cx.global::<Windows>().hidden.is_some()));
                    // Losing the host while hidden must recover a visible window.
                    available.store(2, Ordering::Release);
                    cx.background_executor()
                        .timer(Duration::from_millis(350))
                        .await;
                    snapshot.error = Some("same connection after host loss".into());
                    updates.send(snapshot).unwrap();
                    cx.background_executor()
                        .timer(Duration::from_millis(200))
                        .await;
                    cx.update(|cx| {
                        let (_, view) = cx.global::<Windows>().main.clone().unwrap();
                        view.update(cx, |view, _| {
                            assert_eq!(
                                view.view.error.as_deref(),
                                Some("same connection after host loss")
                            )
                        })
                        .unwrap();
                        done.store(true, Ordering::Release);
                        cx.dispatch_action(&Quit);
                    });
                })
                .detach();
            });
        assert!(completed.load(Ordering::Acquire));
        assert!(!timed_out.load(Ordering::Acquire));
    }
}

#[cfg(test)]
pub(super) fn test_main(cx: &App) -> (AnyWindowHandle, Entity<ChatWindow>) {
    let (window, view) = cx
        .global::<Windows>()
        .main
        .as_ref()
        .expect("main window attached");
    (*window, view.upgrade().expect("main view alive"))
}
