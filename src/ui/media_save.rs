use super::*;
use whochats::stickers::{
    ImageTarget,
    save::{Phase, Save},
};

// Retain the single confirmed dialog result until the bounded worker queue
// accepts it. The hidden-session pump uses the same mailbox.
pub(super) fn flush(tx: &SyncSender<Command>, pending: &mut Option<Command>) {
    if let Some(command) = pending.take()
        && let Err(std::sync::mpsc::TrySendError::Full(command)) = tx.try_send(command)
    {
        *pending = Some(command);
    }
}

// Confirmation survives the disposable native window until the worker has
// acknowledged the queued write, preventing a second picker on immediate reopen.
pub(super) fn awaiting_ack(confirmed: &mut Option<String>, save: Option<&Save>) -> bool {
    if let Some(id) = confirmed.as_ref() {
        if save.is_some_and(|save| {
            &save.id == id
                && matches!(
                    save.phase,
                    Phase::Preparing | Phase::Ready(_) | Phase::Choosing(_)
                )
        }) {
            return true;
        }
        *confirmed = None;
    }
    false
}

impl ChatWindow {
    pub(super) fn save_busy(&self) -> bool {
        self.pending_save.is_some()
            || self.view.media_save.as_ref().is_some_and(|s| {
                matches!(
                    s.phase,
                    Phase::Preparing | Phase::Ready(_) | Phase::Choosing(_) | Phase::Saving
                )
            })
    }

    pub(super) fn save_media(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.save_busy() {
            self.notice =
                Some("Finish the current Save As before saving another attachment".into());
            cx.notify();
            return;
        }
        let Some(message) = self
            .view
            .messages
            .iter()
            .find(|m| m.id == id && m.recall.is_none())
        else {
            return;
        };
        let target = match message.kind {
            3 => ImageTarget::Photo {
                message: id.to_owned(),
                expanded: true,
            },
            43 | 62 => ImageTarget::VideoThumbnail(id.to_owned()),
            _ => return,
        };
        let Some(key) = self.image_key(target, false) else {
            return;
        };
        let Some(thread) = self.view.selected.clone() else {
            return;
        };
        if !matches!(&self.selection, Selection::Chat(selected) if selected == &thread) {
            return;
        }
        self.command(Command::PrepareSave(Save {
            id: Uuid::new_v4().to_string(),
            key,
            thread,
            phase: Phase::Preparing,
        }));
        cx.notify();
    }

    pub(super) fn finish_save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if awaiting_ack(&mut self.confirmed_save, self.view.media_save.as_ref()) {
            return;
        }
        let Some(save) = self.view.media_save.clone() else {
            self.save_dialog = None;
            return;
        };
        let original = match &save.phase {
            Phase::Ready(original) | Phase::Choosing(original) => original.clone(),
            _ => {
                self.save_dialog = None;
                return;
            }
        };
        if self.pending_save.is_some() || self.save_dialog.as_ref() == Some(&save.id) {
            return;
        }
        if !save.valid(&self.view)
            || !matches!(&self.selection, Selection::Chat(thread) if thread == &save.thread)
        {
            self.pending_save = Some(Command::DismissSave(save.id));
            flush(&self.tx, &mut self.pending_save);
            return;
        }
        if matches!(save.phase, Phase::Ready(_))
            && !self.command(Command::ChoosingSave(save.id.clone()))
        {
            return;
        }
        self.save_dialog = Some(save.id.clone());
        let start = std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let chosen = cx.prompt_for_new_path(&start, Some(&original.filename));
        cx.spawn_in(window, async move |this, cx| {
            let chosen = chosen.await;
            let _ = this.update_in(cx, |this, _, cx| {
                // A native dialog can outlive a conversation, recall or account switch.
                if this
                    .view
                    .media_save
                    .as_ref()
                    .is_none_or(|current| current.id != save.id)
                {
                    return;
                }
                if !save.valid(&this.view)
                    || !matches!(&this.selection, Selection::Chat(thread) if thread == &save.thread)
                {
                    this.pending_save = Some(Command::DismissSave(save.id));
                    flush(&this.tx, &mut this.pending_save);
                    return;
                }
                this.pending_save = Some(match chosen {
                    Ok(Ok(Some(path))) => {
                        this.confirmed_save = Some(save.id.clone());
                        Command::SaveTo { id: save.id, path }
                    }
                    Ok(Err(error)) => Command::SaveFinished {
                        id: save.id,
                        result: Err(format!("Could not open Save As: {error}")),
                    },
                    _ => Command::DismissSave(save.id),
                });
                flush(&this.tx, &mut this.pending_save);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn save_status(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(save) = &self.view.media_save else {
            return div().into_any_element();
        };
        if self
            .view
            .account
            .as_ref()
            .is_none_or(|a| a.id != save.key.account)
        {
            return div().into_any_element();
        }
        let mut row = div()
            .min_w_0()
            .max_w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_3()
            .px_4()
            .py_2()
            .text_sm();
        match &save.phase {
            Phase::Preparing => {
                row = row.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .max_w_full()
                        .truncate()
                        .child("Preparing original media…"),
                );
            }
            Phase::Ready(_) | Phase::Choosing(_) => {
                row = row.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .max_w_full()
                        .truncate()
                        .child("Choose where to save…"),
                );
            }
            Phase::Saving => {
                row = row.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .max_w_full()
                        .truncate()
                        .child("Saving…"),
                );
            }
            Phase::Failed(error) => {
                let id = match &save.key.target {
                    ImageTarget::Photo { message, .. } => message.clone(),
                    ImageTarget::VideoThumbnail(id) => id.clone(),
                    _ => return div().into_any_element(),
                };
                row = row
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .max_w_full()
                            .truncate()
                            .child(format!("Could not save: {error}")),
                    )
                    .child(
                        Button::new("retry-save")
                            .flex_none()
                            .label("Retry")
                            .disabled(!save.valid(&self.view))
                            .on_click(cx.listener(move |this, _, _, cx| this.save_media(&id, cx))),
                    );
            }
            Phase::Saved(path) => {
                let path = path.clone();
                row = row
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .max_w_full()
                            .truncate()
                            .child("Media saved"),
                    )
                    .child(
                        Button::new("reveal-save")
                            .flex_none()
                            .label("Show in folder")
                            .on_click(move |_, _, cx| cx.reveal_path(&path)),
                    );
            }
        }
        if matches!(save.phase, Phase::Failed(_) | Phase::Saved(_)) {
            let id = save.id.clone();
            row = row.child(
                Button::new("dismiss-save")
                    .flex_none()
                    .label("Dismiss")
                    .on_click(cx.listener(move |this, _, _, _| {
                        this.command(Command::DismissSave(id.clone()));
                    })),
            );
        }
        row.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[::core::prelude::v1::test]
    fn full_command_queue_retains_confirmed_destination_until_accepted() {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        tx.send(Command::Refresh).unwrap();
        let path = std::path::PathBuf::from("/tmp/chosen-photo.wxgf");
        let mut pending = Some(Command::SaveTo {
            id: "save".into(),
            path: path.clone(),
        });
        flush(&tx, &mut pending);
        assert!(
            matches!(&pending, Some(Command::SaveTo { path: retained, .. }) if retained == &path)
        );
        assert!(matches!(rx.recv().unwrap(), Command::Refresh));
        flush(&tx, &mut pending);
        assert!(pending.is_none());
        assert!(
            matches!(rx.recv().unwrap(), Command::SaveTo { path: retained, .. } if retained == path)
        );
    }
}
