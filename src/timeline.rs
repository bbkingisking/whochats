use jiff::{Timestamp, civil::Date, tz::TimeZone};

use crate::{
    model::Message,
    state::{PendingSend, SendStage},
};

#[derive(Clone, Debug, PartialEq)]
pub enum Row {
    Date(Option<Date>),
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

/// Add calendar rows after reconciliation, sorting stably by actual instants.
/// Unknown dates stay together rather than acquiring the current day's label.
pub fn with_dates(rows: Vec<Row>, timezone: &TimeZone) -> Vec<Row> {
    let mut dated: Vec<_> = rows
        .into_iter()
        .filter_map(|row| {
            let instant = match &row {
                Row::Message(message) => message.created_at.parse::<Timestamp>().ok(),
                Row::Local(send) => send
                    .created_at
                    .as_deref()
                    .and_then(|value| value.parse::<Timestamp>().ok()),
                Row::Date(_) => return None,
            };
            Some((instant, row))
        })
        .collect();
    dated.sort_by_key(|(instant, _)| (instant.is_none(), *instant));
    let mut result = Vec::with_capacity(dated.len());
    let mut previous = None;
    for (instant, row) in dated {
        let date = instant.map(|instant| instant.to_zoned_datetime(timezone.clone()).date());
        if previous != Some(date) {
            result.push(Row::Date(date));
            previous = Some(date);
        }
        result.push(row);
    }
    result
}

pub fn date_label(date: Option<Date>, today: Date) -> String {
    match date {
        None => "Date unavailable".into(),
        Some(date) if date == today => "Today".into(),
        Some(date) if today.yesterday().ok() == Some(date) => "Yesterday".into(),
        Some(date) => date.strftime("%A, %-d %B %Y").to_string(),
    }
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
    fn dated_message(id: &str, instant: &str) -> Row {
        let mut message = message(id);
        message.created_at = instant.into();
        Row::Message(message)
    }

    fn dates(rows: &[Row]) -> Vec<Option<Date>> {
        rows.iter()
            .filter_map(|row| match row {
                Row::Date(date) => Some(*date),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn separators_use_local_calendar_dates_through_midnight_and_dst() {
        let timezone = TimeZone::get("America/New_York").unwrap();
        let rows = with_dates(
            vec![
                dated_message("before-midnight", "2026-03-08T04:59:00Z"),
                dated_message("after-midnight", "2026-03-08T05:01:00Z"),
                dated_message("after-clock-change", "2026-03-08T07:01:00Z"),
            ],
            &timezone,
        );
        let yesterday = "2026-03-07".parse::<Date>().unwrap();
        let today = "2026-03-08".parse::<Date>().unwrap();
        assert_eq!(dates(&rows), vec![Some(yesterday), Some(today)]);
        assert_eq!(date_label(Some(yesterday), today), "Yesterday");
        assert_eq!(date_label(Some(today), today), "Today");
        assert_eq!(
            date_label(Some(yesterday), "2026-03-09".parse().unwrap()),
            "Saturday, 7 March 2026"
        );
    }

    #[test]
    fn date_rows_keep_their_identity_across_prepends_and_relative_label_changes() {
        let timezone = TimeZone::UTC;
        let recent = dated_message("recent", "2026-12-12T12:00:00Z");
        let before = with_dates(vec![recent.clone()], &timezone);
        let after = with_dates(
            vec![
                dated_message("older", "2026-12-11T12:00:00Z"),
                dated_message("same-day", "2026-12-12T10:00:00Z"),
                recent,
            ],
            &timezone,
        );
        assert_eq!(before[0], after[2]);
        let date = dates(&before)[0];
        assert_eq!(date_label(date, "2026-12-12".parse().unwrap()), "Today");
        assert_eq!(date_label(date, "2026-12-13".parse().unwrap()), "Yesterday");
        assert_eq!(before[0], after[2]);
    }

    #[test]
    fn dated_pending_rows_sort_stably_and_undated_legacy_rows_are_not_given_today() {
        let timezone = TimeZone::UTC;
        let mut pending = pending().with_created_at(Some("2026-12-11T12:00:00Z".into()));
        let original = Row::Local(pending.clone());
        let rows = with_dates(
            vec![
                dated_message("newer", "2026-12-12T12:00:00Z"),
                original.clone(),
                dated_message("same-time", "2026-12-11T12:00:00Z"),
                Row::Message(message("unknown")),
            ],
            &timezone,
        );
        assert_eq!(rows[1], original);
        assert!(matches!(&rows[2], Row::Message(message) if message.id == "same-time"));
        assert_eq!(
            dates(&rows),
            vec![
                Some("2026-12-11".parse().unwrap()),
                Some("2026-12-12".parse().unwrap()),
                None
            ]
        );
        assert_eq!(
            date_label(None, "2026-12-12".parse().unwrap()),
            "Date unavailable"
        );
        pending.created_at = None;
        let legacy = serde_json::from_value::<PendingSend>({
            let mut value = serde_json::to_value(&pending).unwrap();
            value.as_object_mut().unwrap().remove("created_at");
            value
        })
        .unwrap();
        assert_eq!(legacy.created_at, None);
        assert_eq!(
            dates(&with_dates(vec![Row::Local(legacy)], &timezone)),
            vec![None]
        );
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
