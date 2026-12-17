//! Native GPUI painting; every animated bar and logo contour stays vector geometry.
use super::{Frame, Tone, VIEWBOX};
use crate::theme::colors;
use gpui_kit::{prelude::*, *};

/// Shared by the real sign-in window and the standalone Cargo example.
/// The caller controls lifecycle and supplies the reduced-motion-aware frame.
pub fn element(frame: Frame, window: &mut Window, cx: &App) -> impl IntoElement {
    if !frame.complete && !cx.reduce_motion() && window.is_window_active() {
        window.request_animation_frame();
    }
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| paint(&frame, bounds, window),
    )
    .size_full()
}

#[derive(Clone, Copy)]
struct Transform {
    origin: Point<Pixels>,
    scale: f32,
}
impl Transform {
    fn point(self, x: f64, y: f64) -> Point<Pixels> {
        self.origin + point(px(x as f32 * self.scale), px(y as f32 * self.scale))
    }
    fn bounds(self, x: f64, y: f64, width: f64, height: f64) -> Bounds<Pixels> {
        Bounds::new(
            self.point(x, y),
            size(
                px(width as f32 * self.scale),
                px(height as f32 * self.scale),
            ),
        )
    }
}
pub fn paint(frame: &Frame, bounds: Bounds<Pixels>, window: &mut Window) {
    let edge = f32::from(bounds.size.width).min(f32::from(bounds.size.height));
    let transform = Transform {
        origin: bounds.origin
            + point(
                (bounds.size.width - px(edge)) / 2.,
                (bounds.size.height - px(edge)) / 2.,
            ),
        scale: edge / VIEWBOX as f32,
    };
    for rect in &frame.rectangles {
        if rect.width <= 0. || rect.height <= 0. || rect.opacity <= 0. {
            continue;
        }
        let color = match rect.color {
            Tone::Background => colors().background,
            Tone::Ink => colors().sign_in_ink,
        }
        .opacity(rect.opacity.clamp(0., 1.) as f32);
        window.paint_quad(fill(
            transform.bounds(rect.x, rect.y, rect.width, rect.height),
            color,
        ));
    }
    if frame.logo_border_opacity > 0. {
        // Fade the dark backing and thin border together.
        window.paint_quad(quad(
            transform.bounds(122., 122., 56., 56.),
            px(8. * transform.scale),
            colors()
                .background
                .opacity(frame.logo_border_opacity as f32),
            px(transform.scale),
            colors()
                .sign_in_ink
                .opacity(0.35 * frame.logo_border_opacity as f32),
            BorderStyle::Solid,
        ));
    }
    paint_logo(transform, window);
}

fn bubble(transform: Transform, second: bool, stroke: bool) -> Path {
    let mut path = if stroke {
        PathBuilder::stroke(px(5. * transform.scale)).with_style(PathStyle::Stroke(StrokeOptions {
            line_width: 5. * transform.scale,
            line_join: LineJoin::Round,
            ..Default::default()
        }))
    } else {
        PathBuilder::fill()
    };
    let p = |x, y| transform.point(x, y);
    if second {
        path.move_to(p(37., 27.));
        path.line_to(p(47., 27.));
        path.curve_to(p(59., 39.), p(59., 27.));
        path.line_to(p(59., 41.));
        path.curve_to(p(53., 51.), p(59., 48.));
        path.line_to(p(55., 57.));
        path.line_to(p(46., 53.));
        path.line_to(p(37., 53.));
        path.curve_to(p(25., 41.), p(25., 53.));
        path.line_to(p(25., 39.));
        path.curve_to(p(37., 27.), p(25., 27.));
    } else {
        path.move_to(p(20., 7.));
        path.line_to(p(33., 7.));
        path.curve_to(p(48., 22.), p(48., 7.));
        path.line_to(p(48., 25.));
        path.curve_to(p(33., 40.), p(48., 40.));
        path.line_to(p(21., 40.));
        path.line_to(p(9., 47.));
        path.line_to(p(12., 37.));
        path.curve_to(p(5., 25.), p(5., 33.));
        path.line_to(p(5., 22.));
        path.curve_to(p(20., 7.), p(5., 7.));
    }
    path.close();
    path.build().expect("fixed logo path is valid")
}
fn paint_logo(stage: Transform, window: &mut Window) {
    let logo = Transform {
        origin: stage.point(126., 126.),
        scale: stage.scale * 48. / 64.,
    };
    window.paint_path(bubble(logo, false, false), colors().sign_in_logo);
    let eye = |x: f64, y: f64, radius: f64, window: &mut Window| {
        let mut circle = fill(
            logo.bounds(x - radius, y - radius, radius * 2., radius * 2.),
            colors().background,
        );
        circle.corner_radii = px(radius as f32 * logo.scale).into();
        window.paint_quad(circle);
    };
    eye(19.5, 22., 2.5, window);
    eye(34.5, 22., 2.5, window);
    // The stage is uniformly dark inside the exclusion zone, so overpainting
    // cuts out the rear bubble without a texture or an offscreen raster surface.
    window.paint_path(bubble(logo, true, true), colors().background);
    window.paint_path(bubble(logo, true, false), colors().sign_in_logo);
    eye(35., 38.75, 2.25, window);
    eye(49., 38.75, 2.25, window);
}

pub fn connecting(collapsed: bool, window: &mut Window, cx: &App) -> impl IntoElement {
    use std::{sync::LazyLock, time::Instant};
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    let reduced = cx.reduce_motion();
    if !reduced && window.is_window_active() {
        window.request_animation_frame();
    }
    let bars = super::choreography::strip(START.elapsed(), collapsed, reduced);
    let (width, height) = super::choreography::strip_size(collapsed);
    let (width, height) = (width as f32, height as f32);
    div()
        .id(if collapsed {
            "connecting-small"
        } else {
            "connecting"
        })
        .min_w_0()
        .w(px(width))
        .h(px(38.))
        .tooltip(|window, cx| {
            gpui_kit::component::tooltip::Tooltip::new("Connecting…").build(window, cx)
        })
        .child(
            canvas(
                |_, _, _| (),
                move |bounds, _, window, _| {
                    let scale = f32::from(bounds.size.width) / width;
                    let transform = Transform {
                        origin: bounds.origin
                            + point(px(0.), (bounds.size.height - px(height * scale)) / 2.),
                        scale,
                    };
                    for bar in bars {
                        window.paint_quad(fill(
                            transform.bounds(bar.x, bar.y, bar.width, bar.height),
                            colors().sign_in_ink.opacity(bar.opacity as f32),
                        ));
                    }
                },
            )
            .size_full(),
        )
}
