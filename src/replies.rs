use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Reference {
    pub message_id: String,
    pub server_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Draft {
    pub reference: Reference,
    pub sender: String,
    pub preview: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        drafts::{Mailbox, Update},
        state::{ClientState, SendContent, SendStage},
    };

    fn draft(id: &str) -> Draft {
        Draft {
            reference: Reference {
                message_id: id.into(),
                server_id: "123".into(),
            },
            sender: "Sender".into(),
            preview: "Original".into(),
        }
    }

    #[test]
    fn reply_payload_contains_only_the_server_validated_reference() {
        let content = SendContent::Reply {
            text: "Answer".into(),
            draft: draft("source"),
        };
        assert_eq!(
            content.body("chat"),
            serde_json::json!({"kind":"text","threadId":"chat","text":"Answer","quote":{"messageId":"source","serverId":"123"}})
        );
    }

    #[test]
    fn reply_drafts_coalesce_and_survive_restart_with_the_original_send_key() {
        let edits = Mailbox::default();
        edits
            .push(Update::Reply {
                thread: "chat".into(),
                draft: Some(draft("old")),
            })
            .unwrap();
        edits
            .push(Update::Reply {
                thread: "chat".into(),
                draft: Some(draft("source")),
            })
            .unwrap();
        edits
            .push(Update::Text {
                thread: "chat".into(),
                text: "Answer".into(),
            })
            .unwrap();
        let mut state = ClientState::default();
        edits.drain_into(&mut state).unwrap();
        state
            .begin_content(
                "account",
                "chat",
                SendContent::Reply {
                    text: "Answer".into(),
                    draft: state.replies["chat"].clone(),
                },
                "original-key".into(),
            )
            .unwrap();
        let path = std::env::temp_dir()
            .join(format!("whochats-reply-{}", uuid::Uuid::new_v4()))
            .join("client.json");
        state.save(&path).unwrap();
        let recovered = ClientState::load(&path).unwrap();
        assert_eq!(recovered.replies["chat"], draft("source"));
        assert_eq!(recovered.outbox[0].key, "original-key");
        assert!(matches!(recovered.outbox[0].stage, SendStage::Uncertain(_)));
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn acceptance_keeps_a_new_reply_target_even_when_the_text_is_identical() {
        let mut state = ClientState::default();
        state.drafts.insert("chat".into(), "Answer".into());
        state.replies.insert("chat".into(), draft("new-source"));
        state
            .begin_content(
                "account",
                "chat",
                SendContent::Reply {
                    text: "Answer".into(),
                    draft: draft("old-source"),
                },
                "old-key".into(),
            )
            .unwrap();
        state.resolve("old-key", SendStage::Accepted);
        assert_eq!(state.drafts["chat"], "Answer");
        assert_eq!(state.replies["chat"], draft("new-source"));
        state
            .begin_content(
                "account",
                "chat",
                SendContent::Reply {
                    text: "Answer".into(),
                    draft: draft("new-source"),
                },
                "new-key".into(),
            )
            .unwrap();
        state.resolve("new-key", SendStage::Accepted);
        assert!(!state.drafts.contains_key("chat"));
        assert!(!state.replies.contains_key("chat"));
    }
}
