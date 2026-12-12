use super::*;
use gpui_kit::component::WindowExt;
use whochats::stickers::{ImageLoad, ImageTarget};

type AttachmentPreview =
    std::rc::Rc<std::cell::RefCell<Option<Result<std::sync::Arc<RenderImage>, String>>>>;

impl ChatWindow {
    pub(super) fn link_message(&self, message: &Message, cx: &Context<Self>) -> AnyElement {
        let thumbnail = self
            .image_key(ImageTarget::LinkThumbnail(message.id.clone()), false)
            .and_then(|key| {
                self.request_sticker_image(&key);
                self.stickers.rendered.get(&key).cloned()
            });
        self.message_row_with_thumbnail(message, self.colors, thumbnail, cx)
    }

    pub(super) fn video_message(&self, message: &Message, cx: &mut Context<Self>) -> AnyElement {
        let Some(key) = self.image_key(ImageTarget::VideoThumbnail(message.id.clone()), false)
        else {
            return self.message_row(message, self.colors, cx);
        };
        self.request_sticker_image(&key);
        let opening = self.view.opening_videos.contains(&key);
        let failed = matches!(
            self.view.sticker_images.get(&key),
            Some(ImageLoad::Failed(_))
        );
        let image = self.stickers.rendered.get(&key).cloned();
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
            .bg(rgb(PANEL))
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
        self.message_shell(message, content)
    }

    pub(super) fn photo_message(&self, message: &Message, cx: &mut Context<Self>) -> AnyElement {
        let Some(key) = self.image_key(
            ImageTarget::Photo {
                message: message.id.clone(),
                expanded: false,
            },
            false,
        ) else {
            return self.message_row(message, self.colors, cx);
        };
        self.request_sticker_image(&key);
        let failed = matches!(
            self.view.sticker_images.get(&key),
            Some(ImageLoad::Failed(_))
        );
        let image = self.stickers.rendered.get(&key).cloned();
        let dimensions = match self.view.sticker_images.get(&key) {
            Some(ImageLoad::Ready(p)) => p.frames[0].buffer().dimensions(),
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
        self.message_shell(message, content)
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
    pub(super) fn choose_attachment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
                        this.confirm_photo(account, thread, path, window, cx)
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
        let preview = self.attachment_preview(&path, true, window, cx);
        window.open_dialog(cx, move |dialog, _, _| {
            let original = original.clone();
            let toggle = original.clone();
            let owner = owner.clone();
            let account = account.clone();
            let thread = thread.clone();
            let path = path.clone();
            let filename = filename.clone();
            let ready = matches!(preview.borrow().as_ref(), Some(Ok(_)));
            let thumbnail = attachment_thumbnail(&preview);
            dialog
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
                )
                .footer(
                    Button::new("confirm-video")
                        .label("Send")
                        .disabled(!ready)
                        .on_click(move |_, window, cx| {
                            let quality = if original.get() {
                                whochats::model::VideoSendQuality::Original
                            } else {
                                whochats::model::VideoSendQuality::Normal
                            };
                            let _ = owner.update(cx, |this, cx| {
                                if this.view.account.as_ref().is_none_or(|a| {
                                    a.id != account || !a.authenticated || a.connection != "online"
                                }) {
                                    this.notice =
                                        Some("WeChat is disconnected; video was not sent".into());
                                    cx.notify();
                                    return;
                                }
                                let key = Uuid::new_v4().to_string();
                                let created_at = Some(jiff::Timestamp::now().to_string());
                                if this.command(Command::SendVideo {
                                    quality,
                                    thread: thread.clone(),
                                    path: path.clone(),
                                    key: key.clone(),
                                    created_at: created_at.clone(),
                                }) {
                                    this.show_submission(
                                        PendingSend::new(
                                            &account,
                                            &thread,
                                            SendContent::Video {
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
                                }
                            });
                            window.close_dialog(cx);
                        }),
                )
        });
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
        let preview = self.attachment_preview(&path, false, window, cx);
        window.open_dialog(cx, move |dialog, _, _| {
            let owner = owner.clone();
            let account = account.clone();
            let thread = thread.clone();
            let path = path.clone();
            let filename = filename.clone();
            let thumbnail = attachment_thumbnail(&preview);
            let ready = matches!(preview.borrow().as_ref(), Some(Ok(_)));
            dialog
                .title("Send photo?")
                .child(thumbnail)
                .child(format!("{filename}\nTo: {title}"))
                .footer(
                    Button::new("confirm-photo")
                        .label("Send photo")
                        .disabled(!ready)
                        .on_click(move |_, window, cx| {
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
                                let created_at = Some(jiff::Timestamp::now().to_string());
                                if this.command(Command::SendImage {
                                    thread: thread.clone(),
                                    path: path.clone(),
                                    key: key.clone(),
                                    created_at: created_at.clone(),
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
                                        )
                                        .with_created_at(created_at),
                                        cx,
                                    );
                                }
                            });
                            window.close_dialog(cx);
                        }),
                )
        });
    }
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
            .text_color(rgb(0xc4746e))
            .child(error.clone())
            .into_any_element(),
        None => div()
            .h(px(240.))
            .flex()
            .items_center()
            .justify_center()
            .text_color(rgb(MUTED))
            .child("Preparing preview…")
            .into_any_element(),
    }
}
