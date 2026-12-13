use super::*;
use caseless::Caseless;
use gpui_kit::component::WindowExt;
use whochats::model::Chat;

#[derive(Default)]
pub(super) struct Navigation {
    pub open: bool,
    account: Option<String>,
    highlighted: Option<String>,
    ids: Vec<String>,
    return_focus: Option<FocusHandle>,
}
fn folded(text: &str) -> String {
    text.chars().default_case_fold().collect()
}
fn matches(chat: &Chat, query: &str) -> bool {
    folded(chat.title()).contains(query) || folded(&chat.id).contains(query)
}
fn reconcile(highlight: &mut Option<String>, ids: &[String]) {
    if !ids.iter().any(|id| Some(id) == highlight.as_ref()) {
        *highlight = ids.first().cloned();
    }
}
fn next_unread_id(chats: &[Chat], current: Option<&str>) -> Option<String> {
    let start = chats
        .iter()
        .position(|chat| Some(chat.id.as_str()) == current)
        .map_or(0, |i| i + 1);
    (0..chats.len())
        .map(|offset| &chats[(start + offset) % chats.len()])
        .find(|chat| chat.unread_count > 0 && Some(chat.id.as_str()) != current)
        .map(|chat| chat.id.clone())
}
impl ChatWindow {
    fn switcher_ids(&self, cx: &App) -> Vec<String> {
        let query = folded(self.switcher_input.read(cx).value().trim());
        self.view
            .chats
            .iter()
            .filter(|chat| matches(chat, &query))
            .map(|chat| chat.id.clone())
            .collect()
    }
    pub(super) fn refresh_switcher(&mut self, cx: &App) {
        let ids = self.switcher_ids(cx);
        reconcile(&mut self.navigation.highlighted, &ids);
        self.navigation.ids = ids;
    }
    pub(super) fn reconcile_navigation(
        &mut self,
        snapshot: &Snapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.navigation.open
            && snapshot.account.as_ref().map(|a| &a.id) != self.navigation.account.as_ref()
        {
            self.close_switcher(&CloseSwitcher, window, cx);
        }
    }
    pub(super) fn open_switcher(
        &mut self,
        _: &OpenSwitcher,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.navigation.open {
            self.navigation.open = true;
            self.navigation.account = self.view.account.as_ref().map(|a| a.id.clone());
            self.navigation.return_focus = window.focused(cx);
            self.switcher_input
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.navigation.highlighted = match &self.selection {
                Selection::Chat(id) => Some(id.clone()),
                _ => None,
            };
        }
        self.refresh_switcher(cx);
        self.switcher_input
            .read(cx)
            .focus_handle(cx)
            .focus(window, cx);
        cx.notify();
    }
    fn close_switcher(&mut self, _: &CloseSwitcher, window: &mut Window, cx: &mut Context<Self>) {
        self.navigation.open = false;
        self.navigation
            .return_focus
            .take()
            .unwrap_or_else(|| self.quote_focus.clone())
            .focus(window, cx);
        cx.notify();
    }
    fn move_switcher(&mut self, backwards: bool, cx: &mut Context<Self>) {
        let ids = &self.navigation.ids;
        if let Some(index) = ids
            .iter()
            .position(|id| Some(id) == self.navigation.highlighted.as_ref())
        {
            let index = if backwards {
                (index + ids.len() - 1) % ids.len()
            } else {
                (index + 1) % ids.len()
            };
            self.navigation.highlighted = Some(ids[index].clone());
        }
        cx.notify();
    }
    fn choose_navigation(
        &mut self,
        id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.view.chats.iter().any(|chat| chat.id == id) {
            return false;
        }
        self.select(id.clone(), window, cx);
        let selected = matches!(&self.selection, Selection::Chat(current) if current == &id);
        if !selected {
            window.push_notification(
                "Could not switch: backend is busy or stopped. Try again.",
                cx,
            );
        }
        if selected {
            self.input.read(cx).focus_handle(cx).focus(window, cx);
        }
        cx.notify();
        selected
    }
    fn confirm_switcher(
        &mut self,
        _: &ConfirmSwitcher,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.navigation.open {
            return;
        }
        if self.view.account.as_ref().map(|a| &a.id) != self.navigation.account.as_ref() {
            return;
        }
        if let Some(id) = self.navigation.highlighted.clone() {
            if self.choose_navigation(id, window, cx) {
                self.navigation.open = false;
                self.navigation.return_focus = None;
            }
        }
    }
    pub(super) fn next_unread(
        &mut self,
        _: &NextUnread,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = match &self.selection {
            Selection::Chat(id) => Some(id.as_str()),
            _ => None,
        };
        if let Some(id) = next_unread_id(&self.view.chats, current) {
            if self.choose_navigation(id, window, cx) {
                self.navigation.open = false;
                self.navigation.return_focus = None;
            }
        } else {
            window.push_notification("No other unread conversations.", cx);
        }
    }
    pub(super) fn navigation_controls(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .p_2()
            .child(
                Button::new("switch-conversation")
                    .small()
                    .ghost()
                    .when(self.sidebar_collapsed, |button| {
                        button.icon(gpui_kit::assets::IconName::Search)
                    })
                    .when(!self.sidebar_collapsed, |button| {
                        button.label("Switch · Shortcuts")
                    })
                    .tooltip("Switch conversation and keyboard shortcuts")
                    .accessibility_label("Switch conversation and keyboard shortcuts")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_switcher(&OpenSwitcher, window, cx)
                    })),
            )
            .into_any_element()
    }
    pub(super) fn switcher(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let ids = &self.navigation.ids;
        let selected = ids
            .iter()
            .position(|id| Some(id) == self.navigation.highlighted.as_ref())
            .unwrap_or(0);
        let first = selected.saturating_sub(3);
        let modifier = if cfg!(target_os = "macos") {
            "⌘"
        } else {
            "Ctrl"
        };
        div().occlude().absolute().inset_0().p_4().bg(rgba(0x00000088)).flex().items_center().justify_center()
            .child(div().key_context("ConversationSwitcher").w(px(440.)).max_w_full().max_h(relative(0.85)).p_4().rounded_lg().bg(rgb(PANEL)).border_1().border_color(rgb(BORDER)).flex().flex_col().gap_2()
                .on_action(cx.listener(Self::close_switcher))
                .on_action(cx.listener(Self::confirm_switcher))
                .on_action(cx.listener(|this, _: &SwitcherNext, _, cx| this.move_switcher(false, cx)))
                .on_action(cx.listener(|this, _: &SwitcherPrevious, _, cx| this.move_switcher(true, cx)))
                .child(Input::new(&self.switcher_input))
                .child(div().text_xs().text_color(rgb(MUTED)).child(format!("{} / {} conversations · ↑/↓ to navigate", if ids.is_empty() { 0 } else { selected + 1 }, ids.len())))
                .child(div().id("switcher-results").overflow_y_scroll().max_h(px(320.)).children(ids.iter().skip(first).take(7).filter_map(|id| self.view.chats.iter().find(|c| &c.id == id)).map(|chat| {
                    let id = chat.id.clone();
                    div().id(SharedString::from(format!("switch-{}", id))).p_2().rounded_md().cursor_pointer()
                        .when(self.navigation.highlighted.as_ref() == Some(&id), |row| row.bg(rgb(BORDER)))
                        .truncate().child(chat.title().to_owned())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.navigation.highlighted = Some(id.clone());
                            this.confirm_switcher(&ConfirmSwitcher, window, cx);
                        }))
                })))
                .when(ids.is_empty(), |panel| panel.child("No matching conversations"))
                .when(self.notice.is_some(), |panel| panel.child(self.notice.clone().unwrap_or_default()))
                .child(div().text_xs().text_color(rgb(MUTED)).child(format!("{modifier}+K Switch · {modifier}+Shift+N Next unread\n↑/↓ Choose · Enter Open · Esc Cancel\n{modifier}+F Find loaded text (composer) · Enter/Shift+Enter Find next/previous\n{modifier}+V Paste · Esc Close find/quote · {modifier}+W Close window · {modifier}+Q Quit"))))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn chat(id: &str, name: &str, unread: u64) -> Chat {
        serde_json::from_value(
            serde_json::json!({"id": id, "displayName": name, "unreadCount": unread}),
        )
        .unwrap()
    }
    #[::core::prelude::v1::test]
    #[ignore = "requires a desktop session; uses synthetic snapshots only"]
    fn shortcuts_start_without_a_selected_conversation_and_restore_focus() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
            mpsc,
        };
        let completed = Arc::new(AtomicBool::new(false));
        let done = completed.clone();
        let (commands, command_rx) = mpsc::sync_channel(32);
        let (snapshot_tx, updates) = whochats::worker::updates::channel(8);
        let connection = Connection {
            commands,
            updates,
            drafts: Default::default(),
        };
        gpui_kit::application()
            .with_assets(crate::assets::Assets)
            .run(move |cx| {
                let opening = super::super::window::open(connection, cx);
                cx.spawn(async move |cx| {
                    opening.await.unwrap();
                    let mut snapshot = Snapshot::default();
                    snapshot.account = Some(whochats::model::Account {
                        id: "synthetic".into(),
                        authenticated: true,
                        connection: "online".into(),
                    });
                    snapshot.chats = vec![chat("a", "Alpha", 0), chat("b", "Beta", 1)];
                    snapshot_tx.send(snapshot).unwrap();
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                    let (handle, view) = cx.update(|cx| super::super::lifecycle::test_main(cx));
                    while command_rx.try_recv().is_ok() {}
                    handle
                        .update(cx, |_, window, cx| {
                            view.update(cx, |view, cx| {
                                assert!(!matches!(view.selection, Selection::Chat(_)));
                                let original_focus =
                                    window.focused(cx).expect("main window has keyboard focus");
                                assert!(
                                    !window
                                        .bindings_for_action_in(&OpenSwitcher, &original_focus)
                                        .is_empty()
                                );
                                view.open_switcher(&OpenSwitcher, window, cx);
                                assert!(
                                    view.switcher_input
                                        .read(cx)
                                        .focus_handle(cx)
                                        .is_focused(window)
                                );
                                view.close_switcher(&CloseSwitcher, window, cx);
                                assert_eq!(window.focused(cx).as_ref(), Some(&original_focus));
                                view.open_switcher(&OpenSwitcher, window, cx);
                                view.move_switcher(false, cx);
                                view.confirm_switcher(&ConfirmSwitcher, window, cx);
                                assert!(
                                    matches!(&view.selection, Selection::Chat(id) if id == "b")
                                );
                                assert!(!view.navigation.open);
                                assert!(view.input.read(cx).focus_handle(cx).is_focused(window));
                            });
                        })
                        .unwrap();
                    assert!(
                        command_rx
                            .try_iter()
                            .any(|command| matches!(command, Command::Select(id) if id == "b"))
                    );
                    cx.update(|cx| {
                        done.store(true, Ordering::Release);
                        cx.quit();
                    });
                })
                .detach();
            });
        assert!(completed.load(Ordering::Acquire));
    }
    #[::core::prelude::v1::test]
    fn navigation_contexts_preserve_text_input_scope() {
        let global = KeyBindingContextPredicate::parse("ChatWindow > Input").unwrap();
        let modal = KeyBindingContextPredicate::parse("ConversationSwitcher > Input").unwrap();
        for state in [
            "ChatWindow",
            "ChatWindow QuoteNavigation",
            "ChatWindow ConversationFindActive",
        ] {
            let normal = [
                KeyContext::parse(state).unwrap(),
                KeyContext::parse("Composer").unwrap(),
                KeyContext::parse("Input").unwrap(),
            ];
            assert!(global.eval(&normal));
            assert!(!modal.eval(&normal));
        }
        assert!(!global.eval(&[KeyContext::parse("Login Input").unwrap()]));
        assert!(modal.eval(&[
            KeyContext::parse("ChatWindow").unwrap(),
            KeyContext::parse("ConversationSwitcher").unwrap(),
            KeyContext::parse("Input").unwrap()
        ]));
    }
    #[::core::prelude::v1::test]
    fn filter_casefolds_titles_and_ids() {
        let room = chat("CONTACT-İ", "Straße 한글", 0);
        assert!(matches(&room, &folded("STRASSE")));
        assert!(matches(&room, &folded("contact")));
        assert!(matches(&room, &folded("한글")));
        assert!(!matches(&room, "unrelated"));
    }
    #[::core::prelude::v1::test]
    fn highlight_survives_reordering_and_recovers_from_removal() {
        let mut selected = Some("b".into());
        reconcile(&mut selected, &["c".into(), "b".into(), "a".into()]);
        assert_eq!(selected.as_deref(), Some("b"));
        reconcile(&mut selected, &["a".into()]);
        assert_eq!(selected.as_deref(), Some("a"));
        reconcile(&mut selected, &[]);
        assert_eq!(selected, None);
    }
    #[::core::prelude::v1::test]
    fn unread_navigation_cycles_in_list_order_excluding_current() {
        let chats = vec![chat("a", "A", 1), chat("b", "B", 0), chat("c", "C", 2)];
        assert_eq!(next_unread_id(&chats, None).as_deref(), Some("a"));
        assert_eq!(next_unread_id(&chats, Some("a")).as_deref(), Some("c"));
        assert_eq!(next_unread_id(&chats, Some("c")).as_deref(), Some("a"));
        assert_eq!(next_unread_id(&chats[..1], Some("a")), None);
        assert_eq!(next_unread_id(&[], None), None);
        assert_eq!(next_unread_id(&chats[1..2], None), None);
    }
}
