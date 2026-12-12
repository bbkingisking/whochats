use serde::Deserialize;
use serde_json::Value;
use std::collections::VecDeque;

const NOTICE_LIMIT: usize = 128;
const SEEN_LIMIT: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub serial: u64,
    pub account: String,
    pub thread: String,
    pub message: String,
}

#[derive(Default)]
pub(super) struct Events {
    account: Option<String>,
    serial: u64,
    seen: VecDeque<(String, String)>,
    log: VecDeque<Notice>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Committed {
    direction: String,
    origin: String,
    message_id: String,
    thread_id: String,
}

impl Events {
    pub(super) fn needs_summary(&self, published: u64, chats: &[crate::model::Chat]) -> bool {
        let mut threads = std::collections::HashSet::new();
        self.log
            .iter()
            .rev()
            .filter(|notice| notice.serial > published)
            .filter(|notice| threads.insert(&notice.thread))
            .any(|notice| {
                !chats.iter().any(|chat| {
                    chat.id == notice.thread
                        && chat.unread_count > 0
                        && chat.last_message.as_ref().is_some_and(|preview| {
                            preview.id.as_deref() == Some(&notice.message)
                                && preview.direction.as_deref() == Some("incoming")
                        })
                })
            })
    }

    pub(super) fn observe(&mut self, account: &str, resumed: bool, events: &[Value]) {
        let same_account = self.account.as_deref() == Some(account);
        if !same_account {
            self.account = Some(account.into());
            self.seen.clear();
            self.log.clear();
        }
        for event in events {
            if event["kind"] != "message.committed" {
                continue;
            }
            let Ok(event) = serde_json::from_value::<Committed>(event["data"].clone()) else {
                continue;
            };
            if event.direction != "incoming"
                || event.message_id.is_empty()
                || event.thread_id.is_empty()
            {
                continue;
            }
            let identity = (event.thread_id.clone(), event.message_id.clone());
            if self.seen.contains(&identity) {
                continue;
            }
            self.seen.push_back(identity);
            while self.seen.len() > SEEN_LIMIT {
                self.seen.pop_front();
            }
            // The first page establishes a baseline. Catchup/imported history
            // remains history even if it is newly committed to local storage.
            if !same_account || !resumed || event.origin != "live" {
                continue;
            }
            self.serial = self.serial.saturating_add(1);
            self.log.push_back(Notice {
                serial: self.serial,
                account: account.into(),
                thread: event.thread_id,
                message: event.message_id,
            });
            while self.log.len() > NOTICE_LIMIT {
                self.log.pop_front();
            }
        }
    }

    pub(super) fn notices(&self) -> Vec<Notice> {
        self.log.iter().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event(id: &str, direction: &str, origin: &str) -> Value {
        json!({"kind":"message.committed","data":{"messageId":id,"threadId":"chat","direction":direction,"origin":origin}})
    }

    #[test]
    fn only_new_live_incoming_commits_after_the_baseline_produce_notices() {
        let mut events = Events::default();
        events.observe("account", false, &[event("old", "incoming", "live")]);
        assert!(events.notices().is_empty());
        events.observe(
            "account",
            true,
            &[
                event("old", "incoming", "live"),
                event("sent", "outgoing", "live"),
                event("history", "incoming", "catchup"),
                event("new", "incoming", "live"),
                json!({"kind":"message.updated","data":{"messageId":"update"}}),
                json!({"kind":"message.committed","data":{"direction":"incoming","origin":"live"}}),
            ],
        );
        assert_eq!(events.notices().len(), 1);
        assert_eq!(events.notices()[0].message, "new");
        events.observe("account", true, &[event("new", "incoming", "live")]);
        assert_eq!(events.notices().len(), 1);
        events.observe(
            "account",
            false,
            &[event("reset-baseline", "incoming", "live")],
        );
        assert_eq!(events.notices().len(), 1);
        events.observe("other", true, &[event("new", "incoming", "live")]);
        assert!(events.notices().is_empty());
        events.observe("other", true, &[event("next", "incoming", "live")]);
        assert_eq!(events.notices()[0].serial, 2);
    }

    #[test]
    fn notice_and_deduplication_storage_are_bounded() {
        let mut events = Events::default();
        events.observe("account", false, &[]);
        for index in 0..1000 {
            events.observe(
                "account",
                true,
                &[event(&index.to_string(), "incoming", "live")],
            );
        }
        assert_eq!(events.log.len(), NOTICE_LIMIT);
        assert_eq!(events.seen.len(), SEEN_LIMIT);
        assert_eq!(events.notices().last().unwrap().serial, 1000);
    }
}
