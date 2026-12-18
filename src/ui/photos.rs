use super::*;
use gpui_kit::component::WindowExt;
use whochats::stickers::{ImageLoad, ImageTarget};

type AttachmentPreview =
    std::rc::Rc<std::cell::RefCell<Option<Result<std::sync::Arc<RenderImage>, String>>>>;

impl ChatWindow {
    fn attachment_blocked(&self, thread: &str) -> Option<&'static str> {
        if self.view.selected.as_deref() != Some(thread) {
            Some("Wait for the conversation to finish loading before attaching")
        } else {
            None
        }
    }
    pub(super) fn paste_image(
        &mut self,
        _: &PasteImage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let image = cx.read_from_clipboard().and_then(clipboard_image_bytes);
        let Some(bytes) = image else {
            cx.propagate();
            return;
        };
        let bytes = match bytes {
            Ok(bytes) => bytes,
            Err(error) => {
                self.notice = Some(error.into());
                cx.notify();
                return;
            }
        };
        let Selection::Chat(thread) = &self.selection else {
            cx.propagate();
            return;
        };
        if let Some(reason) = self.attachment_blocked(thread) {
            self.notice = Some(reason.into());
            cx.notify();
            return;
        }
        let Some(account) = self.view.account.as_ref() else {
            return;
        };
        let account = account.id.clone();
        let thread = thread.clone();
        let task = cx
            .background_executor()
            .spawn(async move { whochats::attachments::StagedImage::from_bytes(&bytes) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.view.account.as_ref().is_none_or(|a| a.id != account) {
                    return;
                }
                match result {
                    Ok(image) => this.confirm_photo(
                        account,
                        thread,
                        image.path().to_owned(),
                        Some(image),
                        window,
                        cx,
                    ),
                    Err(error) => {
                        this.notice = Some(format!("Could not paste photo: {error}"));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }
    pub(super) fn link_message(&self, message: &Message, cx: &Context<Self>) -> AnyElement {
        let thumbnail = self
            .image_key(ImageTarget::LinkThumbnail(message.id.clone()), false)
            .and_then(|key| {
                self.request_sticker_image(&key);
                self.rendered_still(&key)
            });
        self.message_row_with_thumbnail(message, thumbnail, cx)
    }

    pub(super) fn video_message(&self, message: &Message, cx: &mut Context<Self>) -> AnyElement {
        let Some(key) = self.image_key(ImageTarget::VideoThumbnail(message.id.clone()), false)
        else {
            return self.message_row(message, cx);
        };
        self.request_sticker_image(&key);
        let opening = self.view.opening_videos.contains(&key);
        let failed = matches!(
            self.view.sticker_images.get(&key),
            Some(ImageLoad::Failed(_))
        );
        let image = self.rendered_still(&key);
        let status = if failed {
            AttachmentStatus::Failed
        } else if image.is_some() {
            AttachmentStatus::Complete
        } else {
            AttachmentStatus::Processing
        };
        let media = AttachmentMedia::new()
            .size_full()
            .when_some(image, |media, image| {
                media.child(img(image).size_full().object_fit(ObjectFit::Contain))
            })
            .overlay(if opening {
                gpui_kit::component::spinner::Spinner::new()
                    .small()
                    .into_any_element()
            } else {
                gpui_kit::component::Icon::new(gpui_kit::assets::IconName::Play).into_any_element()
            });
        let action_key = key.clone();
        let content = Attachment::new()
            .id(SharedString::from(format!("video-{}", message.id)))
            .axis(Axis::Vertical)
            .w(px(280.))
            .h(px(180.))
            .max_w_full()
            .bg(colors().panel)
            .status(status)
            .tooltip(if opening {
                "Opening video…"
            } else {
                "Open in external player"
            })
            .media(media)
            .on_click(cx.listener(move |this, _, _, cx| {
                if !this.selected_messages.is_empty()
                    || this.view.opening_videos.contains(&action_key)
                {
                    return;
                }
                this.command(Command::OpenVideo(action_key.clone()));
                cx.notify();
            }))
            .on_retry(cx.listener(move |this, _, _, cx| {
                this.command(Command::StickerImage(key.clone()));
                cx.notify();
            }));
        self.message_shell(message, cx, content)
    }

    pub(super) fn photo_message(&self, message: &Message, cx: &mut Context<Self>) -> AnyElement {
        let Some(key) = self.image_key(
            ImageTarget::Photo {
                message: message.id.clone(),
                expanded: false,
            },
            false,
        ) else {
            return self.message_row(message, cx);
        };
        self.request_sticker_image(&key);
        let failed = matches!(
            self.view.sticker_images.get(&key),
            Some(ImageLoad::Failed(_))
        );
        let image = self.rendered_still(&key);
        let dimensions = match self.view.sticker_images.get(&key) {
            Some(ImageLoad::Ready(p)) => p.dimensions(),
            _ => (240, 160),
        };
        let scale = (280. / dimensions.0 as f32)
            .min(220. / dimensions.1 as f32)
            .min(1.);
        let opening = self.pending_photo.as_ref().is_some_and(
            |k| matches!(&k.target, ImageTarget::Photo {message: id, ..} if id == &message.id),
        );
        let status = if failed {
            AttachmentStatus::Failed
        } else if image.is_some() {
            AttachmentStatus::Complete
        } else {
            AttachmentStatus::Processing
        };
        let available = image.is_some();
        let message_id = message.id.clone();
        let content = Attachment::new()
            .id(SharedString::from(format!("photo-{}", message.id)))
            .axis(Axis::Vertical)
            .w(px(dimensions.0 as f32 * scale))
            .h(px(dimensions.1 as f32 * scale))
            .max_w_full()
            .status(status)
            .tooltip(if opening {
                "Opening photo…"
            } else {
                "Open photo"
            })
            .media(
                AttachmentMedia::new()
                    .size_full()
                    .when_some(image, |media, image| media.src(image))
                    .when(opening, |media| {
                        media.overlay(gpui_kit::component::spinner::Spinner::new().small())
                    }),
            )
            .when(available, |content| {
                content.on_click(cx.listener(move |this, _, window, cx| {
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
                }))
            })
            .on_retry(cx.listener(move |this, _, _, cx| {
                this.command(Command::StickerImage(key.clone()));
                cx.notify();
            }));
        self.message_shell(message, cx, content)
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
            Some(ImageLoad::Ready(_)) => {
                let Some(image) = self.rendered_still(&key) else {
                    return;
                };
                self.pending_photo = None;
                let owner = cx.entity().downgrade();
                let save_key = key.clone();
                let save_thread = self.view.selected.clone();
                window.open_dialog(cx, move |dialog, window, _| {
                    let bounds = window.bounds().size;
                    dialog
                        .title("Photo")
                        .footer({
                            let owner = owner.clone();
                            let key = save_key.clone();
                            let thread = save_thread.clone();
                            Button::new("save-photo").label("Save As…").on_click(
                                move |_, window, cx| {
                                    let _ = owner.update(cx, |this, cx| {
                                        if this
                                            .view
                                            .account
                                            .as_ref()
                                            .is_some_and(|a| a.id == key.account)
                                            && this.view.selected == thread
                                            && let ImageTarget::Photo { message, .. } = &key.target
                                        {
                                            this.save_media(message, cx);
                                        }
                                    });
                                    window.close_dialog(cx);
                                },
                            )
                        })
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
    pub(super) fn choose_attachment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Selection::Chat(thread) = &self.selection else {
            return;
        };
        if let Some(reason) = self.attachment_blocked(thread) {
            self.notice = Some(reason.into());
            cx.notify();
            return;
        }
        let Some(account) = self.view.account.as_ref() else {
            return;
        };
        let account = account.id.clone();
        let thread = thread.clone();
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose an image or video".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = picker.await;
            let _ = this.update_in(cx, |this, window, cx| {
                let path = match result {
                    Ok(Ok(Some(paths))) if paths.len() == 1 => paths[0].clone(),
                    Ok(Ok(_)) => return,
                    Ok(Err(error)) => {
                        this.notice = Some(format!("Could not choose attachment: {error}"));
                        cx.notify();
                        return;
                    }
                    Err(error) => {
                        this.notice = Some(format!("Could not choose attachment: {error}"));
                        cx.notify();
                        return;
                    }
                };
                if this.view.account.as_ref().is_none_or(|a| a.id != account) {
                    return;
                }
                this.prepare_attachment(account, thread, path, window, cx);
            });
        })
        .detach();
    }

    pub(super) fn drop_attachment(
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
            self.notice = Some("Drop one attachment at a time".into());
            cx.notify();
            return;
        };
        self.prepare_attachment(account.id.clone(), thread.clone(), path.clone(), window, cx);
    }

    fn prepare_attachment(
        &mut self,
        account: String,
        thread: String,
        path: std::path::PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(reason) = self.attachment_blocked(&thread) {
            self.notice = Some(reason.into());
            cx.notify();
            return;
        }
        let input = path.clone();
        let task = cx
            .background_executor()
            .spawn(async move { whochats::attachments::kind(&input) });
        cx.spawn_in(window, async move |this, cx| {
            let kind = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.view.account.as_ref().is_none_or(|a| a.id != account) {
                    return;
                }
                match kind {
                    Ok(whochats::attachments::Kind::Image) => {
                        this.confirm_photo(account, thread, path, None, window, cx)
                    }
                    Ok(whochats::attachments::Kind::Video) => {
                        this.confirm_video(account, thread, path, window, cx)
                    }
                    Err(error) => {
                        this.notice = Some(error.to_string());
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn attachment_preview(
        &self,
        path: &std::path::Path,
        video: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AttachmentPreview {
        let preview = std::rc::Rc::new(std::cell::RefCell::new(None));
        let output = preview.clone();
        let input = path.to_owned();
        let task = cx.background_executor().spawn(async move {
            if video {
                whochats::attachments::video_thumbnail(&input)
            } else {
                whochats::attachments::image_thumbnail(&input)
            }
        });
        cx.spawn_in(window, async move |_, cx| {
            let result = task
                .await
                .map(|frame| std::sync::Arc::new(RenderImage::new(vec![frame])))
                .map_err(|error| error.to_string());
            let _ = cx.update(|window, _| {
                *output.borrow_mut() = Some(result);
                window.refresh();
            });
        })
        .detach();
        preview
    }

    fn confirm_video(
        &mut self,
        account: String,
        thread: String,
        path: std::path::PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let filename = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let owner = cx.entity().downgrade();
        let original = std::rc::Rc::new(std::cell::Cell::new(false));
        let reply = self.replies.get(&thread).cloned();
        let preview = self.attachment_preview(&path, true, window, cx);
        window.open_dialog(cx, move |dialog, _, _| {
            let original = original.clone();
            let toggle = original.clone();
            let owner = owner.clone();
            let account = account.clone();
            let thread = thread.clone();
            let reply = reply.clone();
            let path = path.clone();
            let filename = filename.clone();
            let ready = matches!(preview.borrow().as_ref(), Some(Ok(_)));
            let thumbnail = attachment_thumbnail(&preview);
            let dialog = dialog
                .when_some(reply.as_ref(), |dialog, draft| {
                    dialog.child(quote_block(&draft.sender, &draft.preview))
                })
                .child(
                    div().flex().flex_col().gap_4().child(thumbnail).child(
                        gpui_kit::component::checkbox::Checkbox::new("video-original")
                            .label("Original quality")
                            .checked(original.get())
                            .on_click(move |checked, window, _| {
                                toggle.set(*checked);
                                window.refresh();
                            }),
                    ),
                );
            attachment_confirmation(
                dialog,
                Button::new("confirm-video").label("Send"),
                ready,
                move |cx| {
                    let quality = if original.get() {
                        whochats::model::VideoSendQuality::Original
                    } else {
                        whochats::model::VideoSendQuality::Normal
                    };
                    owner
                        .update(cx, |this, cx| {
                            if this.view.account.as_ref().is_none_or(|a| {
                                a.id != account || !a.authenticated || a.connection != "online"
                            }) {
                                this.notice =
                                    Some("WeChat is disconnected; video was not sent".into());
                                cx.notify();
                                return false;
                            }
                            if this.replies.get(&thread) != reply.as_ref() {
                                this.notice = Some("Reply changed. Attach the video again.".into());
                                cx.notify();
                                return false;
                            }
                            let key = Uuid::new_v4().to_string();
                            let created_at = Some(jiff::Timestamp::now().to_string());
                            if this.command(Command::SendVideo {
                                reply: reply.clone(),
                                quality,
                                thread: thread.clone(),
                                path: path.clone(),
                                key: key.clone(),
                                created_at: created_at.clone(),
                            }) {
                                this.consume_reply(&thread);
                                this.show_submission(
                                    PendingSend::new(
                                        &account,
                                        &thread,
                                        SendContent::Video {
                                            reply: reply.clone(),
                                            quality,
                                            source_id: String::new(),
                                            filename: filename.clone(),
                                            local_path: Some(path.clone()),
                                        },
                                        key,
                                    )
                                    .with_created_at(created_at),
                                    cx,
                                );
                                true
                            } else {
                                false
                            }
                        })
                        .unwrap_or(false)
                },
            )
        });
    }
    fn confirm_photo(
        &mut self,
        account: String,
        thread: String,
        path: std::path::PathBuf,
        staged: Option<whochats::attachments::StagedImage>,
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
        let reply = self.replies.get(&thread).cloned();
        let preview = self.attachment_preview(&path, false, window, cx);
        window.open_dialog(cx, move |dialog, _, _| {
            let staged = staged.clone();
            let owner = owner.clone();
            let account = account.clone();
            let thread = thread.clone();
            let reply = reply.clone();
            let path = path.clone();
            let filename = filename.clone();
            let thumbnail = attachment_thumbnail(&preview);
            let ready = matches!(preview.borrow().as_ref(), Some(Ok(_)));
            let dialog = dialog
                .when_some(reply.as_ref(), |dialog, draft| {
                    dialog.child(quote_block(&draft.sender, &draft.preview))
                })
                .title("Send photo?")
                .child(thumbnail)
                .child(format!("{filename}\nTo: {title}"));
            attachment_confirmation(
                dialog,
                Button::new("confirm-photo").label("Send photo"),
                ready,
                move |cx| {
                    owner
                        .update(cx, |this, cx| {
                            if this.view.account.as_ref().is_none_or(|a| {
                                a.id != account || !a.authenticated || a.connection != "online"
                            }) {
                                this.notice =
                                    Some("WeChat is disconnected; photo was not sent".into());
                                cx.notify();
                                return false;
                            }
                            if this.replies.get(&thread) != reply.as_ref() {
                                this.notice = Some("Reply changed. Attach the photo again.".into());
                                cx.notify();
                                return false;
                            }
                            let key = Uuid::new_v4().to_string();
                            let created_at = Some(jiff::Timestamp::now().to_string());
                            let command = if let Some(image) = &staged {
                                Command::SendClipboardImage {
                                    reply: reply.clone(),
                                    thread: thread.clone(),
                                    image: image.clone(),
                                    key: key.clone(),
                                    created_at: created_at.clone(),
                                }
                            } else {
                                Command::SendImage {
                                    reply: reply.clone(),
                                    thread: thread.clone(),
                                    path: path.clone(),
                                    key: key.clone(),
                                    created_at: created_at.clone(),
                                }
                            };
                            if this.command(command) {
                                this.consume_reply(&thread);
                                this.show_submission(
                                    PendingSend::new(
                                        &account,
                                        &thread,
                                        SendContent::Image {
                                            reply: reply.clone(),
                                            source_id: String::new(),
                                            filename: filename.clone(),
                                            local_path: Some(path.clone()),
                                        },
                                        key,
                                    )
                                    .with_created_at(created_at),
                                    cx,
                                );
                                true
                            } else {
                                false
                            }
                        })
                        .unwrap_or(false)
                },
            )
        });
    }
}

fn attachment_confirmation(
    dialog: gpui_kit::component::dialog::Dialog,
    button: Button,
    ready: bool,
    send: impl Fn(&mut App) -> bool + Clone + 'static,
) -> gpui_kit::component::dialog::Dialog {
    let confirm = move |cx: &mut App| {
        if !ready {
            log::debug!("Ignoring attachment confirmation because preview is unavailable");
            return false;
        }
        let queued = send(cx);
        log::debug!("Attachment confirmed, queued={queued}");
        queued
    };
    let click = confirm.clone();
    dialog
        .on_ok(move |_, _, cx| confirm(cx))
        .on_cancel(|_, _, _| {
            log::debug!("Attachment cancelled");
            true
        })
        .footer(button.disabled(!ready).on_click(move |_, window, cx| {
            if click(cx) {
                window.close_dialog(cx);
            }
        }))
}

fn attachment_thumbnail(preview: &AttachmentPreview) -> AnyElement {
    match preview.borrow().as_ref() {
        Some(Ok(image)) => img(image.clone())
            .w_full()
            .h(px(240.))
            .object_fit(ObjectFit::Contain)
            .into_any_element(),
        Some(Err(error)) => div()
            .text_sm()
            .text_color(colors().error)
            .child(error.clone())
            .into_any_element(),
        None => div()
            .h(px(240.))
            .flex()
            .items_center()
            .justify_center()
            .text_color(colors().muted)
            .child("Preparing preview…")
            .into_any_element(),
    }
}

fn clipboard_image_bytes(item: ClipboardItem) -> Option<Result<Vec<u8>, &'static str>> {
    item.into_entries().find_map(|entry| match entry {
        ClipboardEntry::Image(image) => Some(
            if image.bytes.len() > whochats::attachments::MAX_CLIPBOARD_BYTES {
                Err("Clipboard image exceeds 32 MiB")
            } else {
                Ok(image.bytes)
            },
        ),
        _ => None,
    })
}

#[cfg(test)]
mod clipboard_tests {
    use super::*;

    #[::core::prelude::v1::test]
    fn clipboard_image_detection_leaves_text_to_the_input() {
        let text = ClipboardItem::new_string("ordinary text".into());
        assert_eq!(clipboard_image_bytes(text.clone()), None);
        assert_eq!(text.text().as_deref(), Some("ordinary text"));
        let image = Image::from_bytes(ImageFormat::Png, vec![1, 2, 3]);
        assert_eq!(
            clipboard_image_bytes(ClipboardItem::new_image(&image)),
            Some(Ok(vec![1, 2, 3]))
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;
    use gpui_kit as gpui;
    use gpui_kit::component::Root;
    use std::{cell::Cell, rc::Rc};

    #[gpui::test]
    fn attachment_keyboard_confirmation(cx: &mut TestAppContext) {
        cx.update(|cx| {
            crate::fonts::init(cx).unwrap();
            gpui_kit::init(cx);
            whochats::theme::install(cx);
        });
        for (ready, key, expected) in [(false, "enter", 0), (true, "escape", 0), (true, "enter", 1)]
        {
            let (_, window) = cx.add_window_view(|window, cx| {
                let view = cx.new(|_| EmptyView);
                Root::new(view, window, cx)
            });
            let sends = Rc::new(Cell::new(0));
            let count = sends.clone();
            window.update(|window, cx| {
                window.open_dialog(cx, move |dialog, _, _| {
                    let count = count.clone();
                    attachment_confirmation(
                        dialog,
                        Button::new("send").label("Send"),
                        ready,
                        move |_| {
                            count.set(count.get() + 1);
                            true
                        },
                    )
                });
                window.draw(cx).clear(cx);
            });
            window.simulate_keystrokes(key);
            assert_eq!(sends.get(), expected);
            window.update(|window, cx| assert_eq!(window.has_active_dialog(cx), !ready));
        }
    }
}
