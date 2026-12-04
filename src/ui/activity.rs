use super::*;
use gpui_kit::component::WindowExt;
use std::time::Instant;

type Target = (String, String, String);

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
        if near_top && self.view.older {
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
