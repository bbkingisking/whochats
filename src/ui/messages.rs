use super::*;

impl ChatWindow {
    pub(super) fn message_menu(
        &self,
        message: &Message,
        bubble: AnyElement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = message.id.clone();
        let clicked = id.clone();
        let selected = self.selected_messages.contains(&id);
        let owner = cx.entity().downgrade();
        let account = self.view.account.as_ref().map(|account| account.id.clone());
        let thread = self.view.selected.clone();
        div()
            .id(SharedString::from(format!("message-actions-{id}")))
            .w_full()
            .when(selected, |row| row.bg(rgb(self.colors.selected_message)))
            .on_click(cx.listener(move |this, _, _, cx| {
                if !this.selected_messages.is_empty() {
                    this.toggle_message_selection(&clicked, cx);
                }
            }))
            .child(bubble)
            .context_menu(move |menu, _, cx| {
                let message = owner
                    .update(cx, |this, _| {
                        if this.view.account.as_ref().map(|a| &a.id) != account.as_ref()
                            || this.view.selected != thread
                        {
                            return None;
                        }
                        this.view.messages.iter().find(|m| m.id == id).cloned()
                    })
                    .ok()
                    .flatten();
                let Some(message) = message else {
                    return menu;
                };
                let reply_owner = owner.clone();
                let reply_id = id.clone();
                let mut menu = menu.min_w(px(210.)).item(
                    PopupMenuItem::new("Reply")
                        .icon(gpui_kit::assets::IconName::Reply)
                        .disabled(message.reply_reference().is_none())
                        .on_click(move |_, window, cx| {
                            let _ = reply_owner
                                .update(cx, |this, cx| this.begin_reply(&reply_id, window, cx));
                        }),
                );
                if message.copy_text().is_some() {
                    let copy_owner = owner.clone();
                    let copy_id = id.clone();
                    menu = menu.item(
                        PopupMenuItem::new("Copy Text")
                            .icon(gpui_kit::assets::IconName::Copy)
                            .on_click(move |_, _, cx| {
                                let _ = copy_owner.update(cx, |this, cx| {
                                    if let Some(text) = this
                                        .view
                                        .messages
                                        .iter()
                                        .find(|m| m.id == copy_id)
                                        .and_then(Message::copy_text)
                                    {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            text.to_owned(),
                                        ));
                                    }
                                });
                            }),
                    );
                }
                if message.copy_url().is_some() {
                    let copy_owner = owner.clone();
                    let copy_id = id.clone();
                    menu = menu.item(
                        PopupMenuItem::new("Copy URL")
                            .icon(gpui_kit::assets::IconName::Copy)
                            .on_click(move |_, _, cx| {
                                let _ = copy_owner.update(cx, |this, cx| {
                                    if let Some(url) = this
                                        .view
                                        .messages
                                        .iter()
                                        .find(|m| m.id == copy_id)
                                        .and_then(Message::copy_url)
                                    {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            url.to_owned(),
                                        ));
                                    }
                                });
                            }),
                    );
                }
                let select_owner = owner.clone();
                let select_id = id.clone();
                let selected = owner
                    .update(cx, |this, _| this.selected_messages.contains(&id))
                    .unwrap_or(false);
                menu = menu.item(
                    PopupMenuItem::new(if selected { "Deselect" } else { "Select" })
                        .icon(gpui_kit::assets::IconName::CircleCheck)
                        .on_click(move |_, _, cx| {
                            let _ = select_owner.update(cx, |this, cx| {
                                this.toggle_message_selection(&select_id, cx)
                            });
                        }),
                );
                if let Some(sent) = message.sent_label() {
                    menu = menu.separator().label(sent);
                }
                menu
            })
            .into_any_element()
    }

    fn begin_reply(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(message) = self.view.messages.iter().find(|m| m.id == id) else {
            return;
        };
        let Some(reference) = message.reply_reference() else {
            return;
        };
        let Selection::Chat(thread) = &self.selection else {
            return;
        };
        let thread = thread.clone();
        let draft = whochats::replies::Draft {
            reference,
            sender: if message.direction == "outgoing" {
                "You".into()
            } else {
                message
                    .sender_id
                    .clone()
                    .unwrap_or_else(|| "Message".into())
            },
            preview: message.display_body(),
        };
        if self.command(Command::StageReply {
            thread: thread.clone(),
            draft: Some(draft.clone()),
        }) {
            self.replies.insert(thread.clone(), draft);
            self.stickers.close();
            self.selected_messages.clear();
            self.input.read(cx).focus_handle(cx).focus(window, cx);
        }
        cx.notify();
    }

    pub(super) fn reply_preview(&self, cx: &mut Context<Self>) -> AnyElement {
        let Selection::Chat(thread) = &self.selection else {
            return div().into_any_element();
        };
        let Some(draft) = self.replies.get(thread) else {
            return div().into_any_element();
        };
        let thread = thread.clone();
        div()
            .px_6()
            .py_3()
            .flex()
            .items_center()
            .gap_3()
            .child(div().flex_1().min_w_0().child(quote_block(
                &format!("Replying to {}", draft.sender),
                &draft.preview,
                self.colors.accent,
            )))
            .child(
                Button::new("cancel-reply")
                    .icon(gpui_kit::assets::IconName::X)
                    .ghost()
                    .tooltip("Cancel reply")
                    .accessibility_label("Cancel reply")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.command(Command::StageReply {
                            thread: thread.clone(),
                            draft: None,
                        }) {
                            this.replies.remove(&thread);
                        }
                        cx.notify();
                    })),
            )
            .into_any_element()
    }

    fn toggle_message_selection(&mut self, id: &str, cx: &mut Context<Self>) {
        if !self.selected_messages.remove(id) {
            self.selected_messages.insert(id.to_owned());
        }
        cx.notify();
    }

    fn selected_text(&self) -> String {
        self.view
            .messages
            .iter()
            .filter(|m| self.selected_messages.contains(&m.id))
            .filter_map(Message::copy_text)
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub(super) fn selection_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.selected_messages.is_empty() {
            return div().into_any_element();
        }
        let text = self.selected_text();
        Toolbar::new("message-selection")
            .px_6()
            .py_2()
            .border_b_1()
            .border_color(rgb(BORDER))
            .flex()
            .items_center()
            .gap_3()
            .content(
                div()
                    .flex_1()
                    .text_sm()
                    .child(format!("{} selected", self.selected_messages.len())),
            )
            .child(
                Button::new("copy-selection")
                    .icon(gpui_kit::assets::IconName::Copy)
                    .label("Copy Text")
                    .ghost()
                    .disabled(text.is_empty())
                    .on_click(cx.listener(|this, _, _, cx| {
                        let text = this.selected_text();
                        if !text.is_empty() {
                            cx.write_to_clipboard(ClipboardItem::new_string(text));
                        }
                    })),
            )
            .child(
                Button::new("clear-selection")
                    .icon(gpui_kit::assets::IconName::X)
                    .ghost()
                    .tooltip("Clear selection")
                    .accessibility_label("Clear selection")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.selected_messages.clear();
                        cx.notify();
                    })),
            )
            .into_any_element()
    }
}
