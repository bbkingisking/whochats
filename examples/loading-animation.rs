//! Standalone native preview: no Engine, profiles, credentials, or network access.
#[path = "../src/fonts.rs"]
mod fonts;

use gpui_kit::{
    component::{
        Disableable, IndexPath, Root, Theme, ThemeMode,
        button::Button,
        select::{Select, SelectEvent, SelectItem, SelectState},
    },
    prelude::*,
    *,
};
use whochats::sign_in_visual::{Visual, element};
use whochats::theme::colors;

const DEMO_PAYLOAD: &str = "https://example.com/loader/demo/0123456789a";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Qr,
    NetworkError,
    SignedIn,
    ConfirmPhone,
    Expired,
    Rejected,
    Cancelled,
    NeedsLogin,
    StorageError,
    Recovery,
    WorkerError,
    PngFallback,
}
impl Outcome {
    const ALL: [Self; 12] = [
        Self::Qr,
        Self::NetworkError,
        Self::SignedIn,
        Self::ConfirmPhone,
        Self::Expired,
        Self::Rejected,
        Self::Cancelled,
        Self::NeedsLogin,
        Self::StorageError,
        Self::Recovery,
        Self::WorkerError,
        Self::PngFallback,
    ];

    fn title(self) -> &'static str {
        match self {
            Self::Qr => "QR code",
            Self::NetworkError => "Network / server error",
            Self::SignedIn => "Successful sign-in (closes preview)",
            Self::ConfirmPhone => "Confirm on phone",
            Self::Expired => "Login / QR expired",
            Self::Rejected => "Rejected on phone",
            Self::Cancelled => "Login cancelled",
            Self::NeedsLogin => "Fresh login required → QR",
            Self::StorageError => "Local storage / startup error",
            Self::Recovery => "Interrupted sign-in needs recovery",
            Self::WorkerError => "Internal worker failure",
            Self::PngFallback => "QR conversion failed → original image",
        }
    }
    fn message(self) -> &'static str {
        match self {
            Self::Qr | Self::NeedsLogin => "Scan with WeChat on your phone",
            Self::NetworkError => "Could not connect. Your saved session is retained; try again.",
            Self::SignedIn => "Signed in",
            Self::ConfirmPhone => "Confirm sign-in on your phone",
            Self::Expired => "QR code expired. Get a new code when ready.",
            Self::Rejected => "Sign-in was declined on your phone.",
            Self::Cancelled => "Sign-in cancelled.",
            Self::StorageError => {
                "Could not open local storage. Close and reopen Whochats after resolving the error."
            }
            Self::Recovery => {
                "Resume the interrupted sign-in request using its original request key."
            }
            Self::WorkerError => "Sign-in worker stopped. Close and reopen Whochats to retry.",
            Self::PngFallback => "The original QR image remains available for scanning.",
        }
    }
    fn animates(self) -> bool {
        matches!(self, Self::Qr | Self::NeedsLogin | Self::ConfirmPhone)
    }
}
impl SelectItem for Outcome {
    type Value = Self;
    fn title(&self) -> SharedString {
        Outcome::title(*self).into()
    }
    fn value(&self) -> &Self {
        self
    }
}

struct Preview {
    visual: Visual,
    outcome: Option<Outcome>,
    selected: Outcome,
    picker: Entity<SelectState<Vec<Outcome>>>,
    fallback: std::sync::Arc<RenderImage>,
    _picker_events: Subscription,
    error: Option<String>,
    focus: FocusHandle,
}
impl Preview {
    fn trigger(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.outcome.is_some() {
            return;
        }
        if self.selected == Outcome::SignedIn {
            window.remove_window();
            return;
        }
        if matches!(self.selected, Outcome::Qr | Outcome::NeedsLogin) {
            let qr = match whochats::qr::Matrix::from_payload(DEMO_PAYLOAD.as_bytes()) {
                Ok(qr) => qr,
                Err(error) => {
                    self.error = Some(error.to_string());
                    cx.notify();
                    return;
                }
            };
            self.visual
                .update(Some(("preview".into(), Some(1))), Some(&qr), false);
        }
        self.outcome = Some(self.selected);
        cx.notify();
    }
    fn reset(&mut self, cx: &mut Context<Self>) {
        self.visual.reset();
        self.outcome = None;
        self.error = None;
        cx.notify();
    }
}
impl Render for Preview {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let reduced_motion = cx.reduce_motion();
        let frame = self.visual.frame(reduced_motion);
        let status = match self.outcome {
            None => "Loading…",
            Some(Outcome::Qr | Outcome::NeedsLogin) if !frame.complete => "Handing off…",
            Some(outcome) => outcome.message(),
        };
        let animated = self.outcome.is_none_or(Outcome::animates);
        let stage = if animated {
            element(frame, window, cx).into_any_element()
        } else if self.outcome == Some(Outcome::PngFallback) {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div().p_4().bg(rgb(0xffffff)).child(
                        img(self.fallback.clone())
                            .w(px(288.))
                            .h(px(288.))
                            .object_fit(ObjectFit::Contain),
                    ),
                )
                .into_any_element()
        } else {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .p_4()
                .text_color(rgb(0xc4746e))
                .text_lg()
                .text_center()
                .child(self.outcome.expect("triggered outcome").title())
                .into_any_element()
        };
        let detail = match self.outcome {
            Some(Outcome::Qr | Outcome::NeedsLogin) => self
                .visual
                .module_count()
                .map(|n| format!("{n} × {n} modules · level H"))
                .unwrap_or_default(),
            Some(Outcome::ConfirmPhone) => "Waiting for approval · idle loop continues".into(),
            None => "Choose an outcome, then trigger it whenever you like".into(),
            _ => "Animation stopped · Reset to try again".into(),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .gap_4()
            .p_6()
            .bg(colors().background)
            .text_color(colors().sign_in_ink)
            .font(fonts::ui_font(cx))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if !this.focus.is_focused(window) {
                    return;
                }
                match event.keystroke.key.as_str() {
                    "space" | "enter" => this.trigger(window, cx),
                    "r" => this.reset(cx),
                    _ => {}
                }
            }))
            .child(div().text_xl().child("Loading animation"))
            .child(
                div()
                    .flex()
                    .gap_6()
                    .child(whochats::sign_in_visual::connecting(false, window, cx))
                    .child(whochats::sign_in_visual::connecting(true, window, cx)),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .max_w(px(480.))
                    .max_h(px(480.))
                    .child(stage),
            )
            .child(div().text_sm().text_center().max_w(px(480.)).child(status))
            .child(div().text_xs().text_color(rgb(0xa6a69c)).child(detail))
            .child(
                div()
                    .w(px(480.))
                    .max_w_full()
                    .h(px(36.))
                    .flex_shrink_0()
                    .child(
                        Select::new(&self.picker)
                            .accessibility_label("Simulated sign-in outcome")
                            .title_prefix("Outcome: ")
                            .menu_max_h(px(320.)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap_3()
                    .child(
                        Button::new("trigger")
                            .label("Trigger outcome")
                            .disabled(self.outcome.is_some())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.focus.focus(window, cx);
                                this.trigger(window, cx);
                            })),
                    )
                    .child(
                        Button::new("reset")
                            .label("Reset")
                            .on_click(cx.listener(|this, _, _, cx| this.reset(cx))),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(0xa6a69c))
                    .child("Space: trigger selected outcome · R: reset"),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(0xa6a69c))
                    .child("Dummy payload · no account or network access"),
            )
            .when_some(self.error.clone(), |view, error| {
                view.child(div().child(error))
            })
    }
}

fn original_qr_image() -> std::sync::Arc<RenderImage> {
    let code = qrcodegen::QrCode::encode_text(DEMO_PAYLOAD, qrcodegen::QrCodeEcc::High)
        .expect("dummy payload fits");
    let edge = (code.size() + 8) * 6;
    let image = image::RgbaImage::from_fn(edge as u32, edge as u32, |x, y| {
        let value = if code.get_module(x as i32 / 6 - 4, y as i32 / 6 - 4) {
            0
        } else {
            255
        };
        image::Rgba([value, value, value, 255])
    });
    std::sync::Arc::new(RenderImage::new(vec![image::Frame::new(image)]))
}

fn main() {
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(|cx| {
            fonts::init(cx).expect("load UI fonts");
            gpui_kit::init(cx);
            Theme::change(ThemeMode::Dark, None, cx);
            cx.set_app_identity(
                "org.whochats.LoadingAnimation",
                "Whochats loading animation",
            );
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            let opening = cx.open_window(
                WindowOptions {
                    app_id: Some("org.whochats.LoadingAnimation".into()),
                    titlebar: Some(TitlebarOptions {
                        title: Some("Whochats · Loading animation".into()),
                        ..Default::default()
                    }),
                    window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                        None,
                        size(px(620.), px(840.)),
                        cx,
                    ))),
                    window_min_size: Some(size(px(400.), px(640.))),
                    ..Default::default()
                },
                |window, cx| {
                    let view = cx.new(|cx| {
                        let focus = cx.focus_handle();
                        focus.focus(window, cx);
                        let picker = cx.new(|cx| {
                            SelectState::new(
                                Outcome::ALL.to_vec(),
                                Some(IndexPath::new(0)),
                                window,
                                cx,
                            )
                        });
                        let picker_events = cx.subscribe_in(
                            &picker,
                            window,
                            |this: &mut Preview,
                             _,
                             event: &SelectEvent<Vec<Outcome>>,
                             window,
                             cx| {
                                let SelectEvent::Confirm(Some(outcome)) = event else {
                                    return;
                                };
                                this.selected = *outcome;
                                this.reset(cx);
                                this.focus.focus(window, cx);
                            },
                        );
                        Preview {
                            visual: Visual::default(),
                            outcome: None,
                            selected: Outcome::Qr,
                            picker,
                            fallback: original_qr_image(),
                            _picker_events: picker_events,
                            error: None,
                            focus,
                        }
                    });
                    cx.new(|cx| Root::new(view, window, cx))
                },
            );
            cx.spawn(async move |cx| {
                opening.await.expect("open QR animation preview");
                cx.update(|cx| cx.activate(true));
            })
            .detach();
        });
}
