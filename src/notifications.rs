use gpui_kit::{App, BorrowAppContext, Global, SystemNotification};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use whochats::worker::Snapshot;

const PREFIX: &str = "whochats:conversation:";

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct Target {
    pub account: String,
    pub thread: String,
}

impl Target {
    fn tag(&self) -> String {
        format!(
            "{PREFIX}{}",
            serde_json::to_string(self).expect("string-only notification target")
        )
    }

    fn from_tag(tag: &str) -> Option<Self> {
        let target: Self = serde_json::from_str(tag.strip_prefix(PREFIX)?).ok()?;
        (!target.account.is_empty() && !target.thread.is_empty()).then_some(target)
    }
}

#[derive(Debug, PartialEq)]
enum Effect {
    Show {
        target: Target,
        title: String,
        body: String,
    },
    Dismiss(Target),
}

#[derive(Default)]
struct Policy {
    revision: u64,
    account: Option<String>,
    processed: u64,
    shown: HashSet<Target>,
}
impl Global for Policy {}

impl Policy {
    fn update(&mut self, snapshot: &Snapshot, active: Option<&str>) -> Vec<Effect> {
        let account = snapshot.account.as_ref().map(|account| account.id.as_str());
        if snapshot.revision < self.revision
            || (snapshot.revision == self.revision
                && self.account.is_some()
                && self.account.as_deref() != account)
        {
            return Vec::new();
        }
        self.revision = snapshot.revision;
        self.account = account.map(str::to_owned);
        let authenticated = snapshot
            .account
            .as_ref()
            .is_some_and(|account| account.authenticated);
        let mut effects = Vec::new();
        self.shown.retain(|target| {
            let keep = authenticated
                && Some(target.account.as_str()) == account
                && active != Some(target.thread.as_str())
                && snapshot.chats.iter().any(|chat| {
                    chat.id == target.thread && chat.unread_count > 0 && chat.muted != Some(true)
                });
            if !keep {
                effects.push(Effect::Dismiss(target.clone()));
            }
            keep
        });
        let mut newest = HashMap::new();
        for notice in snapshot
            .notices
            .iter()
            .filter(|notice| notice.serial > self.processed)
        {
            newest.insert(notice.thread.as_str(), notice);
        }
        if let Some(serial) = snapshot.notices.last().map(|notice| notice.serial) {
            self.processed = self.processed.max(serial);
        }
        for notice in newest.into_values() {
            // Consumed even when suppressed: switching away must not surface a
            // notification for something received while viewing the chat.
            if !authenticated
                || account != Some(notice.account.as_str())
                || active == Some(notice.thread.as_str())
            {
                continue;
            }
            let Some(chat) = snapshot.chats.iter().find(|chat| chat.id == notice.thread) else {
                continue;
            };
            // Unknown mute state is allowed; an available true policy wins.
            if chat.muted == Some(true) || chat.unread_count == 0 {
                continue;
            }
            let body = chat
                .last_message
                .as_ref()
                .filter(|preview| {
                    preview.id.as_deref() == Some(&notice.message)
                        && preview.direction.as_deref() == Some("incoming")
                })
                .map(|preview| preview.text.as_str())
                .filter(|text| !text.trim().is_empty())
                .unwrap_or("New message");
            let target = Target {
                account: notice.account.clone(),
                thread: notice.thread.clone(),
            };
            self.shown.insert(target.clone());
            effects.push(Effect::Show {
                target,
                title: bounded(chat.title()),
                body: bounded(body),
            });
        }
        effects
    }
}

fn bounded(text: &str) -> String {
    text.chars()
        .filter(|character| !character.is_control())
        .take(200)
        .collect()
}

pub(crate) fn init(cx: &mut App) {
    cx.set_global(Policy::default());
    cx.on_system_notification_response(|response, cx| {
        let Some(target) = Target::from_tag(&response.tag) else {
            return;
        };
        crate::ui::lifecycle::open_conversation(target, cx);
    });
}

pub(crate) fn update(snapshot: &Snapshot, active: Option<&str>, cx: &mut App) {
    let effects = cx.update_global::<Policy, _>(|policy, _| policy.update(snapshot, active));
    if !effects.is_empty() {
        log::debug!("Applying {} desktop notification effects", effects.len());
    }
    for effect in effects {
        match effect {
            Effect::Show {
                target,
                title,
                body,
            } => cx.show_system_notification(SystemNotification {
                tag: target.tag().into(),
                title: title.into(),
                body: body.into(),
                actions: Vec::new(),
            }),
            Effect::Dismiss(target) => cx.dismiss_system_notification(&target.tag()).detach(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;
    use whochats::worker::Notice;

    fn snapshot(revision: u64, serial: u64) -> Snapshot {
        let mut snapshot = Snapshot::default();
        snapshot.revision = revision;
        snapshot.account = Some(
            serde_json::from_value(
                json!({"id":"account","authenticated":true,"connection":"online"}),
            )
            .unwrap(),
        );
        snapshot.chats = vec![serde_json::from_value(json!({"id":"chat","displayName":"A chat","unreadCount":1,"muted":null,"lastMessage":{"id":"incoming","direction":"incoming","text":"Hello"}})).unwrap()];
        snapshot.notices = Arc::new(vec![Notice {
            serial,
            account: "account".into(),
            thread: "chat".into(),
            message: "incoming".into(),
        }]);
        snapshot
    }

    #[test]
    fn suppressed_notices_are_consumed_and_mute_and_read_state_are_honored() {
        let mut policy = Policy::default();
        let mut view = snapshot(1, 1);
        assert!(policy.update(&view, Some("chat")).is_empty());
        assert!(policy.update(&view, None).is_empty());
        view = snapshot(2, 2);
        view.chats[0].muted = Some(true);
        assert!(policy.update(&view, None).is_empty());
        view.chats[0].muted = None;
        assert!(policy.update(&view, None).is_empty());
        let effects = policy.update(&snapshot(3, 3), None);
        assert!(
            matches!(&effects[..], [Effect::Show { title, body, .. }] if title == "A chat" && body == "Hello")
        );
        view = snapshot(4, 3);
        view.chats[0].unread_count = 0;
        assert!(matches!(
            &policy.update(&view, None)[..],
            [Effect::Dismiss(_)]
        ));
        assert!(policy.update(&snapshot(3, 3), None).is_empty());
        assert!(policy.shown.is_empty());
    }

    #[test]
    fn previews_require_matching_incoming_identity_and_conversations_replace_their_tag() {
        let mut policy = Policy::default();
        let first = policy.update(&snapshot(1, 1), None);
        let mut view = snapshot(2, 2);
        view.chats[0].last_message.as_mut().unwrap().direction = Some("outgoing".into());
        view.chats[0].last_message.as_mut().unwrap().text =
            "Must not leak a different message".into();
        let second = policy.update(&view, None);
        match (&first[..], &second[..]) {
            (
                [Effect::Show { target: a, .. }],
                [
                    Effect::Show {
                        target: b, body, ..
                    },
                ],
            ) => {
                assert_eq!(a.tag(), b.tag());
                assert_eq!(body, "New message");
            }
            _ => panic!("expected replacement notifications"),
        }
        view = snapshot(3, 3);
        view.chats[0].last_message.as_mut().unwrap().id = Some("different".into());
        assert!(
            matches!(&policy.update(&view, None)[..], [Effect::Show { body, .. }] if body == "New message")
        );
        assert_eq!(policy.shown.len(), 1);
        assert!(policy.update(&view, None).is_empty());
        assert!(matches!(
            &policy.update(&view, Some("chat"))[..],
            [Effect::Dismiss(_)]
        ));
    }

    #[test]
    fn stale_account_snapshots_and_old_account_notices_cannot_reappear() {
        let mut policy = Policy::default();
        let original = snapshot(1, 1);
        assert_eq!(policy.update(&original, None).len(), 1);
        let mut next = snapshot(2, 2);
        next.account.as_mut().unwrap().id = "other".into();
        assert!(matches!(
            &policy.update(&next, None)[..],
            [Effect::Dismiss(_)]
        ));
        assert!(policy.update(&original, None).is_empty());
        assert!(policy.shown.is_empty());
        assert_eq!(policy.account.as_deref(), Some("other"));
    }

    #[test]
    fn notification_targets_roundtrip_opaque_account_and_conversation_ids() {
        let target = Target {
            account: "account:with/\"punctuation".into(),
            thread: "a:chat@chatroom".into(),
        };
        assert_eq!(Target::from_tag(&target.tag()), Some(target));
        assert!(Target::from_tag("other:chat").is_none());
        assert!(
            Target::from_tag(&format!("{PREFIX}{{\"account\":\"\",\"thread\":\"chat\"}}"))
                .is_none()
        );
    }
}
