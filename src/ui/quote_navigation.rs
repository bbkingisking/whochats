use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Instant;
use whochats::model::Quote;

const MAX_PAGES: usize = 12;
const SEEK_TIMEOUT: Duration = Duration::from_secs(30);
const FLASH_TIME: Duration = Duration::from_secs(2);

struct Seek {
    source: String,
    quote: Quote,
    pages: usize,
    waiting: Option<String>,
    started: Instant,
    active: Arc<AtomicBool>,
}

impl Drop for Seek {
    fn drop(&mut self) {
        // A queued or in-flight page may finish, but must not change history.
        self.active.store(false, Ordering::Release);
    }
}

#[derive(Default)]
pub(super) struct Navigation {
    scope: Option<(String, String)>,
    seek: Option<Seek>,
    unavailable: HashMap<String, &'static str>,
    flash: Option<(String, Instant)>,
    seek_timer: Option<Task<()>>,
    flash_timer: Option<Task<()>>,
}

impl Navigation {
    pub(super) fn is_seeking(&self) -> bool {
        self.seek.is_some()
    }

    pub(super) fn cancel(&mut self) -> bool {
        self.seek_timer.take();
        self.seek.take().is_some()
    }

    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }

    pub(super) fn is_highlighted(&self, id: &str) -> bool {
        self.flash.as_ref().is_some_and(|(target, _)| target == id)
    }
}

/// Where message rows and the history viewport were last painted. Each
/// viewport prepaint starts a frame; rows painted before it are stale. This
/// keeps quote jumps from scrolling a fully visible original without asking
/// the scroller for its private list state.
#[derive(Default)]
pub(super) struct RowGeometry {
    frame: u64,
    viewport: Option<Bounds<Pixels>>,
    rows: HashMap<String, (u64, Bounds<Pixels>)>,
}

pub(super) type SharedGeometry = std::rc::Rc<std::cell::RefCell<RowGeometry>>;

impl RowGeometry {
    /// Record the viewport; it must be prepainted before the rows.
    pub(super) fn viewport(geometry: &SharedGeometry) -> impl IntoElement {
        let geometry = geometry.clone();
        canvas(
            move |bounds, _, _| {
                let mut geometry = geometry.borrow_mut();
                geometry.frame += 1;
                geometry.viewport = Some(bounds);
                let frame = geometry.frame;
                geometry
                    .rows
                    .retain(|_, (painted, _)| *painted + 1 >= frame);
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full()
    }

    pub(super) fn row(geometry: &SharedGeometry, id: String) -> impl IntoElement {
        let geometry = geometry.clone();
        canvas(
            move |bounds, _, _| {
                let mut geometry = geometry.borrow_mut();
                let frame = geometry.frame;
                geometry.rows.insert(id, (frame, bounds));
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full()
    }

    /// None when the row was not painted in the latest frame.
    pub(super) fn is_fully_visible(&self, id: &str) -> Option<bool> {
        let viewport = self.viewport?;
        let (frame, bounds) = self.rows.get(id)?;
        (*frame == self.frame).then(|| {
            viewport.size.height > px(0.)
                && bounds.top() >= viewport.top()
                && bounds.bottom() <= viewport.bottom()
        })
    }
}

enum Resolution<'a> {
    Found(&'a Message),
    Unavailable,
    Unknown,
}

fn resolve<'a>(quote: &Quote, messages: &'a [Message], thread: &str) -> Resolution<'a> {
    let Some(server_id) = quote.navigation_id() else {
        return Resolution::Unavailable;
    };
    // Recall normalization may replace the original type/sender. Its identity
    // still revokes a stale embedded excerpt, even when full matching fails.
    if messages.iter().any(|message| {
        message.recall.is_some()
            && message
                .server_id
                .as_deref()
                .and_then(|id| id.parse::<u64>().ok())
                == Some(server_id)
    }) {
        return Resolution::Unavailable;
    }
    let mut matching = messages
        .iter()
        .filter(|message| quote.matches_original(message, thread));
    let Some(message) = matching.next() else {
        return Resolution::Unknown;
    };
    if matching.next().is_some() || message.recall.is_some() {
        Resolution::Unavailable
    } else {
        Resolution::Found(message)
    }
}

impl ChatWindow {
    pub(super) fn quoted_preview(
        &self,
        message: &Message,
        quote: &Quote,
        cx: &Context<Self>,
    ) -> AnyElement {
        let resolved = resolve(
            quote,
            &self.view.messages,
            self.view.selected.as_deref().unwrap_or(""),
        );
        // A later manual history load can resolve a previously bounded lookup.
        let unavailable = if matches!(resolved, Resolution::Found(_)) {
            None
        } else {
            self.quote_navigation.unavailable.get(&message.id).copied()
        };
        let unavailable = unavailable.or_else(|| {
            matches!(resolved, Resolution::Unavailable).then_some(
                if quote.state.as_deref() == Some("recalled")
                    || self.view.messages.iter().any(|message| {
                        quote.matches_original(message, self.view.selected.as_deref().unwrap_or(""))
                            && message.recall.is_some()
                    })
                {
                    "Message recalled"
                } else {
                    "Original unavailable"
                },
            )
        });
        let source = message.id.clone();
        let account = self.view.account.as_ref().map(|account| account.id.clone());
        let thread = self.view.selected.clone();
        let original = match resolved {
            Resolution::Found(message) if quote.embedded_text.is_none() => {
                Some(message.display_body())
            }
            _ => None,
        };
        let preview = quote_block(
            quote.sender(),
            unavailable
                .or(original.as_deref())
                .unwrap_or_else(|| quote.excerpt()),
        );
        div()
            .id(SharedString::from(format!("quote-jump-{}", message.id)))
            .debug_selector({
                let id = message.id.clone();
                move || format!("quote-jump-{id}")
            })
            .min_w_0()
            .max_w_full()
            .when(unavailable.is_none(), |preview| {
                preview
                    .role(Role::Button)
                    .aria_label("Jump to original message")
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        if this.view.account.as_ref().map(|a| &a.id) == account.as_ref()
                            && this.view.selected == thread
                        {
                            this.begin_quote_navigation(&source, window, cx);
                        }
                    }))
            })
            .child(preview)
            .into_any_element()
    }

    fn begin_quote_navigation(
        &mut self,
        source: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(account) = self.view.account.as_ref() else {
            return;
        };
        let Some(thread) = self.view.selected.as_ref() else {
            return;
        };
        let Some(quote) = self
            .view
            .messages
            .iter()
            .find(|message| message.id == source && message.recall.is_none())
            .and_then(|message| message.quote.clone())
        else {
            return;
        };
        if !self.quote_navigation.is_seeking() {
            self.quote_return_focus = window.focused(cx);
        }
        self.quote_focus.focus(window, cx);
        self.quote_navigation.cancel();
        self.quote_navigation.scope = Some((account.id.clone(), thread.clone()));
        self.quote_navigation.unavailable.remove(source);
        self.quote_navigation.seek = Some(Seek {
            source: source.into(),
            quote,
            pages: 0,
            waiting: None,
            started: Instant::now(),
            active: Arc::new(AtomicBool::new(true)),
        });
        let active = self.quote_navigation.seek.as_ref().unwrap().active.clone();
        self.quote_navigation.seek_timer = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(SEEK_TIMEOUT).await;
            if active.load(Ordering::Acquire) {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.advance_quote_navigation(window, cx)
                });
            }
        }));
        self.advance_quote_navigation(window, cx);
        cx.notify();
    }

    pub(super) fn advance_quote_navigation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.advance_quote_navigation_inner(cx);
        if !self.quote_navigation.is_seeking() {
            if window.focused(cx).as_ref() == Some(&self.quote_focus) {
                if let Some(focus) = self.quote_return_focus.take() {
                    focus.focus(window, cx);
                } else {
                    self.input.read(cx).focus_handle(cx).focus(window, cx);
                }
            } else {
                self.quote_return_focus = None;
            }
        }
    }

    fn advance_quote_navigation_inner(&mut self, cx: &mut Context<Self>) {
        let scope = self
            .view
            .account
            .as_ref()
            .zip(self.view.selected.as_ref())
            .map(|(account, thread)| (account.id.clone(), thread.clone()));
        if self.quote_navigation.scope.is_some() && self.quote_navigation.scope != scope {
            self.quote_navigation.reset();
            cx.notify();
            return;
        }
        if self
            .quote_navigation
            .flash
            .as_ref()
            .is_some_and(|(_, since)| since.elapsed() >= FLASH_TIME)
        {
            self.quote_navigation.flash = None;
            cx.notify();
        }
        let Some(mut seek) = self.quote_navigation.seek.take() else {
            return;
        };
        let Some((account, thread)) = scope else {
            return;
        };
        // Revalidate the source after updates/recalls; embedded content never
        // becomes an authoritative original merely because it was clicked.
        if !self.view.messages.iter().any(|message| {
            message.id == seek.source
                && message.recall.is_none()
                && message.quote.as_ref() == Some(&seek.quote)
        }) {
            cx.notify();
            return;
        }
        match resolve(&seek.quote, &self.view.messages, &thread) {
            Resolution::Found(message) => {
                let id = message.id.clone();
                if let Some(index) = self
                    .rows
                    .iter()
                    .position(|row| matches!(row, Row::Message(message) if message.id == id))
                {
                    if self.row_geometry.borrow().is_fully_visible(&id) != Some(true) {
                        self.scroller.update(cx, |scroller, cx| {
                            scroller.scroll_to_item(index, cx);
                        });
                    }
                    let flash = (id, Instant::now());
                    self.quote_navigation.flash = Some(flash.clone());
                    self.quote_navigation.flash_timer = Some(cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(FLASH_TIME).await;
                        let _ = this.update(cx, |this, cx| {
                            if this.quote_navigation.flash.as_ref() == Some(&flash) {
                                this.quote_navigation.flash = None;
                                cx.notify();
                            }
                        });
                    }));
                }
                cx.notify();
                return;
            }
            Resolution::Unavailable => {
                self.quote_navigation
                    .unavailable
                    .insert(seek.source.clone(), "Original unavailable");
                cx.notify();
                return;
            }
            Resolution::Unknown => {}
        }
        if seek.started.elapsed() >= SEEK_TIMEOUT {
            self.quote_navigation.unavailable.insert(
                seek.source.clone(),
                "Original not found within the search limit",
            );
            cx.notify();
            return;
        }
        if let Some(request) = &seek.waiting {
            match self.view.quote_page.as_ref() {
                Some((completed, error)) if completed == request => {
                    if error.is_some() {
                        self.quote_navigation.unavailable.insert(
                            seek.source.clone(),
                            "Original unavailable; history could not be loaded",
                        );
                        cx.notify();
                        return;
                    }
                    seek.waiting = None;
                }
                _ => {
                    self.quote_navigation.seek = Some(seek);
                    return;
                }
            }
        }
        if !self.view.older || seek.pages >= MAX_PAGES {
            self.quote_navigation.unavailable.insert(
                seek.source.clone(),
                if self.view.older {
                    "Original not found within the search limit"
                } else {
                    "Original unavailable"
                },
            );
            cx.notify();
            return;
        }
        let Some(before) = self.view.messages.first().map(|message| message.id.clone()) else {
            return;
        };
        let request = Uuid::new_v4().to_string();
        if self.command(Command::QuotePage {
            account,
            thread,
            before,
            request: request.clone(),
            active: seek.active.clone(),
        }) {
            seek.pages += 1;
            seek.waiting = Some(request);
            self.quote_navigation.seek = Some(seek);
        }
    }

    pub(super) fn quote_navigation_status(&self, cx: &Context<Self>) -> AnyElement {
        let Some(seek) = &self.quote_navigation.seek else {
            return div().into_any_element();
        };
        div()
            .px_6()
            .py_2()
            .flex()
            .items_center()
            .justify_between()
            .child(format!(
                "Finding original message… ({}/{MAX_PAGES} pages)",
                seek.pages
            ))
            .child(
                Button::new("cancel-quote-navigation")
                    .ghost()
                    .label("Cancel · Escape")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.quote_navigation.cancel();
                        cx.notify();
                    })),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;

    #[gpui_kit::test]
    fn quote_original_scrolls_only_when_not_fully_visible(cx: &mut TestAppContext) {
        use gpui_kit::component::Root;
        use std::{cell::RefCell, rc::Rc, sync::mpsc};
        let directory = tempfile::tempdir().unwrap();
        let (_updates, updates) = whochats::worker::updates::channel(8);
        cx.update(|cx| {
            crate::fonts::init(cx).unwrap();
            gpui_kit::init(cx);
            whochats::theme::install(cx);
            crate::notifications::init(cx);
            super::super::lifecycle::init(updates.listener(), cx);
            crate::settings::install(
                crate::settings::Preferences::open(directory.path().join("settings.yaml")).unwrap(),
                cx,
            );
        });
        let (commands, _requests) = mpsc::sync_channel(64);
        let created = Rc::new(RefCell::new(None));
        let captured = created.clone();
        let (_root, window) = cx.add_window_view(move |window, cx| {
            let chat = cx.new(|cx| {
                let mut chat = ChatWindow::new(Connection { commands, updates, drafts: Default::default() }, window, cx);
                chat.selection = Selection::Chat("chat".into());
                chat.view.account = Some(whochats::model::Account { own_username: None, id: "fixture".into(), authenticated: true, connection: "online".into() });
                chat.view.selected = Some("chat".into());
                chat.view.messages = Arc::new((0..40).map(|i| {
                    let mut value = serde_json::json!({"id":format!("message-{i}"),"serverId":format!("{}",i+1),"type":1,"body":format!("Message {i}"),"direction":"incoming"});
                    if i == 11 { value["quote"] = serde_json::json!({"serverId":"11","type":1,"embeddedText":"Message 10"}); }
                    serde_json::from_value(value).unwrap()
                }).collect());
                chat.sync_rows(true, cx);
                chat
            });
            *captured.borrow_mut() = Some(chat.clone());
            Root::new(chat, window, cx)
        });
        let chat = created.borrow_mut().take().unwrap();
        let redraw = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        redraw(window);
        for offset in [px(0.), px(17.)] {
            window.update(|_, cx| {
                chat.update(cx, |chat, cx| {
                    let index = chat
                        .rows
                        .iter()
                        .position(|row| matches!(row, Row::Message(m) if m.id == "message-10"))
                        .unwrap();
                    chat.scroller.update(cx, |state, cx| {
                        state.scroll_to_offset(
                            ListOffset {
                                item_ix: index,
                                offset_in_item: offset,
                            },
                            cx,
                        );
                    });
                })
            });
            redraw(window);
            let before =
                window.update(|_, cx| chat.read(cx).scroller.read(cx).logical_scroll_top());
            let preview = window.debug_bounds("quote-jump-message-11").unwrap();
            window.simulate_click(preview.center(), Modifiers::default());
            redraw(window);
            window.update(|_, cx| {
                let chat = chat.read(cx);
                let after = chat.scroller.read(cx).logical_scroll_top();
                assert_eq!(after.item_ix, before.item_ix);
                assert_eq!(after.offset_in_item, px(0.));
                assert!(chat.quote_navigation.is_highlighted("message-10"));
            });
        }
        // Point the same visible quote at an original above the viewport.
        window.update(|_, cx| {
            chat.update(cx, |chat, cx| {
                Arc::make_mut(&mut chat.view.messages)[11]
                    .quote
                    .as_mut()
                    .unwrap()
                    .server_id = Some("1".into());
                chat.sync_rows(false, cx);
                cx.notify();
            })
        });
        redraw(window);
        let preview = window.debug_bounds("quote-jump-message-11").unwrap();
        window.simulate_click(preview.center(), Modifiers::default());
        redraw(window);
        window.update(|_, cx| {
            let chat = chat.read(cx);
            assert!(chat.quote_navigation.is_highlighted("message-0"));
            let index = chat
                .rows
                .iter()
                .position(|row| matches!(row, Row::Message(m) if m.id == "message-0"))
                .unwrap();
            assert_eq!(chat.scroller.read(cx).logical_scroll_top().item_ix, index);
        });
    }

    #[::core::prelude::v1::test]
    fn quote_resolution_rejects_recalled_and_ambiguous_originals() {
        let quote: Quote = serde_json::from_value(
            serde_json::json!({"serverId":"123","type":1,"state":"embedded"}),
        )
        .unwrap();
        let mut original: Message =
            serde_json::from_value(serde_json::json!({"id":"original","serverId":"123","type":1}))
                .unwrap();
        assert!(matches!(
            resolve(&quote, &[original.clone()], "chat"),
            Resolution::Found(_)
        ));
        assert!(matches!(resolve(&quote, &[], "chat"), Resolution::Unknown));
        let mut duplicate = original.clone();
        duplicate.id = "another".into();
        assert!(matches!(
            resolve(&quote, &[original.clone(), duplicate], "chat"),
            Resolution::Unavailable
        ));
        original.recall = Some(serde_json::json!({"state":"recalled"}));
        original.kind = 10000;
        assert!(matches!(
            resolve(&quote, &[original], "chat"),
            Resolution::Unavailable
        ));
    }

    #[::core::prelude::v1::test]
    fn cancelling_invalidates_in_flight_page_tokens() {
        let active = Arc::new(AtomicBool::new(true));
        let mut navigation = Navigation::default();
        let quote = serde_json::from_value(serde_json::json!({"serverId":"123","type":1})).unwrap();
        navigation.seek = Some(Seek {
            source: "source".into(),
            quote,
            pages: 1,
            waiting: Some("request".into()),
            started: Instant::now(),
            active: active.clone(),
        });
        assert!(navigation.cancel());
        assert!(!active.load(Ordering::Acquire));
        assert!(!navigation.cancel());
    }
}
