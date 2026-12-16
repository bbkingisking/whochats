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
        let geometry = quote_navigation::RowGeometry::row(&self.row_geometry, id.clone());
        div()
            .id(SharedString::from(format!("message-actions-{id}")))
            .relative()
            .w_full()
            .min_w_0()
            .child(geometry)
            .when(selected, |row| row.bg(colors().selected_message))
            .when(self.quote_navigation.is_highlighted(&id), |row| {
                row.bg(colors().selected_message)
                    .border_l_2()
                    .border_color(colors().accent)
            })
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
                let saving = owner.update(cx, |this, _| this.save_busy()).unwrap_or(true);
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
                if message.recall.is_none() && matches!(message.kind, 3 | 43 | 62) {
                    let save_owner = owner.clone();
                    let save_id = id.clone();
                    let save_account = account.clone();
                    let save_thread = thread.clone();
                    menu = menu.item(PopupMenuItem::new("Save As…").disabled(saving).on_click(
                        move |_, _, cx| {
                            let _ = save_owner.update(cx, |this, cx| {
                                if this.view.account.as_ref().map(|a| &a.id)
                                    == save_account.as_ref()
                                    && this.view.selected == save_thread
                                {
                                    this.save_media(&save_id, cx);
                                }
                            });
                        },
                    ));
                }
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
            .min_w_0()
            .max_w_full()
            .px_6()
            .py_3()
            .flex()
            .items_center()
            .gap_3()
            .child(div().flex_1().min_w_0().child(quote_block(
                &format!("Replying to {}", draft.sender),
                &draft.preview,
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
            .border_color(colors().border)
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

impl ChatWindow {
    pub(super) fn contact_avatar(&self, id: &str, name: &str, edge: f32) -> Avatar {
        let image = self
            .image_key(
                whochats::stickers::ImageTarget::Avatar(id.to_owned()),
                false,
            )
            .and_then(|key| {
                self.request_sticker_image(&key);
                self.rendered_still(&key)
            });
        Avatar::new()
            .name(name.to_owned())
            .size(px(edge))
            .when_some(image, |avatar, image| avatar.src(image))
    }

    fn message_avatar(&self, message: &Message) -> Avatar {
        let Some(id) = incoming_sender(message, self.view.selected.as_deref()) else {
            return Avatar::new().name("Contact").size_8();
        };
        let name = self
            .view
            .chats
            .iter()
            .find(|chat| chat.id == id)
            .map(|chat| chat.title())
            .unwrap_or(id);
        self.contact_avatar(id, name, 32.)
    }

    pub(super) fn message_shell(
        &self,
        message: &Message,
        cx: &Context<Self>,
        content: impl IntoElement,
    ) -> AnyElement {
        if let Some(quote) = message.quote.as_ref().filter(|_| message.recall.is_none()) {
            return self.message_component(
                message,
                div()
                    .min_w_0()
                    .max_w_full()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(self.quoted_preview(message, quote, cx))
                    .child(content),
            );
        }
        self.message_component(message, content)
    }

    fn message_component(&self, message: &Message, content: impl IntoElement) -> AnyElement {
        let outgoing = message.direction == "outgoing";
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
            .when(!outgoing, |row| row.avatar(self.message_avatar(message)))
            .content(
                MessageContent::new().child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap_2()
                        .when(outgoing, |row| row.flex_row_reverse())
                        .child(message_width(content))
                        .child(
                            div()
                                .flex_none()
                                .text_xs()
                                .text_color(colors().muted)
                                .whitespace_nowrap()
                                .invisible()
                                .group_hover(&hover, |time| time.visible())
                                .child(message.time()),
                        ),
                ),
            );
        div()
            .w_full()
            .min_w_0()
            .group(hover)
            .child(row)
            .into_any_element()
    }
    pub(super) fn message_row(&self, message: &Message, cx: &Context<Self>) -> AnyElement {
        self.message_row_with_thumbnail(message, None, cx)
    }
    pub(super) fn message_row_with_thumbnail(
        &self,
        message: &Message,
        thumbnail: Option<std::sync::Arc<RenderImage>>,
        cx: &Context<Self>,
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
                .min_w_0()
                .max_w_full()
                .p_4()
                .rounded(px(14.))
                .bg(if outgoing {
                    colors().outgoing
                } else {
                    colors().incoming
                })
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .min_w_0()
                        .max_w_full()
                        .whitespace_normal()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .child(self.find_text(
                            message,
                            0,
                            link.title.clone().unwrap_or_else(|| "Shared link".into()),
                        )),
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
                tile = tile.child(
                    div()
                        .min_w_0()
                        .max_w_full()
                        .whitespace_normal()
                        .text_sm()
                        .child(self.find_text(message, 1, description.clone())),
                );
            }
            let brand = (message.app_message_type == Some(5))
                .then(|| link.site_brand())
                .flatten();
            if url.is_some() || brand.is_some() {
                let mut footer = div()
                    .min_w_0()
                    .max_w_full()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2();
                if url.is_some() {
                    footer = footer.child(
                        div()
                            .min_w_0()
                            .max_w_full()
                            .whitespace_normal()
                            .text_xs()
                            .text_color(colors().muted)
                            .child("Open in browser ↗"),
                    );
                }
                if let Some((name, icon)) = brand {
                    footer = footer.child(
                        div()
                            .ml_auto()
                            .min_w_0()
                            .max_w_full()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(img(icon).w(px(16.)).h(px(16.)).flex_shrink_0())
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(colors().muted)
                                    .child(name),
                            ),
                    );
                }
                tile = tile.child(footer);
            }
            if let Some(url) = url {
                tile = tile.cursor_pointer().on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    cx.open_url(&url);
                });
            }
            return self.message_shell(message, cx, tile);
        }
        self.message_component(
            message,
            Bubble::new()
                .min_w_0()
                .max_w_full()
                .flex_shrink_1()
                .with_variant(if outgoing {
                    BubbleVariant::Tinted
                } else {
                    BubbleVariant::Secondary
                })
                .content(
                    BubbleContent::new()
                        .bg(if outgoing {
                            colors().outgoing
                        } else {
                            colors().incoming
                        })
                        .text_color(colors().text)
                        .flex()
                        .flex_col()
                        .gap_2()
                        .when_some(
                            message.quote.as_ref().filter(|_| message.recall.is_none()),
                            |bubble, quote| bubble.child(self.quoted_preview(message, quote, cx)),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .max_w_full()
                                .whitespace_normal()
                                .text_sm()
                                .font_weight(FontWeight::MEDIUM)
                                .line_height(px(22.))
                                .child(self.find_text(
                                    message,
                                    0,
                                    if message.recall.is_some() {
                                        "Message recalled".into()
                                    } else {
                                        message.display_body()
                                    },
                                )),
                        ),
                ),
        )
    }
}

fn incoming_sender<'a>(message: &'a Message, thread: Option<&'a str>) -> Option<&'a str> {
    if message.direction == "outgoing" {
        return None;
    }
    message
        .sender_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .or_else(|| {
            // A direct chat identifies its incoming sender; a group identifies only the room.
            thread.filter(|id| !id.ends_with("@chatroom"))
        })
}

#[cfg(test)]
mod tests {
    use super::{Message, incoming_sender};

    fn message(direction: &str, sender: Option<&str>) -> Message {
        serde_json::from_value(serde_json::json!({
            "id": "message", "type": 1, "direction": direction, "senderId": sender
        }))
        .unwrap()
    }

    #[test]
    fn direct_chat_can_supply_a_missing_sender_identity() {
        assert_eq!(
            incoming_sender(&message("incoming", None), Some("peer")),
            Some("peer")
        );
    }

    #[test]
    fn group_avatar_uses_the_speaker_and_never_the_room() {
        assert_eq!(
            incoming_sender(&message("incoming", Some("member")), Some("room@chatroom")),
            Some("member")
        );
        assert_eq!(
            incoming_sender(&message("incoming", None), Some("room@chatroom")),
            None
        );
    }

    #[test]
    fn outgoing_messages_have_no_avatar_identity() {
        assert_eq!(
            incoming_sender(&message("outgoing", Some("me")), Some("peer")),
            None
        );
    }
}
