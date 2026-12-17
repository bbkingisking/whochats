use super::*;
use gpui_kit::component::{ActiveTheme, popover::Popover};
use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    rc::Rc,
    sync::{Arc, Mutex},
    time::Instant,
};
use whochats::stickers::{Collection, ImageKey, ImageLoad, ImageTarget, Library, StickerDraft};

const GRID_COLUMNS: usize = 4;
const CELL_WIDTH: f32 = 80.;
const GRID_GAP: f32 = 8.;
const PANEL_WIDTH: f32 =
    GRID_COLUMNS as f32 * CELL_WIDTH + (GRID_COLUMNS - 1) as f32 * GRID_GAP + 16. + 2.;

#[derive(Default)]
enum Panel {
    #[default]
    Closed,
    Open {
        collection: String,
    },
}
// Keep one GPUI representation per decoded allocation across message aliases.
#[derive(Clone)]
struct PixelRef(Arc<whochats::stickers::Pixels>);
impl PartialEq for PixelRef {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for PixelRef {}
impl std::hash::Hash for PixelRef {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::ptr::hash(Arc::as_ptr(&self.0), state)
    }
}
enum Visual {
    Still(Arc<RenderImage>),
    Animation(Arc<StickerAnimation>),
}
#[derive(Default)]
pub(super) struct StickerUi {
    panel: Panel,
    scroll: UniformListScrollHandle,
    visuals: HashMap<PixelRef, Visual>,
    requested: Mutex<HashSet<ImageKey>>,
    hovered: Option<(whochats::stickers::StickerSource, Instant)>,
    pub(super) pane_bounds: Option<Bounds<Pixels>>,
    pub(super) composer_bounds: Option<Bounds<Pixels>>,
    trigger_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
}
struct StickerAnimation {
    frames: Vec<Arc<RenderImage>>,
    timeline: whochats::animation::Timeline,
    started: Instant,
}
#[derive(IntoElement)]
struct AnimatedSticker {
    animation: Arc<StickerAnimation>,
    id: SharedString,
    edge: f32,
    started: Instant,
}
impl RenderOnce for AnimatedSticker {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        // This papers over an upstream GPUI 0.3.14 bug: animated img advances
        // only one frame per redraw while retaining all missed playback time.
        // Hidden windows can resume with a backlog and visibly fast-forward.
        // Give GPUI single-frame images and choose the current frame ourselves.
        let reduced_motion = cx.reduce_motion();
        let frame = if reduced_motion {
            0
        } else {
            self.animation.timeline.frame_at(self.started.elapsed())
        };
        if window.is_window_active() && !reduced_motion {
            window.request_animation_frame();
        }
        img(self.animation.frames[frame].clone())
            .id(self.id)
            .w(px(self.edge))
            .max_w_full()
            .h(px(self.edge))
            .object_fit(ObjectFit::Contain)
    }
}
impl StickerUi {
    pub fn close(&mut self) {
        self.panel = Panel::Closed;
        self.hovered = None;
    }
    pub fn update_images(&mut self, snapshot: &Snapshot) {
        // Misses stay pending until the normal worker takes over.
        if !snapshot.reading_startup_images()
            && let Ok(mut requested) = self.requested.lock()
        {
            requested.retain(|key| snapshot.sticker_images.contains_key(key));
        }
        let mut current = HashSet::new();
        for load in snapshot.sticker_images.values() {
            let ImageLoad::Ready(image) = load else {
                continue;
            };
            let source = PixelRef(image.pixels.clone());
            current.insert(source.clone());
            self.visuals.entry(source).or_insert_with(|| {
                if image.frames.len() > 1 {
                    Visual::Animation(Arc::new(StickerAnimation {
                        timeline: whochats::animation::Timeline::new(
                            image
                                .frames
                                .iter()
                                .map(|frame| Duration::from(frame.delay(0))),
                        ),
                        frames: image.frames.clone(),
                        started: Instant::now(),
                    }))
                } else {
                    Visual::Still(image.frames[0].clone())
                }
            });
        }
        self.visuals.retain(|source, _| current.contains(source));
    }
}
impl ChatWindow {
    fn visual(&self, key: &ImageKey) -> Option<&Visual> {
        let ImageLoad::Ready(image) = self.view.sticker_images.get(key)? else {
            return None;
        };
        image.touch();
        self.stickers.visuals.get(&PixelRef(image.pixels.clone()))
    }
    pub(super) fn rendered_still(&self, key: &ImageKey) -> Option<Arc<RenderImage>> {
        match self.visual(key)? {
            Visual::Still(image) => Some(image.clone()),
            Visual::Animation(animation) => Some(animation.frames[0].clone()),
        }
    }

    pub(super) fn image_key(&self, target: ImageTarget, animated: bool) -> Option<ImageKey> {
        Some(ImageKey {
            account: self.view.account.as_ref()?.id.clone(),
            target,
            animated,
        })
    }
    pub(super) fn request_sticker_image(&self, key: &ImageKey) {
        if self.view.sticker_images.contains_key(key) {
            return;
        }
        if let Ok(mut requested) = self.stickers.requested.lock()
            && requested.insert(key.clone())
            && !self.view.request_startup_image(key)
            && self
                .tx
                .try_send(Command::StickerImage(key.clone()))
                .is_err()
        {
            requested.remove(key);
        }
    }
    fn sticker_visual(&self, key: &ImageKey, edge: f32) -> AnyElement {
        self.sticker_visual_started(key, edge, None)
    }
    fn sticker_visual_started(
        &self,
        key: &ImageKey,
        edge: f32,
        started: Option<Instant>,
    ) -> AnyElement {
        self.request_sticker_image(key);
        let visual = self.visual(key);
        if let Some(Visual::Animation(animation)) = visual {
            AnimatedSticker {
                animation: animation.clone(),
                id: SharedString::from(format!("sticker-image-{key:?}")),
                edge,
                started: started.map_or(animation.started, |start| start.max(animation.started)),
            }
            .into_any_element()
        } else if let Some(Visual::Still(image)) = visual {
            img(image.clone())
                .id(SharedString::from(format!("sticker-image-{key:?}")))
                .w(px(edge))
                .max_w_full()
                .h(px(edge))
                .object_fit(ObjectFit::Contain)
                .into_any_element()
        } else if key.animated
            && let Some(image) = self.rendered_still(&ImageKey {
                animated: false,
                ..key.clone()
            })
        {
            img(image.clone())
                .w(px(edge))
                .max_w_full()
                .h(px(edge))
                .object_fit(ObjectFit::Contain)
                .into_any_element()
        } else {
            let label = match self.view.sticker_images.get(key) {
                Some(ImageLoad::Failed(_)) => "Unavailable",
                _ => "Loading…",
            };
            div()
                .size(px(edge))
                .max_w_full()
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .text_color(colors().muted)
                .child(label)
                .into_any_element()
        }
    }
    fn sticker_boundary(&self, gap: Pixels) -> Option<Bounds<Pixels>> {
        let pane = self.stickers.pane_bounds?;
        let composer = self.stickers.composer_bounds?;
        Some(Bounds::from_corners(
            pane.origin + point(gap, gap),
            point(
                (pane.right() - gap).max(pane.left() + gap),
                (composer.top() - gap).max(pane.top() + gap),
            ),
        ))
    }
    pub(super) fn sticker_popover(&self, disabled: bool, cx: &Context<Self>) -> Popover {
        let owner = cx.entity().downgrade();
        let trigger_bounds = self.stickers.trigger_bounds.clone();
        let open = matches!(self.stickers.panel, Panel::Open { .. });
        let accent = colors().selected_message;
        Popover::new("sticker-popover")
            .anchor(Anchor::BottomCenter)
            .when_some(
                self.sticker_boundary(cx.theme().font_size * 0.25),
                |popover, boundary| popover.boundary(boundary),
            )
            .p_0()
            .border_1()
            .border_color(colors().border)
            .bg(colors().panel)
            .open(open)
            .on_open_change(cx.listener(move |this, open, _, cx| {
                if *open && !disabled {
                    log::debug!("Opening sticker popover");
                    this.stickers.scroll.scroll_to_item(0, ScrollStrategy::Top);
                    this.stickers.panel = Panel::Open {
                        collection: "saved".into(),
                    };
                    this.command(Command::StickerCollection("saved".into()));
                } else {
                    log::debug!("Closing sticker popover");
                    this.stickers.close();
                }
                cx.notify();
            }))
            .trigger(
                Button::new("stickers-toggle")
                    .debug_selector(|| "sticker-trigger".into())
                    .icon(gpui_kit::assets::IconName::Sticker)
                    .ghost()
                    .when(open, |button| button.bg(accent))
                    .on_prepaint(move |bounds, _, _| trigger_bounds.set(Some(bounds)))
                    .w(px(40.))
                    .h(px(40.))
                    .text_color(colors().muted)
                    .tooltip("Stickers")
                    .accessibility_label("Stickers")
                    .disabled(disabled),
            )
            .content(move |_, window, cx| {
                owner
                    .update(cx, |this, cx| this.sticker_panel(window, cx))
                    .unwrap_or_else(|_| div().into_any_element())
            })
    }
    fn choose_collection(&mut self, id: String, cx: &mut Context<Self>) {
        log::debug!("Switching sticker collection");
        self.stickers.hovered = None;
        self.stickers.scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.stickers.panel = Panel::Open {
            collection: id.clone(),
        };
        self.command(Command::StickerCollection(id));
        cx.notify();
    }
    fn send_sticker(&mut self, draft: StickerDraft, cx: &mut Context<Self>) {
        let Selection::Chat(thread) = &self.selection else {
            return;
        };
        let Some(account) = self.view.account.as_ref() else {
            return;
        };
        if self.view.selected.as_ref() != Some(thread)
            || !account.authenticated
            || account.connection != "online"
        {
            return;
        }
        let account = account.id.clone();
        let reply = self.replies.get(thread).cloned();
        if self
            .view
            .local
            .outbox
            .iter()
            .chain(&self.immediate)
            .any(|send| {
                &send.thread == thread
                    && !send.dismissed
                    && send.account == account
                    && send.content.sticker() == Some(&draft.source)
                    && send.content.reply().map(|d| &d.reference)
                        == reply.as_ref().map(|d| &d.reference)
                    && (send.stage.in_progress() || matches!(send.stage, SendStage::Uncertain(_)))
            })
        {
            self.notice =
                Some("This sticker has an unresolved send. Check its outcome first.".into());
            cx.notify();
            return;
        }
        let thread = thread.clone();
        let key = Uuid::new_v4().to_string();
        let created_at = Some(jiff::Timestamp::now().to_string());
        if self.command(Command::SendSticker {
            reply: reply.clone(),
            thread: thread.clone(),
            draft: draft.clone(),
            key: key.clone(),
            created_at: created_at.clone(),
        }) {
            self.show_submission(
                PendingSend::new(
                    &account,
                    &thread,
                    SendContent::Sticker { draft, reply },
                    key,
                )
                .with_created_at(created_at),
                cx,
            );
            self.consume_reply(&thread);
            self.stickers.close();
        }
        cx.notify();
    }
    fn sticker_panel(&self, window: &Window, cx: &Context<Self>) -> AnyElement {
        let Panel::Open { collection } = &self.stickers.panel else {
            return div().into_any_element();
        };
        let collections = self.view.stickers.collections();
        let (items, error) = match &self.view.stickers {
            Library::Ready {
                collection: loaded,
                items,
                ..
            } if loaded == collection => (items.clone(), None),
            Library::Failed {
                collection: loaded,
                error,
                ..
            } if loaded == collection => (Arc::new(Vec::new()), Some(error.clone())),
            _ => (Arc::new(Vec::new()), None),
        };
        let fallback = Collection {
            id: "saved".into(),
            title: "Saved".into(),
            pack_id: None,
        };
        let current = collections
            .iter()
            .find(|c| &c.id == collection)
            .unwrap_or(&fallback);
        let selected_index = collections
            .iter()
            .position(|tab| &tab.id == collection)
            .unwrap_or(0);
        let collection_ids: Vec<_> = collections.iter().map(|tab| tab.id.clone()).collect();
        let tabs = TabBar::new("sticker-collections")
            .w_full()
            .min_w_0()
            .pill()
            .selected_index(selected_index)
            .children(
                collections
                    .iter()
                    .map(|tab| Tab::new().label(tab.title.clone())),
            )
            .on_click(cx.listener(move |this, index: &usize, _, cx| {
                if let Some(id) = collection_ids.get(*index) {
                    this.choose_collection(id.clone(), cx);
                }
            }));
        let grid = if items.is_empty() {
            let loaded = self.view.stickers.collection() == Some(collection);
            let description = error.as_deref().unwrap_or(if loaded {
                "No stickers in this collection"
            } else {
                "Loading stickers…"
            });
            empty_state("Stickers", description)
                .flex_1()
                .min_w_0()
                .min_h_0()
                .p_4()
                .into_any_element()
        } else {
            let current = current.clone();
            let count = items.len().div_ceil(GRID_COLUMNS);
            uniform_list(
                SharedString::from(format!("sticker-grid-{collection}")),
                count,
                cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                    range
                        .map(|row| {
                            this.sticker_grid_row(
                                &items[row * GRID_COLUMNS
                                    ..(row * GRID_COLUMNS + GRID_COLUMNS).min(items.len())],
                                &current,
                                row,
                                cx,
                            )
                        })
                        .collect::<Vec<_>>()
                }),
            )
            .track_scroll(&self.stickers.scroll)
            .flex_1()
            .min_w_0()
            .min_h_0()
            .p_2()
            .into_any_element()
        };
        let gap = window.rem_size() * 0.25;
        let available = self
            .sticker_boundary(gap)
            .map(|bounds| bounds.size)
            .unwrap_or(window.viewport_size());
        let trigger = self.stickers.trigger_bounds.clone();
        let radius = cx.theme().radius;
        div()
            .debug_selector(|| "sticker-picker".into())
            .relative()
            .min_w_0()
            .w(px(PANEL_WIDTH))
            .max_w((available.width - px(2.)).max(px(0.)))
            .h(px(330.))
            .max_h(
                (available.height - px(2.))
                    .max(px(0.))
                    .min(window.viewport_size().height * 0.5),
            )
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, _, window, _| {
                        let Some(trigger) = trigger.get() else {
                            return;
                        };
                        let Some(points) = connector_points(
                            bounds,
                            trigger,
                            radius,
                            window.rem_size() * 0.375,
                            gap,
                        ) else {
                            return;
                        };
                        let mut fill = PathBuilder::fill();
                        fill.move_to(points[0]);
                        fill.line_to(points[1]);
                        fill.line_to(points[2]);
                        fill.close();
                        if let Ok(path) = fill.build() {
                            window.paint_path(path, colors().panel);
                        }
                        // Join through the surface border without drawing a seam across the tail.
                        window.paint_quad(gpui_kit::fill(
                            Bounds::from_corners(
                                points[0] + point(px(1.), -px(1.)),
                                points[2] + point(-px(1.), px(1.)),
                            ),
                            colors().panel,
                        ));
                        let mut edge = PathBuilder::stroke(px(1.));
                        edge.move_to(points[0]);
                        edge.line_to(points[1]);
                        edge.line_to(points[2]);
                        if let Ok(path) = edge.build() {
                            window.paint_path(path, colors().border);
                        }
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
            .flex()
            .flex_col()
            .child(
                div()
                    .px_3()
                    .py_2()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child("Stickers")
                    .child(
                        Button::new("sticker-close")
                            .icon(gpui_kit::assets::IconName::X)
                            .ghost()
                            .tooltip("Close stickers")
                            .accessibility_label("Close stickers")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.stickers.close();
                                cx.notify();
                            })),
                    ),
            )
            .child(div().min_w_0().px_3().child(tabs))
            .child(grid)
            .into_any_element()
    }
    fn sticker_grid_row(
        &self,
        items: &[whochats::stickers::Item],
        current: &Collection,
        row: usize,
        cx: &Context<Self>,
    ) -> Div {
        div()
            .w_full()
            .min_w_0()
            .h(px(104.))
            .flex()
            .gap(px(GRID_GAP))
            .justify_center()
            .children(items.iter().enumerate().map(|(col, item)| {
                let draft = item.draft(current);
                let label = draft.label.clone();
                let hovered = self
                    .stickers
                    .hovered
                    .as_ref()
                    .filter(|(source, _)| source == &draft.source)
                    .map(|(_, started)| *started);
                let visual = self
                    .image_key(ImageTarget::Sticker(draft.source.clone()), false)
                    .map(|mut key| {
                        // Finish the still load first: it caches the original bytes
                        // so entering a tile mid-load cannot download them twice.
                        key.animated = hovered.is_some()
                            && (matches!(
                                self.view.sticker_images.get(&key),
                                Some(ImageLoad::Ready(_))
                            ) || matches!(
                                self.view.sticker_images.get(&ImageKey {
                                    animated: true,
                                    ..key.clone()
                                }),
                                Some(ImageLoad::Ready(_))
                            ));
                        self.sticker_visual_started(&key, 68., hovered)
                    })
                    .unwrap_or_else(|| div().into_any_element());
                let source = draft.source.clone();
                div()
                    .id(SharedString::from(format!(
                        "sticker-{row}-{col}-{}",
                        item.id
                    )))
                    .debug_selector(move || format!("sticker-cell-{row}-{col}").into())
                    .role(Role::Button)
                    .aria_label(SharedString::from(label.clone()))
                    .flex_1()
                    .min_w_0()
                    .max_w(px(CELL_WIDTH))
                    .h(px(100.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_1()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|style| style.bg(colors().sticker_hover))
                    .on_hover(cx.listener(move |this, hovered, _, cx| {
                        if *hovered {
                            this.stickers.hovered = Some((source.clone(), Instant::now()));
                        } else if this
                            .stickers
                            .hovered
                            .as_ref()
                            .is_some_and(|(current, _)| current == &source)
                        {
                            this.stickers.hovered = None;
                        }
                        cx.notify();
                    }))
                    .child(visual)
                    .child(
                        div()
                            .w_full()
                            .max_w(px(74.))
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(colors().muted)
                            .child(if label == "Sticker" {
                                String::new()
                            } else {
                                label
                            }),
                    )
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.send_sticker(draft.clone(), cx)),
                    )
            }))
    }
    pub(super) fn pending_sticker(&self, draft: &StickerDraft) -> AnyElement {
        match self.image_key(ImageTarget::ConversationSticker(draft.source.clone()), true) {
            Some(key) => self.sticker_visual(&key, 160.),
            None => div().child(draft.label.clone()).into_any_element(),
        }
    }
    pub(super) fn sticker_message(&self, message: &Message, cx: &mut Context<Self>) -> AnyElement {
        let target = self
            .view
            .local
            .outbox
            .iter()
            .find(|send| {
                self.view
                    .account
                    .as_ref()
                    .is_some_and(|account| send.account == account.id)
                    && send.matches_message(message)
            })
            .and_then(|send| send.content.sticker())
            .cloned()
            .map(ImageTarget::ConversationSticker)
            .unwrap_or_else(|| ImageTarget::Message(message.id.clone()));
        let Some(key) = self.image_key(target, true) else {
            return self.message_shell(message, cx, div().text_sm().child(message.display_body()));
        };
        let visual = self.sticker_visual(&key, 160.);
        let retry = key.clone();
        self.message_shell(
            message,
            cx,
            div().flex().flex_col().gap_1().child(visual).when(
                matches!(
                    self.view.sticker_images.get(&key),
                    Some(ImageLoad::Failed(_))
                ),
                |bubble| {
                    bubble.child(
                        button(
                            SharedString::from(format!("retry-{}", message.id)),
                            "Retry sticker",
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.command(Command::StickerImage(retry.clone()));
                            cx.notify();
                        })),
                    )
                },
            ),
        )
    }
}

fn connector_points(
    surface: Bounds<Pixels>,
    trigger: Bounds<Pixels>,
    radius: Pixels,
    half: Pixels,
    gap: Pixels,
) -> Option<[Point<Pixels>; 3]> {
    let tip = point(trigger.center().x, trigger.top() - gap);
    if tip.y <= surface.bottom() {
        return None;
    }
    let half = half.min(surface.size.width * 0.25);
    let inset = (radius + half).min(surface.size.width * 0.5);
    let center = tip.x.clamp(surface.left() + inset, surface.right() - inset);
    Some([
        point(center - half, surface.bottom()),
        tip,
        point(center + half, surface.bottom()),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;
    use gpui_kit as gpui;
    use gpui_kit::component::Root;
    use std::{cell::RefCell, rc::Rc, sync::mpsc};

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "run alone to measure process RSS with synthetic media"]
    fn media_residency() {
        use whochats::stickers::{Pixels as MediaPixels, StickerSource};
        fn sample(stage: &str, view: &Snapshot, ui: &StickerUi) {
            let stats = std::fs::read_to_string("/proc/self/smaps_rollup").unwrap();
            let kib = |name: &str| {
                stats
                    .lines()
                    .find(|line| line.starts_with(name))
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .parse::<usize>()
                    .unwrap()
            };
            let bytes: usize = ui.visuals.keys().map(|p| p.0.bytes).sum();
            eprintln!(
                "media RSS {stage} rss_kib={} pss_kib={} anon_kib={} pixels_kib={} entries={}",
                kib("Rss:"),
                kib("Pss:"),
                kib("Anonymous:"),
                bytes / 1024,
                view.sticker_images.len()
            );
        }
        fn insert(
            view: &mut Snapshot,
            target: ImageTarget,
            animated: bool,
            w: u32,
            h: u32,
            count: usize,
        ) {
            let frames = (0..count)
                .map(|i| {
                    let data = vec![1 + i as u8; (w * h * 4) as usize];
                    image::Frame::new(image::RgbaImage::from_raw(w, h, data).unwrap())
                })
                .collect();
            let pixels = MediaPixels::from_frames(frames, false);
            Arc::make_mut(&mut view.sticker_images).insert(
                ImageKey {
                    account: "probe".into(),
                    target,
                    animated,
                },
                ImageLoad::Ready(Arc::new(pixels).into()),
            );
        }
        let mut ui = StickerUi::default();
        let mut view = Snapshot::default();
        sample("idle", &view, &ui);
        for id in 0..4 {
            insert(
                &mut view,
                ImageTarget::Avatar(id.to_string()),
                false,
                96,
                96,
                1,
            );
            insert(
                &mut view,
                ImageTarget::Message(id.to_string()),
                true,
                192,
                192,
                64,
            );
        }
        ui.update_images(&view);
        sample("conversation", &view, &ui);
        let sticker = |id: usize| {
            ImageTarget::Sticker(StickerSource::Saved {
                sticker_id: id.to_string(),
            })
        };
        ui.panel = Panel::Open {
            collection: "saved".into(),
        };
        for id in 0..156 {
            insert(&mut view, sticker(id), false, 112, 100, 1);
        }
        ui.update_images(&view);
        sample("tiles", &view, &ui);
        for id in 0..3 {
            insert(&mut view, sticker(id), true, 192, 192, 64);
        }
        ui.update_images(&view);
        sample("previews", &view, &ui);
        ui.close();
        sample("closed", &view, &ui);
        Arc::make_mut(&mut view.sticker_images).clear();
        ui.update_images(&view);
        assert!(ui.visuals.is_empty());
        sample("cleared", &view, &ui);
    }

    #[test]
    fn aliases_share_rendered_animation_until_last_eviction() {
        let mut ui = StickerUi::default();
        let mut view = Snapshot::default();
        let pixels = Arc::new(whochats::stickers::Pixels::from_frames(
            vec![image::Frame::new(image::RgbaImage::new(2, 2)); 2],
            false,
        ));
        for i in 0..3 {
            Arc::make_mut(&mut view.sticker_images).insert(
                ImageKey {
                    account: "test".into(),
                    target: ImageTarget::Message(i.to_string()),
                    animated: true,
                },
                ImageLoad::Ready(pixels.clone().into()),
            );
        }
        ui.update_images(&view);
        assert_eq!(ui.visuals.len(), 1);
        let Some(Visual::Animation(animation)) = ui.visuals.values().next() else {
            panic!("missing animation")
        };
        assert_eq!(animation.frames.len(), pixels.frames.len());
        for (frame, source) in animation.frames.iter().zip(&pixels.frames) {
            assert!(Arc::ptr_eq(frame, source));
        }
        Arc::make_mut(&mut view.sticker_images).clear();
        ui.update_images(&view);
        assert!(ui.visuals.is_empty());
    }
    fn with_sticker_chat(
        cx: &mut TestAppContext,
        test: impl FnOnce(Entity<ChatWindow>, &mut VisualTestContext, mpsc::Receiver<Command>),
    ) {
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
        let (commands, requests) = mpsc::sync_channel(64);
        let created = Rc::new(RefCell::new(None));
        let captured = created.clone();
        let source = whochats::stickers::StickerSource::Saved {
            sticker_id: "animated".into(),
        };
        let still = ImageKey {
            account: "fixture".into(),
            target: ImageTarget::Sticker(source.clone()),
            animated: false,
        };
        let (_root, window) = cx.add_window_view(move |window, cx| {
            let chat = cx.new(|cx| {
                let mut chat = ChatWindow::new(
                    Connection {
                        commands,
                        updates,
                        drafts: Default::default(),
                    },
                    window,
                    cx,
                );
                chat.selection = Selection::Chat("chat".into());
                chat.view.account = Some(whochats::model::Account {
                    own_username: None,
                    id: "fixture".into(),
                    authenticated: true,
                    connection: "online".into(),
                });
                chat.view.selected = Some("chat".into());
                chat.view.chats =
                    serde_json::from_value(serde_json::json!([{"id":"chat"}])).unwrap();
                chat.view.stickers = Library::Ready {
                    collections: Arc::new(vec![Collection {
                        id: "saved".into(),
                        title: "Saved".into(),
                        pack_id: None,
                    }]),
                    collection: "saved".into(),
                    items: Arc::new(
                        serde_json::from_value(
                            serde_json::json!([{"id":"animated", "caption":"Animated"}]),
                        )
                        .unwrap(),
                    ),
                };
                chat.view.sticker_images = Arc::new(HashMap::from([(
                    still,
                    ImageLoad::Ready(
                        Arc::new(whochats::stickers::Pixels::from_frames(
                            vec![image::Frame::new(image::RgbaImage::new(16, 16))],
                            false,
                        ))
                        .into(),
                    ),
                )]));
                chat.stickers.update_images(&chat.view);
                chat
            });
            *captured.borrow_mut() = Some(chat.clone());
            Root::new(chat, window, cx)
        });
        let chat = created.borrow_mut().take().unwrap();
        test(chat, window, requests);
    }

    #[gpui::test]
    fn profile_menu_requires_confirmation(cx: &mut TestAppContext) {
        for (collapsed, delete) in [(false, false), (true, false), (false, true)] {
            with_sticker_chat(cx, |chat, window, requests| {
                window.update(|_, cx| {
                    chat.update(cx, |chat, cx| {
                        chat.sidebar_collapsed = collapsed;
                        cx.notify();
                    })
                });
                let redraw = |window: &mut VisualTestContext| {
                    window.update(|window, cx| window.draw(cx).clear(cx))
                };
                redraw(window);
                let footer = window.debug_bounds("sidebar-footer").unwrap();
                window.simulate_click(
                    point(footer.left() + px(45.), footer.center().y),
                    Modifiers::default(),
                );
                redraw(window);
                redraw(window);
                window.simulate_keystrokes("down enter");
                redraw(window);
                redraw(window);
                window.update(|window, cx| {
                    use gpui_kit::component::WindowExt;
                    assert!(window.has_active_dialog(cx));
                });
                if delete {
                    let option = window.debug_bounds("delete-local-option").unwrap();
                    window.simulate_click(
                        point(option.left() + px(8.), option.center().y),
                        Modifiers::default(),
                    );
                    redraw(window);
                }
                window.simulate_keystrokes(if collapsed || delete {
                    "enter"
                } else {
                    "escape"
                });
                redraw(window);
                let logouts: Vec<_> = requests
                    .try_iter()
                    .filter_map(|cmd| match cmd {
                        Command::Logout {
                            account,
                            delete_local,
                        } => Some((account, delete_local)),
                        _ => None,
                    })
                    .collect();
                if collapsed || delete {
                    assert_eq!(logouts, [("fixture".to_owned(), delete)]);
                } else {
                    assert!(logouts.is_empty());
                }
            });
        }
    }

    #[gpui::test]
    fn sticker_reply_keeps_text_and_allows_an_immediate_follow_up(cx: &mut TestAppContext) {
        with_sticker_chat(cx, |chat, window, requests| {
            let reply = whochats::replies::Draft {
                reference: whochats::replies::Reference {
                    message_id: "original".into(),
                    server_id: "123".into(),
                },
                sender: "Sender".into(),
                preview: "Original".into(),
            };
            window.update(|window, cx| {
                chat.update(cx, |chat, cx| {
                    chat.input
                        .update(cx, |input, cx| input.set_value("follow-up", window, cx));
                    chat.replies.insert("chat".into(), reply.clone());
                    chat.send_sticker(
                        StickerDraft {
                            source: whochats::stickers::StickerSource::Saved {
                                sticker_id: "animated".into(),
                            },
                            label: "Animated".into(),
                        },
                        cx,
                    );
                    assert_eq!(chat.immediate[0].content.reply(), Some(&reply));
                    assert_eq!(chat.input.read(cx).value().as_ref(), "follow-up");
                    assert!(!chat.replies.contains_key("chat"));
                    chat.send(window, cx);
                    assert_eq!(chat.immediate.len(), 2);
                    assert!(chat.input.read(cx).value().is_empty());
                })
            });
            let mut sends = requests.try_iter().filter(|command| {
                matches!(
                    command,
                    Command::SendSticker { .. } | Command::Send { .. } | Command::SendReply { .. }
                )
            });
            assert!(
                matches!(sends.next(), Some(Command::SendSticker { reply: Some(target), .. }) if target == reply)
            );
            assert!(
                matches!(sends.next(), Some(Command::Send { text, .. }) if text == "follow-up")
            );
            assert!(sends.next().is_none());
        });
    }

    #[gpui::test]
    fn picker_is_anchored_dismisses_outside_and_loads_animation_only_on_hover(
        cx: &mut TestAppContext,
    ) {
        with_sticker_chat(cx, check_picker);
    }

    fn check_picker(
        chat: Entity<ChatWindow>,
        window: &mut VisualTestContext,
        requests: mpsc::Receiver<Command>,
    ) {
        let redraw =
            |window: &mut VisualTestContext| window.update(|window, cx| window.draw(cx).clear(cx));
        redraw(window);
        let trigger = window.debug_bounds("sticker-trigger").unwrap();
        let footer = window.debug_bounds("sidebar-footer").unwrap();
        assert!(window.debug_bounds("sticker-picker").is_none());
        window.simulate_click(trigger.center(), Modifiers::default());
        redraw(window);
        redraw(window);
        let picker = window.debug_bounds("sticker-picker").unwrap();
        assert!(
            picker.bottom() < trigger.top(),
            "picker should open above the icon"
        );
        assert!(picker.left() <= trigger.center().x && picker.right() >= trigger.center().x);
        let (pane, composer, measured_trigger) = window.update(|_, cx| {
            let chat = chat.read(cx);
            (
                chat.stickers.pane_bounds.unwrap(),
                chat.stickers.composer_bounds.unwrap(),
                chat.stickers.trigger_bounds.get().unwrap(),
            )
        });
        assert!(
            picker.left() >= pane.left(),
            "picker must stay out of the sidebar"
        );
        assert!(
            picker.right() <= pane.right(),
            "picker must stay inside the chat pane"
        );
        assert_eq!(window.debug_bounds("chat-composer").unwrap(), composer);
        let initial_composer_height = composer.size.height;
        assert!(
            picker.bottom() < composer.top(),
            "picker body must stay above the composer"
        );
        assert_eq!(
            measured_trigger.top_center(),
            trigger.top_center(),
            "connector must aim at the actual icon"
        );
        let tail = connector_points(picker, measured_trigger, px(6.), px(6.), px(4.)).unwrap();
        assert!(
            tail[1].y - tail[0].y > px(6.),
            "connector must span the composer padding"
        );

        assert_eq!(
            window.debug_bounds("sticker-trigger").unwrap(),
            trigger,
            "opening must not move the composer"
        );
        assert!(!requests.try_iter().any(|command| matches!(
            command,
            Command::StickerImage(ImageKey { animated: true, .. })
        )));
        let cell = window.debug_bounds("sticker-cell-0-0").unwrap();
        window.simulate_mouse_move(cell.center(), None, Modifiers::default());
        redraw(window);
        assert!(window.update(|_, cx| chat.read(cx).stickers.hovered.is_some()));
        assert!(requests.try_iter().any(|command| matches!(
            command,
            Command::StickerImage(ImageKey { animated: true, .. })
        )));
        let outside = point(px(2.), px(2.));
        window.simulate_mouse_move(outside, None, Modifiers::default());
        redraw(window);
        assert!(window.update(|_, cx| chat.read(cx).stickers.hovered.is_none()));
        window.update(|window, cx| {
            chat.update(cx, |chat, cx| {
                chat.sidebar_width = px(400.);
                chat.input.update(cx, |input, cx| {
                    input.set_value("one\ntwo\nthree\nfour", window, cx)
                });
                cx.notify();
            })
        });
        redraw(window);
        redraw(window);
        let picker = window.debug_bounds("sticker-picker").unwrap();
        let trigger = window.debug_bounds("sticker-trigger").unwrap();
        let (pane, composer) = window.update(|_, cx| {
            let chat = chat.read(cx);
            (
                chat.stickers.pane_bounds.unwrap(),
                chat.stickers.composer_bounds.unwrap(),
            )
        });
        assert!(
            picker.left() >= pane.left() && picker.right() <= pane.right(),
            "picker must follow sidebar resizing"
        );
        assert!(
            picker.bottom() < composer.top(),
            "picker must stay above a taller composer"
        );
        assert!(
            composer.size.height > initial_composer_height,
            "newlines must grow the composer in this test"
        );
        let grown_footer = window.debug_bounds("sidebar-footer").unwrap();
        assert_eq!(
            grown_footer.top(),
            footer.top(),
            "composer growth must not move sidebar controls"
        );
        assert_eq!(
            grown_footer.size.height, footer.size.height,
            "sidebar footer height must stay fixed"
        );
        window.simulate_click(outside, Modifiers::default());
        redraw(window);
        assert!(window.update(|_, cx| matches!(chat.read(cx).stickers.panel, Panel::Closed)));
        assert!(window.debug_bounds("sticker-picker").is_none());
        window.simulate_click(trigger.center(), Modifiers::default());
        redraw(window);
        window.simulate_keystrokes("escape");
        redraw(window);
        assert!(window.update(|_, cx| matches!(chat.read(cx).stickers.panel, Panel::Closed)));
        let before = window.update(|window, cx| {
            chat.update(cx, |chat, cx| {
                chat.input.update(cx, |input, cx| input.focus(window, cx));
                chat.input.read(cx).value()
            })
        });
        window.write_to_clipboard(ClipboardItem::new_string(
            "x".repeat(whochats::state::MAX_MESSAGE_TEXT_BYTES + 1),
        ));
        window.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-v"
        } else {
            "ctrl-v"
        });
        // The composer keeps an oversized paste; the notice explains, and
        // sending stays refused until the draft is short enough.
        let oversized = window.update(|_, cx| {
            let value = chat.read(cx).input.read(cx).value();
            assert!(value.len() > whochats::state::MAX_MESSAGE_TEXT_BYTES);
            assert!(value.contains(before.as_ref()));
            assert_eq!(
                chat.read(cx).notice.as_deref(),
                Some(MESSAGE_TOO_LONG_NOTICE)
            );
            value
        });
        window.simulate_keystrokes("escape");
        window.update(|_, cx| {
            assert!(
                chat.read(cx).notice.is_none(),
                "Escape must dismiss the notice"
            );
            assert_eq!(chat.read(cx).input.read(cx).value(), oversized);
        });
        window.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-v"
        } else {
            "ctrl-v"
        });
        redraw(window);
        let banner = window.debug_bounds("composer-alert").unwrap();
        // Alert's close control has no semantic test target; click its trailing icon.
        let close_x = window.update(|window, _| banner.right() - window.rem_size() * 1.5);
        window.simulate_click(point(close_x, banner.center().y), Modifiers::default());
        redraw(window);
        window.update(|_, cx| {
            assert!(
                chat.read(cx).notice.is_none(),
                "the close icon must dismiss the notice"
            );
            assert!(chat.read(cx).input.read(cx).value().len() > oversized.len());
        });
        assert!(window.debug_bounds("composer-alert").is_none());
    }
}
