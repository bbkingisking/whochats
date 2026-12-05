use super::*;
use gpui_kit::component::{
    IndexPath,
    list::{ListDelegate, ListItem, ListState},
};
use whochats::model::Chat;

pub(super) struct Chats {
    owner: WeakEntity<ChatWindow>,
    pub(super) account: Option<String>,
    pub(super) items: Vec<Chat>,
    all_items: Vec<Chat>,
    query: String,
}

impl Chats {
    pub(super) fn new(owner: WeakEntity<ChatWindow>) -> Self {
        Self {
            owner,
            account: None,
            items: Vec::new(),
            all_items: Vec::new(),
            query: String::new(),
        }
    }

    fn filter(&mut self) {
        self.items = self
            .all_items
            .iter()
            .filter(|chat| {
                self.query.is_empty()
                    || chat.title().to_lowercase().contains(&self.query)
                    || chat.id.to_lowercase().contains(&self.query)
            })
            .cloned()
            .collect();
    }
}

impl ListDelegate for Chats {
    type Item = ListItem;

    fn perform_search(
        &mut self,
        query: &str,
        _: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Task<()> {
        self.query = query.trim().to_lowercase();
        self.filter();
        cx.notify();
        Task::ready(())
    }

    fn items_count(&self, _: usize, _: &App) -> usize {
        self.items.len()
    }

    fn render_item(
        &mut self,
        index: IndexPath,
        _: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Option<ListItem> {
        let chat = self.items.get(index.row)?;
        self.owner
            .update(cx, |this, cx| this.chat_item(chat, cx))
            .ok()
    }

    fn set_selected_index(
        &mut self,
        _: Option<IndexPath>,
        _: &mut Window,
        _: &mut Context<ListState<Self>>,
    ) {
        // User navigation emits ListEvent; snapshot reconciliation must never open a chat.
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        _: &mut Context<ListState<Self>>,
    ) -> impl IntoElement {
        if self.query.is_empty() {
            empty_state("No conversations", "Your conversations will appear here.")
        } else {
            empty_state("No matches", "Try another name or contact ID.")
        }
    }
}

impl ChatWindow {
    pub(super) fn sync_chat_list(&self, window: &mut Window, cx: &mut Context<Self>) {
        let account = self.view.account.as_ref().map(|account| account.id.clone());
        let selected_id = match &self.selection {
            Selection::Chat(id) => Some(id.as_str()),
            _ => None,
        };
        self.chat_list.update(cx, |list, cx| {
            let delegate = list.delegate_mut();
            delegate.account = account;
            delegate.all_items = self.view.chats.clone();
            delegate.filter();
            let selected = delegate
                .items
                .iter()
                .position(|chat| Some(chat.id.as_str()) == selected_id);
            // Row positions can change after sync; the active conversation is always keyed by ID.
            list.set_selected_index(
                selected.map(|row| IndexPath {
                    row,
                    ..Default::default()
                }),
                window,
                cx,
            );
            cx.notify();
        });
    }

    fn chat_item(
        &self,
        chat: &whochats::model::Chat,
        cx: &mut Context<Self>,
    ) -> gpui_kit::component::list::ListItem {
        let menu_thread = chat.id.clone();
        let owner = cx.entity().downgrade();
        let menu_account = self.view.account.as_ref().map(|account| account.id.clone());
        let list = self.chat_list.clone();
        let selected = matches!(&self.selection,Selection::Chat(current) if current==&chat.id);
        let avatar = self
            .image_key(
                whochats::stickers::ImageTarget::Avatar(chat.id.clone()),
                false,
            )
            .and_then(|key| {
                self.request_sticker_image(&key);
                self.stickers.rendered.get(&key).cloned()
            });
        let content = div()
            .h_full()
            .id(SharedString::from(format!("chat-{}", chat.id)))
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
            .child(
                Avatar::new()
                    .name(chat.title().to_owned())
                    .size(px(38.))
                    .rounded_lg()
                    .when_some(avatar, |avatar, image| avatar.src(image)),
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
                        if Some(&account) != menu_account.as_ref() {
                            return None;
                        }
                        let chat = this.view.chats.iter().find(|chat| chat.id == menu_thread)?;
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
            });
        gpui_kit::component::list::ListItem::new(SharedString::from(format!(
            "conversation-{}",
            chat.id
        )))
        .accessibility_label(chat.title().to_owned())
        .w_full()
        .h(px(72.))
        .p_0()
        .rounded_md()
        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
            list.update(cx, |list, cx| list.focus(window, cx));
        })
        .child(content)
    }
}
