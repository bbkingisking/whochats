use super::*;
use gpui_kit::component::WindowExt;
use std::time::Instant;

type Target = (String, String, String);

#[derive(Default)]
pub(super) struct NewMessages {
    count: usize,
}

impl NewMessages {
    pub(super) fn count(&self) -> usize {
        self.count
    }

    pub(super) fn clear(&mut self) -> bool {
        let changed = self.count > 0;
        self.count = 0;
        changed
    }

    pub(super) fn update(&mut self, previous: u64, next: u64, away: bool) {
        if !away {
            self.clear();
            return;
        }
        // The worker distinguishes live refreshes from older history, including
        // delayed arrivals whose timestamp sorts before the previous tail.
        let arrived = usize::try_from(next.saturating_sub(previous)).unwrap_or(usize::MAX);
        self.count = self.count.saturating_add(arrived);
    }
}

pub(super) fn reading_anchor(old: &[Row], next: &[Row], top: ListOffset) -> Option<ListOffset> {
    let original = old.get(top.item_ix)?;
    let identity = row_identity(original);
    next.iter()
        .position(|row| {
            row_identity(row) == identity
                || matches!((original, row), (Row::Local(send), Row::Message(message)) if send.matches_message(message))
        })
        .map(|item_ix| ListOffset { item_ix, ..top })
}

#[derive(Default)]
struct RequestGate {
    last: Option<(Target, Instant)>,
}
impl RequestGate {
    fn allow(&mut self, target: Target, now: Instant, cooldown: Duration) -> bool {
        if self.last.as_ref().is_some_and(|(previous, sent)| {
            previous == &target && now.duration_since(*sent) < cooldown
        }) {
            return false;
        }
        self.last = Some((target, now));
        true
    }
}

#[derive(Default)]
pub(super) struct Activity {
    read: RequestGate,
    history: RequestGate,
}
impl ChatWindow {
    pub(super) fn poll_view_requests(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !window.is_window_active() || window.has_active_dialog(cx) {
            return;
        }
        let Selection::Chat(thread) = &self.selection else {
            return;
        };
        if self.view.selected.as_ref() != Some(thread) || self.view.messages.is_empty() {
            return;
        }
        let Some(account) = self
            .view
            .account
            .as_ref()
            .filter(|a| a.authenticated && a.connection == "online")
        else {
            return;
        };
        let account = account.id.clone();
        let thread = thread.clone();
        let scroller = self.scroller.read(cx);
        let at_tail = !scroller.is_scrolled_up();
        let near_top = !scroller.is_following_tail() && scroller.logical_scroll_top().item_ix <= 2;
        let now = Instant::now();
        if at_tail
            && let Some(chat) = self
                .view
                .chats
                .iter()
                .find(|c| c.id == thread && c.unread_count > 0)
            && let Some(version) = chat.read_state_version.clone()
            && self.activity.read.allow(
                (account.clone(), thread.clone(), version.clone()),
                now,
                Duration::from_secs(30),
            )
        {
            self.command(Command::MarkRead {
                account: account.clone(),
                thread: thread.clone(),
                version,
            });
        }
        if near_top && self.view.older && !self.quote_navigation.is_seeking() {
            let before = self.view.messages[0].id.clone();
            if self.activity.history.allow(
                (account.clone(), thread.clone(), before.clone()),
                now,
                Duration::from_secs(10),
            ) {
                self.command(Command::Older {
                    account,
                    thread,
                    before,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(id: &str, direction: &str) -> Message {
        serde_json::from_value(serde_json::json!({
            "id": id, "type": 1, "body": id, "direction": direction
        }))
        .unwrap()
    }

    #[::core::prelude::v1::test]
    fn counts_arrival_deltas_only_while_away_and_resets_at_the_tail() {
        let mut unseen = NewMessages::default();
        unseen.update(5, 7, true);
        assert_eq!(unseen.count(), 2);
        unseen.update(7, 7, true);
        assert_eq!(unseen.count(), 2);
        unseen.update(7, 8, true);
        assert_eq!(unseen.count(), 3);
        unseen.update(8, 8, false);
        assert_eq!(unseen.count(), 0);
        assert!(!unseen.clear());
        unseen.update(8, 10, false);
        assert_eq!(unseen.count(), 0);
        unseen.update(10, 11, true);
        assert_eq!(unseen.count(), 1);
        assert!(unseen.clear());
        unseen.update(11, 0, true);
        assert_eq!(unseen.count(), 0);
    }

    #[::core::prelude::v1::test]
    fn reading_anchor_survives_prepends_edits_and_pending_reconciliation() {
        let old = vec![
            Row::Message(message("a", "incoming")),
            Row::Message(message("b", "incoming")),
        ];
        let mut next = vec![Row::Message(message("older", "incoming"))];
        next.extend(old.clone());
        if let Row::Message(message) = &mut next[2] {
            message.body = "changed content and height".into();
        }
        next.push(Row::Message(message("new", "incoming")));
        let top = ListOffset {
            item_ix: 1,
            offset_in_item: px(17.),
        };
        let restored = reading_anchor(&old, &next, top).unwrap();
        assert_eq!(restored.item_ix, 2);
        assert_eq!(restored.offset_in_item, px(17.));

        let mut pending = PendingSend::new(
            "account",
            "chat",
            SendContent::Text {
                text: "answer".into(),
            },
            "key".into(),
        );
        pending.message_id = Some("receipt".into());
        let old = vec![Row::Local(pending)];
        let next = vec![Row::Message(message("receipt", "outgoing"))];
        let restored = reading_anchor(&old, &next, ListOffset { item_ix: 0, ..top }).unwrap();
        assert_eq!(restored.item_ix, 0);
        assert_eq!(restored.offset_in_item, px(17.));
    }

    #[::core::prelude::v1::test]
    fn reading_anchor_survives_date_row_insertion_and_pending_receipt_reconciliation() {
        let day = Some("2026-12-12".parse().unwrap());
        let mut pending = PendingSend::new(
            "account",
            "chat",
            SendContent::Text {
                text: "answer".into(),
            },
            "key".into(),
        );
        pending.message_id = Some("receipt".into());
        let old = vec![Row::Date(day), Row::Local(pending)];
        let next = vec![
            Row::Date(Some("2026-12-11".parse().unwrap())),
            Row::Message(message("older", "incoming")),
            Row::Date(day),
            Row::Message(message("receipt", "outgoing")),
        ];
        let top = ListOffset {
            item_ix: 0,
            offset_in_item: px(4.),
        };
        let restored = reading_anchor(&old, &next, top).unwrap();
        assert_eq!(restored.item_ix, 2);
        assert_eq!(restored.offset_in_item, px(4.));
        let restored = reading_anchor(&old, &next, ListOffset { item_ix: 1, ..top }).unwrap();
        assert_eq!(restored.item_ix, 3);
        assert_eq!(restored.offset_in_item, px(4.));
    }

    #[::core::prelude::v1::test]
    fn requests_coalesce_but_new_versions_chats_and_pages_are_immediate() {
        let mut gate = RequestGate::default();
        let now = Instant::now();
        let cooldown = Duration::from_secs(30);
        let target = ("account".into(), "chat".into(), "version-one".into());
        assert!(gate.allow(target.clone(), now, cooldown));
        assert!(!gate.allow(target.clone(), now + Duration::from_secs(1), cooldown));
        assert!(gate.allow(target, now + cooldown, cooldown));
        assert!(gate.allow(
            ("account".into(), "chat".into(), "version-two".into()),
            now + cooldown,
            cooldown
        ));
        assert!(gate.allow(
            ("account".into(), "other-chat".into(), "version-two".into()),
            now + cooldown,
            cooldown
        ));
    }
}
