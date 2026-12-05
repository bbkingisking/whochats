use super::*;
use gpui_kit::component::WindowExt;
use whochats::stickers::{ImageLoad, ImageTarget};

impl ChatWindow {
    pub(super) fn link_message(&self, message: &Message) -> AnyElement {
        let thumbnail = self
            .image_key(ImageTarget::LinkThumbnail(message.id.clone()), false)
            .and_then(|key| {
                self.request_sticker_image(&key);
                self.stickers.rendered.get(&key).cloned()
            });
        message_row_with_thumbnail(message, self.colors, self.message_font_weight, thumbnail)
    }

    pub(super) fn photo_message(&self, message: &Message, cx: &mut Context<Self>) -> AnyElement {
        let Some(key) = self.image_key(
            ImageTarget::Photo {
                message: message.id.clone(),
                expanded: false,
            },
            false,
        ) else {
            return message_row(message, self.colors, self.message_font_weight);
        };
        self.request_sticker_image(&key);
        let failed = matches!(
            self.view.sticker_images.get(&key),
            Some(ImageLoad::Failed(_))
        );
        let mut content = div().flex().flex_col().gap_2();
        if let Some(image) = self.stickers.rendered.get(&key) {
            let dimensions = match self.view.sticker_images.get(&key) {
                Some(ImageLoad::Ready(p)) => p.frames[0].buffer().dimensions(),
                _ => (240, 180),
            };
            let scale = (280. / dimensions.0 as f32)
                .min(220. / dimensions.1 as f32)
                .min(1.);
            let message_id = message.id.clone();
            content = content.child(
                div()
                    .id(SharedString::from(format!("photo-{}", message.id)))
                    .cursor_pointer()
                    .rounded(px(18.))
                    .overflow_hidden()
                    .child(
                        img(image.clone())
                            .w(px(dimensions.0 as f32 * scale))
                            .h(px(dimensions.1 as f32 * scale))
                            .object_fit(ObjectFit::Contain),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if !this.selected_messages.is_empty() {
                            return;
                        }
                        if let Some(key) = this.image_key(
                            ImageTarget::Photo {
                                message: message_id.clone(),
                                expanded: true,
                            },
                            false,
                        ) {
                            this.pending_photo = Some(key.clone());
                            this.command(Command::StickerImage(key));
                            this.finish_photo(window, cx);
                            cx.notify();
                        }
                    })),
            );
        } else {
            content = content.child(
                div()
                    .w(px(240.))
                    .h(px(160.))
                    .rounded(px(18.))
                    .bg(rgb(0x252222))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_sm()
                    .text_color(rgb(MUTED))
                    .child(if failed {
                        "Photo unavailable"
                    } else {
                        "Loading photo…"
                    }),
            );
        }
        if failed {
            content = content.child(
                button(
                    SharedString::from(format!("retry-photo-{}", message.id)),
                    "Retry photo",
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.command(Command::StickerImage(key.clone()));
                    cx.notify();
                })),
            );
        }
        if self.pending_photo.as_ref().is_some_and(
            |k| matches!(&k.target, ImageTarget::Photo {message: id, ..} if id == &message.id),
        ) {
            content = content.child(
                div()
                    .text_xs()
                    .text_color(rgb(MUTED))
                    .child("Opening photo…"),
            );
        }
        message_shell(message, content)
    }

    pub(super) fn finish_photo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = self.pending_photo.clone() else {
            return;
        };
        if self
            .view
            .account
            .as_ref()
            .is_none_or(|a| a.id != key.account)
        {
            self.pending_photo = None;
            return;
        }
        match self.view.sticker_images.get(&key) {
            Some(ImageLoad::Ready(pixels)) => {
                let image = std::sync::Arc::new(RenderImage::new(pixels.frames.clone()));
                self.pending_photo = None;
                window.open_dialog(cx, move |dialog, window, _| {
                    let bounds = window.bounds().size;
                    dialog
                        .title("Photo")
                        .width((f32::from(bounds.width) - 48.).clamp(240., 1100.))
                        .child(
                            img(image.clone())
                                .w_full()
                                .h(px((f32::from(bounds.height) - 180.).clamp(150., 850.)))
                                .object_fit(ObjectFit::Contain),
                        )
                });
            }
            Some(ImageLoad::Failed(error)) => {
                self.notice = Some(format!("Could not open photo: {error}"));
                self.pending_photo = None;
            }
            _ => {}
        }
    }
}

impl ChatWindow {
    pub(super) fn choose_photo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Selection::Chat(thread) = &self.selection else {
            return;
        };
        let Some(account) = self.view.account.as_ref() else {
            return;
        };
        let account = account.id.clone();
        let thread = thread.clone();
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose a photo".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = picker.await;
            let _ = this.update_in(cx, |this, window, cx| {
                let path = match result {
                    Ok(Ok(Some(paths))) if paths.len() == 1 => paths[0].clone(),
                    Ok(Ok(_)) => return,
                    Ok(Err(error)) => {
                        this.notice = Some(format!("Could not choose photo: {error}"));
                        cx.notify();
                        return;
                    }
                    Err(error) => {
                        this.notice = Some(format!("Could not choose photo: {error}"));
                        cx.notify();
                        return;
                    }
                };
                if this.view.account.as_ref().is_none_or(|a| a.id != account) {
                    return;
                }
                this.confirm_photo(account, thread, path, window, cx);
            });
        })
        .detach();
    }

    pub(super) fn drop_photo(
        &mut self,
        paths: &ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Selection::Chat(thread) = &self.selection else {
            return;
        };
        let Some(account) = self.view.account.as_ref() else {
            return;
        };
        let [path] = paths.paths() else {
            self.notice = Some("Drop one photo at a time".into());
            cx.notify();
            return;
        };
        self.confirm_photo(account.id.clone(), thread.clone(), path.clone(), window, cx);
    }

    fn confirm_photo(
        &mut self,
        account: String,
        thread: String,
        path: std::path::PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let title = self
            .view
            .chats
            .iter()
            .find(|c| c.id == thread)
            .map(|c| c.title().to_owned())
            .unwrap_or_else(|| thread.clone());
        let filename = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let owner = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let owner = owner.clone();
            let account = account.clone();
            let thread = thread.clone();
            let path = path.clone();
            let filename = filename.clone();
            dialog
                .title("Send photo?")
                .child(format!("{filename}\nTo: {title}"))
                .footer(Button::new("confirm-photo").label("Send photo").on_click(
                    move |_, window, cx| {
                        let _ = owner.update(cx, |this, cx| {
                            if this.view.account.as_ref().is_none_or(|a| {
                                a.id != account || !a.authenticated || a.connection != "online"
                            }) {
                                this.notice =
                                    Some("WeChat is disconnected; photo was not sent".into());
                                cx.notify();
                                return;
                            }
                            let key = Uuid::new_v4().to_string();
                            if this.command(Command::SendImage {
                                thread: thread.clone(),
                                path: path.clone(),
                                key: key.clone(),
                            }) {
                                this.show_submission(
                                    PendingSend::new(
                                        &account,
                                        &thread,
                                        SendContent::Image {
                                            source_id: String::new(),
                                            filename: filename.clone(),
                                            local_path: Some(path.clone()),
                                        },
                                        key,
                                    ),
                                    cx,
                                );
                            }
                        });
                        window.close_dialog(cx);
                    },
                ))
        });
    }
}
