use crate::{
    model::Message,
    state::{PendingSend, SendStage},
};

#[derive(Clone, Debug, PartialEq)]
pub enum Row {
    Message(Message),
    Local(PendingSend),
}

/// Reconcile by receipt identity, never by text: identical messages can be real.
pub fn rows(
    messages: &[Message],
    outbox: &[PendingSend],
    immediate: &[PendingSend],
    account: &str,
    thread: &str,
) -> Vec<Row> {
    let mut rows: Vec<_> = messages.iter().cloned().map(Row::Message).collect();
    for send in outbox.iter().chain(
        immediate
            .iter()
            .filter(|s| !outbox.iter().any(|known| known.key == s.key)),
    ) {
        if send.account != account
            || send.dismissed
            || send.thread != thread
            || (send.stage == SendStage::Accepted && !send.awaiting_history)
            || messages.iter().any(|message| send.matches_message(message))
        {
            continue;
        }
        rows.push(Row::Local(send.clone()));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::SendContent;
    fn pending() -> PendingSend {
        PendingSend::new(
            "account",
            "chat",
            SendContent::Text {
                text: "hello".into(),
            },
            "key".into(),
        )
    }
    fn message(id: &str) -> Message {
        serde_json::from_value(
            serde_json::json!({"id":id,"type":1,"body":"hello","direction":"outgoing"}),
        )
        .unwrap()
    }
    #[test]
    fn immediate_bubble_is_adopted_by_journal_and_replaced_only_by_exact_history_id() {
        let immediate = pending();
        assert_eq!(
            rows(
                &[],
                &[],
                std::slice::from_ref(&immediate),
                "account",
                "chat"
            )
            .len(),
            1
        );
        let mut journal = immediate.clone();
        journal.stage = SendStage::Accepted;
        journal.message_id = Some("confirmed".into());
        assert_eq!(
            rows(
                &[],
                std::slice::from_ref(&journal),
                std::slice::from_ref(&immediate),
                "account",
                "chat"
            ),
            vec![Row::Local(journal.clone())]
        );
        // A different message with the same body must not consume this send.
        assert_eq!(
            rows(
                &[message("different")],
                std::slice::from_ref(&journal),
                &[],
                "account",
                "chat"
            )
            .len(),
            2
        );
        assert_eq!(
            rows(
                &[message("confirmed")],
                &[journal],
                &[immediate],
                "account",
                "chat"
            ),
            vec![Row::Message(message("confirmed"))]
        );
    }
    #[test]
    fn server_identity_reconciles_before_local_history_id_is_available() {
        let mut send = pending();
        send.stage = SendStage::Accepted;
        send.server_id = Some("123".into());
        let mut confirmed = message("history");
        confirmed.server_id = Some("123".into());
        assert_eq!(
            rows(
                std::slice::from_ref(&confirmed),
                std::slice::from_ref(&send),
                &[],
                "account",
                "chat"
            ),
            vec![Row::Message(confirmed.clone())]
        );
        confirmed.server_id = Some("different".into());
        assert_eq!(
            rows(
                std::slice::from_ref(&confirmed),
                std::slice::from_ref(&send),
                &[],
                "account",
                "chat"
            )
            .len(),
            2
        );
        confirmed.server_id = None;
        send.server_id = None;
        assert_eq!(rows(&[confirmed], &[send], &[], "account", "chat").len(), 2);
    }
    #[test]
    fn dismissal_hides_only_the_local_bubble_and_keeps_confirmed_history() {
        let mut send = pending();
        send.stage = SendStage::Uncertain("unknown".into());
        send.dismissed = true;
        assert!(rows(&[], std::slice::from_ref(&send), &[], "account", "chat").is_empty());
        assert_eq!(
            rows(&[message("confirmed")], &[send], &[], "account", "chat"),
            vec![Row::Message(message("confirmed"))]
        );
    }
    #[test]
    fn observed_sends_do_not_reappear_when_history_is_not_loaded() {
        let mut send = pending();
        send.stage = SendStage::Accepted;
        send.awaiting_history = false;
        assert!(rows(&[], &[send], &[], "account", "chat").is_empty());
    }
    #[test]
    fn unresolved_sends_survive_restart_and_stay_scoped_to_their_account_and_chat() {
        let mut send = pending();
        send.stage = SendStage::Uncertain("Lost acknowledgment".into());
        let restored: PendingSend =
            serde_json::from_slice(&serde_json::to_vec(&send).unwrap()).unwrap();
        assert_eq!(
            rows(&[], std::slice::from_ref(&restored), &[], "account", "chat"),
            vec![Row::Local(send)]
        );
        assert!(rows(&[], std::slice::from_ref(&restored), &[], "other", "chat").is_empty());
        assert!(rows(&[], &[restored], &[], "account", "other").is_empty());
    }
}
