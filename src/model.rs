use serde::{Deserialize, Deserializer};
use serde_json::Value;

/// Video quality accepted by the HTTP send contract.
#[derive(Clone, Copy, Debug, Default, serde::Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VideoSendQuality {
    #[default]
    Normal,
    Original,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub own_username: Option<String>,
    pub id: String,
    #[serde(default)]
    pub authenticated: bool,
    pub connection: String,
}

#[derive(Clone, Debug, Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Chat {
    pub id: String,
    #[serde(default, deserialize_with = "null_default")]
    pub display_name: String,
    #[serde(default, deserialize_with = "null_default")]
    pub unread_count: u64,
    #[serde(default)]
    pub read_state_version: Option<String>,
    #[serde(default)]
    pub muted: Option<bool>,
    pub last_message: Option<Preview>,
}
fn null_default<'de, T: Deserialize<'de> + Default, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}
impl Chat {
    pub fn title(&self) -> &str {
        if self.display_name.is_empty() {
            &self.id
        } else {
            &self.display_name
        }
    }
}
#[derive(Clone, Debug, Deserialize, serde::Serialize)]
pub struct Preview {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub direction: Option<String>,
    #[serde(default)]
    pub text: String,
}
#[derive(Clone, Debug, Deserialize, serde::Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    pub id: String,
    #[serde(default)]
    pub server_id: Option<String>,
    #[serde(default)]
    pub quote: Option<Quote>,
    #[serde(default)]
    pub link: Option<LinkCard>,
    #[serde(default)]
    pub recall: Option<Value>,
    #[serde(default, deserialize_with = "null_default")]
    pub body: String,
    #[serde(default, deserialize_with = "null_default")]
    pub direction: String,
    #[serde(default, deserialize_with = "null_default")]
    pub created_at: String,
    pub sender_id: Option<String>,
    #[serde(rename = "type")]
    pub kind: i64,
    #[serde(default)]
    pub app_message_type: Option<i64>,
}
#[derive(Clone, Debug, Deserialize, serde::Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LinkCard {
    pub title: Option<String>,
    pub description: Option<String>,
    pub url: Option<String>,
    pub source_name: Option<String>,
}
impl LinkCard {
    pub fn site_brand(&self) -> Option<(&'static str, &'static str)> {
        let url = url::Url::parse(self.browser_url()?).ok()?;
        let host = url.host_str()?;
        ["xiaohongshu.com", "xhslink.com"]
            .iter()
            .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
            .then_some(("小红书", "icons/xiaohongshu.png"))
    }

    pub fn browser_url(&self) -> Option<&str> {
        self.url.as_deref().filter(|url| {
            (url.starts_with("https://") || url.starts_with("http://"))
                && !url.chars().any(char::is_control)
        })
    }
}
#[derive(Clone, Debug, Deserialize, serde::Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Quote {
    #[serde(default)]
    pub server_id: Option<String>,
    #[serde(default)]
    pub sender_id: Option<String>,
    #[serde(default)]
    pub sender_name: Option<String>,
    #[serde(default)]
    pub direction: Option<String>,
    #[serde(default)]
    pub embedded_text: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default, rename = "type")]
    pub kind: i64,
}
impl Quote {
    pub fn navigation_id(&self) -> Option<u64> {
        // Media replies carry a server ID and attribution but no embedded excerpt.
        // The hub labels these "missing" even when it resolved the original.
        if self.state.as_deref() == Some("recalled")
            || (self.state.as_deref() == Some("missing")
                && (self.embedded_text.is_some() || self.direction.is_none()))
        {
            return None;
        }
        self.server_id
            .as_deref()?
            .parse::<u64>()
            .ok()
            .filter(|id| *id > 0)
    }

    /// Only resolve against authoritative messages from the same conversation.
    /// Quoted text and sender display names are untrusted embedded previews.
    pub fn matches_original(&self, message: &Message, thread: &str) -> bool {
        self.navigation_id().is_some_and(|id| {
            message
                .server_id
                .as_deref()
                .and_then(|id| id.parse::<u64>().ok())
                == Some(id)
        }) && self.kind == message.kind
            && self
                .direction
                .as_deref()
                .is_none_or(|direction| direction == message.direction)
            && self
                .sender_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .is_none_or(|sender| {
                    message.sender_id.as_deref().or_else(|| {
                        (message.direction == "incoming" && !thread.ends_with("@chatroom"))
                            .then_some(thread)
                    }) == Some(sender)
                })
    }

    pub fn sender(&self) -> &str {
        if self.direction.as_deref() == Some("outgoing") {
            "You"
        } else {
            self.sender_name
                .as_deref()
                .or(self.sender_id.as_deref())
                .unwrap_or("Reply")
        }
    }
    pub fn excerpt(&self) -> &str {
        match self.state.as_deref() {
            Some("recalled") => "Message recalled",
            Some("missing") => "Message unavailable",
            _ => self.embedded_text.as_deref().unwrap_or(match self.kind {
                3 => "Photo",
                34 => "Voice message",
                43 | 62 => "Video",
                47 => "Sticker",
                _ => "Message",
            }),
        }
    }
}
pub fn incoming_sender<'a>(message: &'a Message, thread: Option<&'a str>) -> Option<&'a str> {
    if message.direction == "outgoing" {
        return None;
    }
    message
        .sender_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .or_else(|| {
            // A direct chat identifies its incoming sender; a group identifies only the room.
            thread.filter(|id| !id.ends_with("@chatroom"))
        })
}

impl Message {
    pub fn is_sticker(&self) -> bool {
        self.recall.is_none()
            && (self.kind == 47 || (self.kind == 49 && self.app_message_type == Some(8)))
    }

    pub fn copy_text(&self) -> Option<&str> {
        ((self.kind == 1 || (self.kind == 49 && (self.quote.is_some() || self.link.is_some())))
            && self.recall.is_none()
            && !self.body.is_empty())
        .then_some(self.body.as_str())
    }

    pub fn copy_url(&self) -> Option<&str> {
        if self.kind != 49 || self.app_message_type != Some(5) || self.recall.is_some() {
            return None;
        }
        self.link.as_ref()?.browser_url()
    }

    pub fn reply_reference(&self) -> Option<crate::replies::Reference> {
        let server_id = self.server_id.as_ref()?;
        if !server_id.parse::<u64>().is_ok_and(|id| id > 0)
            || matches!(self.kind, 10000 | 10002)
            || self.recall.is_some()
        {
            return None;
        }
        Some(crate::replies::Reference {
            message_id: self.id.clone(),
            server_id: server_id.clone(),
        })
    }
    pub fn display_body(&self) -> String {
        if self.is_sticker() {
            return "Sticker".into();
        }
        if self.kind == 49 && self.recall.is_none() && self.link.is_some() {
            return self.body.clone();
        }
        match self.kind {
            1 => self.body.clone(),
            3 => "Photo".into(),
            34 => "Voice message".into(),
            43 | 62 => "Video".into(),
            47 => "Sticker".into(),
            49 if self.quote.is_some() => self.body.clone(),
            10000 | 10002 => "System message".into(),
            _ => "Unsupported message · open on your phone".into(),
        }
    }
    pub fn time(&self) -> String {
        self.created_at
            .parse::<jiff::Timestamp>()
            .ok()
            .map(|time| {
                time.to_zoned_datetime(jiff::tz::TimeZone::system())
                    .strftime("%H:%M")
                    .to_string()
            })
            .unwrap_or_default()
    }
    pub fn sent_label(&self) -> Option<String> {
        let time = self.created_at.parse::<jiff::Timestamp>().ok()?;
        Some(
            time.to_zoned_datetime(jiff::tz::TimeZone::system())
                .strftime("Sent %B %-d at %-I:%M %p")
                .to_string(),
        )
    }
}
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Page<T> {
    pub items: Vec<T>,
    pub next_cursor: Option<String>,
}

/// Catalog pagination retains a list of IDs. A resource can disappear
/// between pages, even though its position in that list is still occupied.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogPage<T> {
    pub items: Vec<CatalogItem<T>>,
    pub next_cursor: Option<String>,
    pub as_of_event_cursor: Option<String>,
    pub view_expires_at: Option<i64>,
    pub source_generation: Option<String>,
    pub coverage: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum CatalogItem<T> {
    Removed {
        id: String,
        #[serde(deserialize_with = "deleted_marker")]
        deleted: bool,
        version: String,
    },
    Resource(T),
}

fn deleted_marker<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    if bool::deserialize(deserializer)? {
        Ok(true)
    } else {
        Err(serde::de::Error::custom("resource is not deleted"))
    }
}

impl<T> CatalogPage<T> {
    pub fn partial(&self) -> bool {
        self.coverage.as_ref().and_then(|c| c["partial"].as_bool()) == Some(true)
    }
}

/// A point lookup updates fields, never the position of a message.
pub fn update_message(current: &mut [Message], message: Message) {
    if let Some(old) = current.iter_mut().find(|old| old.id == message.id) {
        *old = message;
    }
}

pub fn send_outcome(value: &Value) -> Option<&str> {
    let state = value.get("state").and_then(Value::as_str);
    // Sticker jobs finish as available; a downloaded asset alone is not a send.
    if state == Some("available")
        && value["kind"] == "sticker_send"
        && value
            .pointer("/result/serverAcceptance")
            .and_then(Value::as_str)
            == Some("accepted")
    {
        return Some("accepted");
    }
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_identity_uses_server_id_and_authoritative_metadata_never_preview_text() {
        let quote: Quote = serde_json::from_value(serde_json::json!({
            "serverId":"123", "type":1, "senderId":"peer", "direction":"incoming",
            "embeddedText":"forged or stale preview", "state":"embedded"
        }))
        .unwrap();
        let mut original: Message = serde_json::from_value(serde_json::json!({
            "id":"local-id", "serverId":"123", "type":1, "senderId":"peer", "direction":"incoming", "body":"actual content"
        })).unwrap();
        assert!(quote.matches_original(&original, "peer"));
        original.sender_id = Some("other".into());
        assert!(!quote.matches_original(&original, "peer"));
        original.sender_id = None;
        assert!(quote.matches_original(&original, "peer"));
        assert!(!quote.matches_original(&original, "group@chatroom"));
        original.sender_id = Some("peer".into());
        original.server_id = Some("124".into());
        assert!(!quote.matches_original(&original, "peer"));
        for id in ["0", "-1", "not-an-id", "18446744073709551616"] {
            let mut invalid = quote.clone();
            invalid.server_id = Some(id.into());
            assert!(invalid.navigation_id().is_none());
        }
        for state in ["missing", "recalled"] {
            let mut unavailable = quote.clone();
            unavailable.state = Some(state.into());
            assert!(unavailable.navigation_id().is_none());
            assert!(!unavailable.excerpt().contains("forged"));
        }
    }
    fn message(id: &str, time: &str, body: &str) -> Message {
        Message {
            id: id.into(),
            server_id: None,
            quote: None,
            link: None,
            recall: None,
            body: body.into(),
            created_at: time.into(),
            direction: "incoming".into(),
            sender_id: None,
            kind: 1,
            app_message_type: None,
        }
    }
    #[test]
    fn point_update_keeps_position() {
        let mut old = vec![message("b", "", "old"), message("a", "", "first")];
        update_message(&mut old, message("b", "", "recalled"));
        assert_eq!(old[0].body, "recalled");
        assert_eq!(old[1].id, "a");
    }
    #[test]
    fn quote_contract_uses_embedded_text_and_never_resurrects_recalled_content() {
        let mut message: Message = serde_json::from_value(serde_json::json!({"id":"reply","type":49,"body":"Answer","quote":{"type":1,"embeddedText":"Original","direction":"outgoing","state":"embedded"}})).unwrap();
        assert_eq!(message.display_body(), "Answer");
        let quote = message.quote.as_mut().unwrap();
        assert_eq!(quote.excerpt(), "Original");
        assert_eq!(quote.sender(), "You");
        quote.state = Some("recalled".into());
        assert_eq!(quote.excerpt(), "Message recalled");
        quote.state = None;
        assert_eq!(quote.excerpt(), "Original");
        message.server_id = Some("123".into());
        assert!(message.reply_reference().is_some());
        message.recall = Some(serde_json::json!({"status":"recalled"}));
        assert!(message.reply_reference().is_none());
    }
    #[test]
    fn shared_cards_preserve_text_and_only_open_web_urls() {
        let mut m: Message = serde_json::from_value(serde_json::json!({
            "id":"share", "type":49, "body":"[Link] Video\nhttps://example.com/watch?a=1&b=2",
            "link":{"title":"Video", "description":"A & B", "url":"https://example.com/watch?a=1&b=2"}
        })).unwrap();
        assert_eq!(m.display_body(), m.body);
        assert_eq!(
            m.link.as_ref().unwrap().browser_url(),
            Some("https://example.com/watch?a=1&b=2")
        );
        m.link.as_mut().unwrap().url = Some("file:///tmp/private".into());
        assert!(m.link.as_ref().unwrap().browser_url().is_none());
        m.recall = Some(serde_json::json!({"status":"recalled"}));
        assert!(!m.display_body().contains("https://"));
    }
    #[test]
    fn copy_url_requires_an_active_subtype_five_card_and_preserves_query() {
        let url = "https://www.xiaohongshu.com/discovery/item/test?source=share&lang=zh";
        let mut message: Message = serde_json::from_value(serde_json::json!({
            "id": "share", "type": 49, "appMessageType": 5,
            "link": {"url": url}
        }))
        .unwrap();
        assert_eq!(message.copy_url(), Some(url));
        assert_eq!(
            message.link.as_ref().unwrap().site_brand().unwrap().0,
            "小红书"
        );
        for subtype in [3, 4, 51] {
            message.app_message_type = Some(subtype);
            assert!(message.copy_url().is_none());
        }
        message.app_message_type = Some(5);
        message.recall = Some(serde_json::json!({}));
        assert!(message.copy_url().is_none());
        message.recall = None;
        for url in [
            "file:///tmp/private",
            "https://xiaohongshu.com.evil.example",
            "https://xiaohongshu.com@evil.example",
        ] {
            message.link.as_mut().unwrap().url = Some(url.into());
            assert!(message.link.as_ref().unwrap().site_brand().is_none());
        }
    }

    #[test]
    fn shared_stickers_use_the_sticker_renderer_without_classifying_other_cards() {
        for (kind, subtype, expected) in [
            (47, None, true),
            (49, Some(8), true),
            (49, Some(6), false),
            (49, None, false),
        ] {
            let mut m: Message = serde_json::from_value(serde_json::json!({
                "id":"shared", "type":kind, "appMessageType":subtype
            }))
            .unwrap();
            assert_eq!(m.is_sticker(), expected);
            if expected {
                assert_eq!(m.display_body(), "Sticker");
            }
            m.recall = Some(serde_json::json!({"status":"recalled"}));
            assert!(!m.is_sticker());
        }
    }
    #[test]
    fn unsupported_content_never_leaks_raw_protocol_xml_into_the_timeline() {
        let mut m = message("a", "", "<msg><secret>raw</secret></msg>");
        m.kind = 49;
        assert!(!m.display_body().contains("<msg>"));
    }
}
