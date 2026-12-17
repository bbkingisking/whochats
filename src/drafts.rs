//! Coalesce edits outside the bounded request queue. A slow daemon must not
//! discard the latest draft, including when the window closes during a request.
use crate::{
    state::{ClientState, SidebarState},
    stickers::StickerDraft,
};
use anyhow::{Context, Result};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
#[derive(Default)]
struct Edit {
    text: Option<String>,
    sticker: Option<Option<StickerDraft>>,
    reply: Option<Option<crate::replies::Draft>>,
}
pub enum Update {
    Sidebar(SidebarState),
    Reply {
        thread: String,
        draft: Option<crate::replies::Draft>,
    },
    Text {
        thread: String,
        text: String,
    },
    Sticker {
        thread: String,
        draft: Option<StickerDraft>,
    },
}
#[derive(Clone, Default)]
pub struct Mailbox(Arc<Mutex<Pending>>);

#[derive(Default)]
struct Pending {
    threads: HashMap<String, Edit>,
    sidebar: Option<SidebarState>,
}
impl Mailbox {
    /// Returns true when the worker needs a wake-up. A full command queue is
    /// already a wake-up; the edit remains here until it can be drained.
    pub fn push(&self, update: Update) -> Result<bool> {
        let mut edits = self
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("Draft mailbox unavailable"))?;
        let wake = edits.threads.is_empty() && edits.sidebar.is_none();
        log::trace!("Staging local edit (wake_worker={wake})");
        match update {
            Update::Sidebar(sidebar) => edits.sidebar = Some(sidebar),
            Update::Reply { thread, draft } => {
                edits.threads.entry(thread).or_default().reply = Some(draft)
            }
            Update::Text { thread, text } => {
                edits.threads.entry(thread).or_default().text = Some(text)
            }
            Update::Sticker { thread, draft } => {
                edits.threads.entry(thread).or_default().sticker = Some(draft)
            }
        }
        Ok(wake)
    }
    pub fn drain_into(&self, state: &mut ClientState) -> Result<bool> {
        let mut edits = self.0.lock().ok().context("Draft mailbox unavailable")?;
        let mut changed = !edits.threads.is_empty();
        if let Some(sidebar) = edits.sidebar.take()
            && state.sidebar != sidebar
        {
            state.sidebar = sidebar;
            changed = true;
        }
        if changed {
            log::trace!(
                "Applying draft edits for {} conversations",
                edits.threads.len()
            );
        }
        for (thread, edit) in edits.threads.drain() {
            if let Some(reply) = edit.reply {
                if let Some(reply) = reply {
                    state.replies.insert(thread.clone(), reply);
                } else {
                    state.replies.remove(&thread);
                }
            }
            if let Some(text) = edit.text {
                if text.is_empty() {
                    state.drafts.remove(&thread);
                } else {
                    state.drafts.insert(thread.clone(), text);
                }
            }
            if let Some(draft) = edit.sticker {
                if let Some(draft) = draft {
                    state.sticker_drafts.insert(thread, draft);
                } else {
                    state.sticker_drafts.remove(&thread);
                }
            }
        }
        Ok(changed)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::stickers::StickerSource;
    #[test]
    fn sidebar_survives_restart_and_old_journals_use_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("client.json");
        let mut legacy = serde_json::to_value(ClientState::default()).unwrap();
        legacy.as_object_mut().unwrap().remove("sidebar");
        std::fs::write(&file, legacy.to_string()).unwrap();
        let mut state = ClientState::load(&file).unwrap();
        assert_eq!(state.sidebar, SidebarState::default());
        let mailbox = Mailbox::default();
        assert!(
            mailbox
                .push(Update::Sidebar(SidebarState {
                    width: 320.,
                    collapsed: false
                }))
                .unwrap()
        );
        let latest = SidebarState {
            width: 356.,
            collapsed: true,
        };
        assert!(!mailbox.push(Update::Sidebar(latest)).unwrap());
        assert!(mailbox.drain_into(&mut state).unwrap());
        state.save(&file).unwrap();
        assert_eq!(ClientState::load(&file).unwrap().sidebar, latest);
    }

    #[test]
    fn edits_survive_request_backpressure_and_window_drop_without_replaying_intermediate_text() {
        let worker = Mailbox::default();
        let window = worker.clone();
        let (wake, requests) = std::sync::mpsc::sync_channel(1);
        wake.send(()).unwrap(); // The worker is occupied; its queue is full.
        for i in 0..10_000 {
            if window
                .push(Update::Text {
                    thread: "chat".into(),
                    text: format!("draft {i}"),
                })
                .unwrap()
            {
                let _ = wake.try_send(());
            }
        }
        let draft = StickerDraft {
            source: StickerSource::Saved {
                sticker_id: "one".into(),
            },
            label: "Hello".into(),
        };
        window
            .push(Update::Sticker {
                thread: "chat".into(),
                draft: Some(draft.clone()),
            })
            .unwrap();
        window
            .push(Update::Text {
                thread: "other".into(),
                text: "another chat".into(),
            })
            .unwrap();
        drop(window);
        drop(requests);
        let mut state = ClientState::default();
        assert!(worker.drain_into(&mut state).unwrap());
        assert_eq!(state.drafts["chat"], "draft 9999");
        assert_eq!(state.drafts["other"], "another chat");
        assert_eq!(state.sticker_drafts["chat"], draft);
        assert!(!worker.drain_into(&mut state).unwrap());
        worker
            .push(Update::Sticker {
                thread: "chat".into(),
                draft: None,
            })
            .unwrap();
        worker
            .push(Update::Text {
                thread: "chat".into(),
                text: String::new(),
            })
            .unwrap();
        worker.drain_into(&mut state).unwrap();
        assert!(!state.drafts.contains_key("chat"));
        assert!(!state.sticker_drafts.contains_key("chat"));
    }
}
