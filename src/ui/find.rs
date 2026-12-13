use super::*;
use caseless::Caseless;
use std::{ops::Range, sync::Arc};

#[derive(Clone, Debug, PartialEq, Eq)]
struct Hit {
    id: String,
    field: usize,
    range: Range<usize>,
}

#[derive(Default)]
pub(super) struct Find {
    pub open: bool,
    query: String,
    source: Arc<Vec<Message>>,
    hits: Vec<Hit>,
    current: usize,
    marks: HashMap<String, HashMap<usize, Vec<Range<usize>>>>,
}

// Map every folded byte to its original character, including case-fold
// expansions such as İ. Never use folded offsets to slice the displayed text.
fn ranges(text: &str, query: &str) -> Vec<Range<usize>> {
    if query.is_empty() {
        return Vec::new();
    }
    let mut folded = String::new();
    let mut original = Vec::new();
    for (start, ch) in text.char_indices() {
        for lower in std::iter::once(ch).default_case_fold() {
            original.extend(std::iter::repeat_n(
                start..start + ch.len_utf8(),
                lower.len_utf8(),
            ));
            folded.push(lower);
        }
    }
    let mut result = Vec::new();
    let query: String = query.chars().default_case_fold().collect();
    for (start, found) in folded.match_indices(&query) {
        let range = original[start].start..original[start + found.len() - 1].end;
        if result
            .last()
            .is_none_or(|previous: &Range<usize>| previous.end <= range.start)
        {
            result.push(range);
        }
    }
    result
}

fn fields(message: &Message) -> Vec<String> {
    if message.recall.is_some() || message.is_sticker() || matches!(message.kind, 3 | 43 | 62) {
        return Vec::new();
    }
    if message.kind == 49
        && let Some(link) = &message.link
    {
        return vec![
            link.title.clone().unwrap_or_else(|| "Shared link".into()),
            link.description.clone().unwrap_or_default(),
        ];
    }
    vec![message.display_body()]
}

impl Find {
    fn refresh(&mut self, query: String, messages: &Arc<Vec<Message>>) {
        if self.query == query && Arc::ptr_eq(&self.source, messages) {
            return;
        }
        let selected = (self.query == query)
            .then(|| self.hits.get(self.current).cloned())
            .flatten();
        self.query = query;
        self.source = messages.clone();
        self.hits.clear();
        self.marks.clear();
        if self.open && !self.query.is_empty() {
            for message in messages.iter() {
                for (field, text) in fields(message).iter().enumerate() {
                    self.hits
                        .extend(ranges(text, &self.query).into_iter().map(|range| Hit {
                            id: message.id.clone(),
                            field,
                            range,
                        }));
                }
            }
        }
        for hit in &self.hits {
            self.marks
                .entry(hit.id.clone())
                .or_default()
                .entry(hit.field)
                .or_default()
                .push(hit.range.clone());
        }
        self.current = selected
            .and_then(|selected| {
                self.hits
                    .iter()
                    .position(|hit| *hit == selected)
                    .or_else(|| self.hits.iter().position(|hit| hit.id == selected.id))
            })
            .unwrap_or(0);
    }

    fn step(&mut self, backwards: bool) {
        if !self.hits.is_empty() {
            self.current = if backwards {
                (self.current + self.hits.len() - 1) % self.hits.len()
            } else {
                (self.current + 1) % self.hits.len()
            };
        }
    }
}

impl ChatWindow {
    pub(super) fn open_find(&mut self, _: &OpenFind, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(&self.selection, Selection::Chat(thread) if self.view.selected.as_ref() == Some(thread))
        {
            return;
        }
        self.quote_navigation.cancel();
        log::debug!("Opening conversation text search");
        self.find.open = true;
        self.find.source = Arc::default();
        self.refresh_find(cx);
        self.find_input.read(cx).focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    pub(super) fn close_find(
        &mut self,
        _: &CloseFind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        log::debug!("Closing conversation text search");
        self.find = Find::default();
        self.find_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.input.read(cx).focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    pub(super) fn refresh_find(&mut self, cx: &mut Context<Self>) {
        if self.find.open {
            self.find.refresh(
                self.find_input.read(cx).value().to_string(),
                &self.view.messages,
            );
        }
    }

    pub(super) fn reveal_find(&mut self, cx: &mut Context<Self>) {
        if let Some(hit) = self.find.hits.get(self.find.current)
            && let Some(index) = self
                .rows
                .iter()
                .position(|row| matches!(row, Row::Message(message) if message.id == hit.id))
        {
            self.scroller
                .update(cx, |s, cx| s.scroll_to_item(index, cx));
        }
        cx.notify();
    }

    pub(super) fn find_text(&self, message: &Message, field: usize, text: String) -> StyledText {
        let current = self.find.hits.get(self.find.current);
        let marks = self
            .find
            .marks
            .get(&message.id)
            .and_then(|fields| fields.get(&field))
            .into_iter()
            .flatten()
            .map(|range| {
                let active = current.is_some_and(|hit| {
                    hit.id == message.id && hit.field == field && hit.range == *range
                });
                (
                    range.clone(),
                    HighlightStyle {
                        background_color: Some(
                            rgb(if active { 0x7f6238 } else { 0x494639 }).into(),
                        ),
                        ..Default::default()
                    },
                )
            });
        StyledText::new(text).with_highlights(marks)
    }

    pub(super) fn find_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        if !self.find.open {
            return div().into_any_element();
        }
        div()
            .key_context("ConversationFind")
            .on_action(cx.listener(Self::close_find))
            .on_action(cx.listener(|this, _: &NextFind, _, cx| {
                this.find.step(false);
                this.reveal_find(cx);
            }))
            .on_action(cx.listener(|this, _: &PreviousFind, _, cx| {
                this.find.step(true);
                this.reveal_find(cx);
            }))
            .px_6()
            .py_2()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child("Loaded message text")
            .child(
                div()
                    .flex_1()
                    .min_w(px(100.))
                    .child(Input::new(&self.find_input)),
            )
            .child(format!(
                "{} / {}",
                if self.find.hits.is_empty() {
                    0
                } else {
                    self.find.current + 1
                },
                self.find.hits.len()
            ))
            .child(
                Button::new("find-previous")
                    .ghost()
                    .label("Previous")
                    .disabled(self.find.hits.is_empty())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.find.step(true);
                        this.reveal_find(cx);
                    })),
            )
            .child(
                Button::new("find-next")
                    .ghost()
                    .label("Next")
                    .disabled(self.find.hits.is_empty())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.find.step(false);
                        this.reveal_find(cx);
                    })),
            )
            .child(
                Button::new("find-close")
                    .ghost()
                    .label("Close · Escape")
                    .on_click(
                        cx.listener(|this, _, window, cx| this.close_find(&CloseFind, window, cx)),
                    ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn literal_unicode_ranges() {
        assert_eq!(ranges("ΟΣ ος οσ", "οσ"), vec![0..4, 5..9, 10..14]);
        assert_eq!(ranges("Straße STRASSE", "STRASSE"), vec![0..7, 8..15]);
        assert_eq!(ranges("ß ẞ", "SS"), vec![0..2, 3..6]);
        assert_eq!(ranges("éİ. İ", "i"), vec![2..4, 6..8]);
        assert_eq!(ranges("a.* A.*", ".*"), vec![1..3, 5..7]);
        assert_eq!(ranges("한글 HELLO hello", "Hello"), vec![7..12, 13..18]);
        assert_eq!(ranges("ΟΣ", "ΟΣ"), vec![0..4]);
        assert!(ranges("text", "").is_empty());
    }
    #[::core::prelude::v1::test]
    fn only_displayed_fields_are_searchable() {
        let message: Message = serde_json::from_value(serde_json::json!({
            "id":"link", "type":49, "body":"hidden raw source",
            "link":{"title":"Visible title", "description":"Visible description", "url":"https://hidden.example"}
        })).unwrap();
        assert_eq!(
            fields(&message),
            vec!["Visible title", "Visible description"]
        );
        let mut recalled = message;
        recalled.recall = Some(serde_json::json!({}));
        assert!(fields(&recalled).is_empty());
    }

    #[::core::prelude::v1::test]
    fn cache_preserves_identity_and_excludes_recalled_content() {
        let message = |id: &str, body: &str| {
            serde_json::from_value::<Message>(serde_json::json!({"id":id,"type":1,"body":body}))
                .unwrap()
        };
        let mut find = Find {
            open: true,
            ..Default::default()
        };
        let source = Arc::new(vec![message("a", "hello"), message("b", "HELLO hello")]);
        find.refresh("hello".into(), &source);
        assert_eq!(find.hits.len(), 3);
        find.step(true);
        assert_eq!(find.current, 2);
        let mut next = vec![message("older", "hello")];
        next.extend(source.iter().cloned());
        find.refresh("hello".into(), &Arc::new(next.clone()));
        assert_eq!(find.current, 3);
        // An edit that moves the occurrence keeps the current message selected.
        next[2].body = "prefix hello".into();
        find.refresh("hello".into(), &Arc::new(next.clone()));
        assert_eq!(find.hits[find.current].id, "b");
        assert_eq!(find.hits[find.current].range, 7..12);
        let cached = find.hits.as_ptr();
        let unchanged = find.source.clone();
        find.refresh("hello".into(), &unchanged);
        assert_eq!(find.hits.as_ptr(), cached);
        next[2].recall = Some(serde_json::json!({}));
        find.refresh("hello".into(), &Arc::new(next));
        assert_eq!(find.hits.len(), 2);
        find.step(true);
        assert_eq!(find.current, 1);
    }
}
