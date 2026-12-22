//! Private, atomically replaced journal for drafts, send recovery and startup metadata.
//! Conversation history stays in the separate profile cache.
use crate::stickers::{StickerDraft, StickerSource};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use uuid::Uuid;

/// A local hint for opening the conversation mirror before the hub is ready.
/// Replacing or switching the registry invalidates the hint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CacheIdentity {
    pub namespace: String,
    device: u64,
    inode: u64,
}

impl CacheIdentity {
    pub fn read(directory: &Path, namespace: &str) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let registry = fs::symlink_metadata(directory.join("registry.sqlite")).ok()?;
        registry.is_file().then(|| Self {
            namespace: namespace.to_owned(),
            device: registry.dev(),
            inode: registry.ino(),
        })
    }

    pub fn matches(&self, directory: &Path) -> bool {
        Self::read(directory, &self.namespace).as_ref() == Some(self)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SidebarState {
    pub collapsed: bool,
    pub width: f32,
}

impl Default for SidebarState {
    fn default() -> Self {
        Self {
            collapsed: false,
            width: 288.,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ClientState {
    #[serde(default)]
    pub sidebar: SidebarState,
    #[serde(default)]
    pub signed_out: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cache_identity: Option<CacheIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) own_username: Option<String>,
    #[serde(default)]
    pub login: Option<crate::login::Attempt>,
    pub account: Option<String>,
    pub selected: Option<String>,
    pub drafts: HashMap<String, String>,
    pub outbox: Vec<PendingSend>,
    #[serde(default)]
    pub sticker_drafts: HashMap<String, StickerDraft>,
    #[serde(default)]
    pub replies: HashMap<String, crate::replies::Draft>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PendingSend {
    pub key: String,
    pub account: String,
    pub thread: String,
    pub content: SendContent,
    pub stage: SendStage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged_image: Option<PathBuf>,
    #[serde(default)]
    pub message_id: Option<String>,
    #[serde(default)]
    pub server_id: Option<String>,
    /// Keep a new local bubble until its exact message has appeared in history.
    #[serde(default)]
    pub awaiting_history: bool,
    #[serde(default)]
    pub dismissed: bool,
}
impl PendingSend {
    pub fn new(account: &str, thread: &str, content: SendContent, key: String) -> Self {
        Self {
            key,
            account: account.into(),
            thread: thread.into(),
            content,
            stage: SendStage::Submitting,
            created_at: None,
            staged_image: None,
            message_id: None,
            server_id: None,
            awaiting_history: true,
            dismissed: false,
        }
    }

    pub fn with_created_at(mut self, created_at: Option<String>) -> Self {
        self.created_at = created_at;
        self
    }

    pub fn matches_message(&self, message: &crate::model::Message) -> bool {
        self.message_id.as_ref() == Some(&message.id)
            || (message.direction == "outgoing"
                && self
                    .server_id
                    .as_ref()
                    .is_some_and(|id| message.server_id.as_ref() == Some(id)))
    }
}
// Matches the send admission check in agent-wechat v4.13.0 (wechat-core/runtime.rs).
pub const MAX_MESSAGE_TEXT_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SendContent {
    Video {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply: Option<crate::replies::Draft>,
        source_id: String,
        filename: String,
        local_path: Option<PathBuf>,
        quality: crate::model::VideoSendQuality,
    },
    Image {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply: Option<crate::replies::Draft>,
        source_id: String,
        filename: String,
        #[serde(default)]
        local_path: Option<PathBuf>,
    },
    Text {
        text: String,
    },
    Reply {
        text: String,
        draft: crate::replies::Draft,
    },
    Sticker {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply: Option<crate::replies::Draft>,
        draft: StickerDraft,
    },
}
impl SendContent {
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Text { text } | Self::Reply { text, .. } => Some(text),
            _ => None,
        }
    }
    pub fn text_fits(&self) -> bool {
        self.text()
            .is_none_or(|text| text.len() <= MAX_MESSAGE_TEXT_BYTES)
    }

    pub fn matches_text(&self, candidate: &str) -> bool {
        matches!(self, Self::Text { text } | Self::Reply { text, .. } if text == candidate)
    }
    pub fn sticker(&self) -> Option<&StickerSource> {
        match self {
            Self::Sticker { draft, .. } => Some(&draft.source),
            Self::Text { .. } | Self::Reply { .. } | Self::Image { .. } | Self::Video { .. } => {
                None
            }
        }
    }
    pub fn reply(&self) -> Option<&crate::replies::Draft> {
        match self {
            Self::Reply { draft, .. } => Some(draft),
            Self::Text { .. } => None,
            Self::Image { reply, .. } | Self::Video { reply, .. } | Self::Sticker { reply, .. } => {
                reply.as_ref()
            }
        }
    }

    pub fn body(&self, thread: &str) -> serde_json::Value {
        let mut body = match self {
            Self::Video {
                source_id, quality, ..
            } => {
                serde_json::json!({"kind":"video", "threadId":thread, "sourceId":source_id, "videoQuality":quality})
            }
            Self::Image { source_id, .. } => {
                serde_json::json!({"kind":"image","threadId":thread,"sourceId":source_id,"imageQuality":"standard"})
            }
            Self::Text { text } | Self::Reply { text, .. } => {
                serde_json::json!({"kind":"text", "threadId":thread, "text":text})
            }
            Self::Sticker { draft, .. } => {
                serde_json::json!({"kind":"sticker", "threadId":thread, "source":draft.source})
            }
        };
        if let Some(reply) = self.reply() {
            body["quote"] = serde_json::json!(reply.reference);
        }
        body
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum SendStage {
    Submitting,
    Pending(String),
    Accepted,
    Failed(String),
    Uncertain(String),
}
impl SendStage {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Submitting | Self::Pending(_) => "Sending…",
            Self::Accepted => "Sent",
            Self::Failed(_) => "Not sent",
            Self::Uncertain(_) => "Outcome unknown · check before sending again",
        }
    }

    pub fn in_progress(&self) -> bool {
        matches!(self, Self::Submitting | Self::Pending(_))
    }
}
impl ClientState {
    /// Dismissal is presentation state. Keep the original key and outcome.
    /// Called only after saving the decisions that release these owned files.
    pub fn cleanup_staged_images(&mut self) {
        let paths: Vec<_> = self
            .outbox
            .iter()
            .filter_map(|send| send.staged_image.clone())
            .collect();
        for path in paths {
            let needed = self.outbox.iter().any(|send| {
                matches!(&send.content, SendContent::Image { local_path: Some(local), .. } if local == &path)
                    && send.stage != SendStage::Accepted
                    && !(send.dismissed && matches!(send.stage, SendStage::Failed(_)))
            });
            if !needed && (fs::remove_file(&path).is_ok() || !path.exists()) {
                for send in &mut self.outbox {
                    if send.staged_image.as_ref() == Some(&path) {
                        send.staged_image = None;
                    }
                }
            }
        }
    }
    pub fn dismiss_unsent(&mut self, key: &str) -> Result<()> {
        let send = self
            .outbox
            .iter_mut()
            .find(|send| send.key == key)
            .context("Unknown send key")?;
        if !matches!(send.stage, SendStage::Uncertain(_) | SendStage::Failed(_)) {
            bail!("Only failed or uncertain sends can be dismissed");
        }
        send.dismissed = true;
        Ok(())
    }
    pub fn load(path: &Path) -> Result<Self> {
        log::debug!("Loading client state journal");
        let mut state: Self = match fs::read(path) {
            Ok(bytes) => {
                let mut value: serde_json::Value = serde_json::from_slice(&bytes)
                    .context("Cannot read client state; the file was preserved")?;
                // Migrate the first text-only journal without changing its keys
                // or outcomes. Malformed files are preserved, never reset.
                if let Some(sends) = value.get_mut("outbox").and_then(|v| v.as_array_mut()) {
                    for send in sends {
                        if send.get("content").is_none() {
                            let text = send
                                .get("text")
                                .and_then(|v| v.as_str())
                                .context("Invalid legacy send record")?
                                .to_owned();
                            send["content"] = serde_json::json!({"kind":"text", "text":text});
                            if let Some(send) = send.as_object_mut() {
                                send.remove("text");
                            }
                        }
                    }
                }
                serde_json::from_value(value)
                    .context("Cannot read client state; the file was preserved")?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => return Err(e.into()),
        };
        for send in &mut state.outbox {
            if send.stage == SendStage::Submitting {
                send.stage = if matches!(&send.content, SendContent::Image { source_id, .. } if source_id.is_empty())
                {
                    SendStage::Failed(
                        "Client stopped before photo upload finished; retry to send".into(),
                    )
                } else {
                    SendStage::Uncertain("Client stopped during submission".into())
                };
            }
        }
        log::debug!(
            "Client state loaded (outbox={}, drafts={})",
            state.outbox.len(),
            state.drafts.len()
        );
        Ok(state)
    }
    pub fn save(&self, path: &Path) -> Result<()> {
        let parent = path.parent().context("State path needs a parent")?;
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
        }
        let temp = parent.join(format!(".state-{}", Uuid::new_v4()));
        let result = (|| -> Result<()> {
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&temp)?;
            file.write_all(&serde_json::to_vec(self)?)?;
            file.sync_all()?;
            fs::rename(&temp, path)?;
            fs::File::open(parent)?.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }
    pub fn begin_send(
        &mut self,
        account: &str,
        thread: &str,
        text: &str,
        key: String,
    ) -> Result<()> {
        self.begin_content(
            account,
            thread,
            SendContent::Text { text: text.into() },
            key,
        )
    }
    pub fn begin_content(
        &mut self,
        account: &str,
        thread: &str,
        content: SendContent,
        key: String,
    ) -> Result<()> {
        self.begin_content_at(account, thread, content, key, None)
    }
    pub fn begin_content_at(
        &mut self,
        account: &str,
        thread: &str,
        content: SendContent,
        key: String,
        created_at: Option<String>,
    ) -> Result<()> {
        if !content.text_fits() {
            bail!("Messages cannot exceed 65,536 UTF-8 bytes");
        }
        if self.outbox.iter().any(|s| s.key == key) {
            bail!("Send key already exists");
        }
        if matches!(&content, SendContent::Text { text } | SendContent::Reply { text, .. } if text.trim().is_empty())
        {
            bail!("Message is empty");
        }
        self.outbox
            .push(PendingSend::new(account, thread, content, key).with_created_at(created_at));
        Ok(())
    }
    pub fn resolve(&mut self, key: &str, stage: SendStage) {
        if let Some(send) = self.outbox.iter_mut().find(|s| s.key == key) {
            if send.stage != stage {
                log::debug!(
                    "Send state changed: {} -> {}",
                    send.stage.label(),
                    stage.label()
                );
            }
            if stage == SendStage::Accepted {
                match &send.content {
                    SendContent::Reply { text, draft } => {
                        if self.replies.get(&send.thread) == Some(draft) {
                            if self.drafts.get(&send.thread) == Some(text) {
                                self.drafts.remove(&send.thread);
                            }
                            self.replies.remove(&send.thread);
                        }
                    }
                    SendContent::Text { text }
                        if self.drafts.get(&send.thread) == Some(text)
                            && !self.replies.contains_key(&send.thread) =>
                    {
                        self.drafts.remove(&send.thread);
                    }
                    SendContent::Sticker { draft, .. }
                        if self
                            .sticker_drafts
                            .get(&send.thread)
                            .is_some_and(|d| d.source == draft.source) =>
                    {
                        self.sticker_drafts.remove(&send.thread);
                    }
                    _ => {}
                }
            }
            send.stage = stage;
        }
        // Keep unresolved records; successful history belongs to the backend.
        while self.outbox.len() > 100 {
            let Some(index) = self
                .outbox
                .iter()
                .position(|s| s.stage == SendStage::Accepted && s.staged_image.is_none())
            else {
                break;
            };
            self.outbox.remove(index);
        }
    }
}
pub fn default_path() -> Result<PathBuf> {
    Ok(crate::paths::data_dir()?.join("client.json"))
}

/// Keep a single writer for this client's drafts and send journal.
pub fn lease(path: &Path) -> Result<fs::File> {
    let parent = path.parent().context("State path needs a parent")?;
    fs::create_dir_all(parent)?;
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = options.open(parent.join("client.lock"))?;
    lock.try_lock()
        .context("Whochats is already using this state directory")?;
    Ok(lock)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accepted_send_does_not_clear_a_newer_draft() {
        let mut s = ClientState::default();
        s.drafts.insert("chat".into(), "new draft".into());
        s.begin_send("account", "chat", "old draft", "key".into())
            .unwrap();
        s.resolve("key", SendStage::Accepted);
        assert_eq!(s.drafts["chat"], "new draft");
    }
    #[test]
    fn restart_preserves_key_and_marks_inflight_send_uncertain() {
        let path = std::env::temp_dir()
            .join(format!("whochats-test-{}", Uuid::new_v4()))
            .join("state.json");
        let mut s = ClientState::default();
        s.begin_send("account", "chat", "hello", "same-key".into())
            .unwrap();
        s.save(&path).unwrap();
        let loaded = ClientState::load(&path).unwrap();
        assert_eq!(loaded.outbox[0].key, "same-key");
        assert!(matches!(loaded.outbox[0].stage, SendStage::Uncertain(_)));
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
    #[test]
    fn accepted_sticker_keeps_reply_and_text_and_clears_only_the_matching_sticker() {
        let source = StickerSource::Saved {
            sticker_id: "one".into(),
        };
        let draft = StickerDraft {
            source,
            label: "Hello".into(),
        };
        let mut state = ClientState::default();
        let reply = crate::replies::Draft {
            reference: crate::replies::Reference {
                message_id: "original".into(),
                server_id: "123".into(),
            },
            sender: "Sender".into(),
            preview: "Original message".into(),
        };
        state.replies.insert("chat".into(), reply.clone());
        state.drafts.insert("chat".into(), "typed text".into());
        state.sticker_drafts.insert("chat".into(), draft.clone());
        state
            .begin_content(
                "account",
                "chat",
                SendContent::Sticker { draft, reply: None },
                "key".into(),
            )
            .unwrap();
        state.resolve("key", SendStage::Accepted);
        assert_eq!(state.drafts["chat"], "typed text");
        assert_eq!(state.replies["chat"], reply);
        assert_eq!(
            state.outbox[0].content.body("chat"),
            serde_json::json!({"kind":"sticker","threadId":"chat","source":{"kind":"saved","stickerId":"one"}})
        );
        assert!(!state.sticker_drafts.contains_key("chat"));
    }
    #[test]
    fn dismissal_preserves_the_uncertain_journal_across_restart_and_refuses_other_states() {
        let mut state = ClientState::default();
        state
            .begin_send("account", "chat", "hello", "key".into())
            .unwrap();
        assert!(state.dismiss_unsent("key").is_err());
        state.resolve("key", SendStage::Uncertain("lost response".into()));
        let original = state.outbox[0].clone();
        state.dismiss_unsent("key").unwrap();
        let parent = std::env::temp_dir().join(format!("whochats-dismiss-{}", Uuid::new_v4()));
        let path = parent.join("client.json");
        state.save(&path).unwrap();
        let recovered = ClientState::load(&path).unwrap();
        let mut expected = original;
        expected.dismissed = true;
        assert_eq!(recovered.outbox, vec![expected]);
        state.resolve("key", SendStage::Accepted);
        assert!(state.dismiss_unsent("key").is_err());
        fs::remove_dir_all(parent).unwrap();
    }
    #[test]
    fn legacy_journal_migration_preserves_uncertain_send_keys_and_text() {
        let parent = std::env::temp_dir().join(format!("whochats-migrate-{}", Uuid::new_v4()));
        fs::create_dir_all(&parent).unwrap();
        let path = parent.join("client.json");
        let old = serde_json::json!({"account":"account","selected":"chat","drafts":{"chat":"hello"},"outbox":[{"key":"original-key","account":"account","thread":"chat","text":"hello","stage":{"Uncertain":"lost reply"}}]});
        fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();
        let state = ClientState::load(&path).unwrap();
        assert_eq!(state.outbox[0].key, "original-key");
        assert!(state.outbox[0].content.matches_text("hello"));
        assert!(matches!(state.outbox[0].stage, SendStage::Uncertain(_)));
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&fs::read(&path).unwrap()).unwrap(),
            old
        );
        fs::remove_dir_all(parent).unwrap();
    }
}
