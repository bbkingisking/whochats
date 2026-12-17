use gpui_kit::{prelude::*, *};

pub(super) fn element(accent: Hsla, background: Hsla) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let logo = Transform {
                origin: bounds.origin,
                scale: bounds.size.width.as_f32() / crate::logo::SIZE,
            };
            paint_logo(logo, accent, background, window);
        },
    )
    .size(px(38.))
    .flex_shrink_0()
}

#[derive(Clone, Copy)]
struct Transform {
    origin: Point<Pixels>,
    scale: f32,
}
impl Transform {
    fn point(self, x: f32, y: f32) -> Point<Pixels> {
        self.origin + point(px(x * self.scale), px(y * self.scale))
    }
    fn bounds(self, x: f32, y: f32, width: f32, height: f32) -> Bounds<Pixels> {
        Bounds::new(
            self.point(x, y),
            size(px(width * self.scale), px(height * self.scale)),
        )
    }
}
fn bubble(transform: Transform, second: bool, stroke: bool) -> Path {
    let mut path = if stroke {
        PathBuilder::stroke(px(crate::logo::GAP_STROKE * transform.scale)).with_style(
            PathStyle::Stroke(StrokeOptions {
                line_width: crate::logo::GAP_STROKE * transform.scale,
                line_join: LineJoin::Round,
                ..Default::default()
            }),
        )
    } else {
        PathBuilder::fill()
    };
    let p = |x, y| transform.point(x, y);
    use tiny_skia::PathSegment::*;
    for segment in crate::logo::bubble(second).segments() {
        let at = |v: tiny_skia::Point| p(v.x, v.y);
        match segment {
            MoveTo(v) => path.move_to(at(v)),
            LineTo(v) => path.line_to(at(v)),
            QuadTo(c, v) => path.curve_to(at(v), at(c)),
            CubicTo(a, b, v) => path.cubic_bezier_to(at(v), at(a), at(b)),
            Close => path.close(),
        }
    }
    path.build().expect("fixed logo path is valid")
}
fn paint_logo(logo: Transform, accent: Hsla, background: Hsla, window: &mut Window) {
    window.paint_path(bubble(logo, false, false), accent);
    let eye = |x: f32, y: f32, radius: f32, window: &mut Window| {
        let mut circle = fill(
            logo.bounds(x - radius, y - radius, radius * 2., radius * 2.),
            background,
        );
        circle.corner_radii = px(radius * logo.scale).into();
        window.paint_quad(circle);
    };
    window.paint_path(bubble(logo, true, true), background);
    window.paint_path(bubble(logo, true, false), accent);
    for (x, y, r) in crate::logo::EYES {
        eye(x, y, r, window);
    }
}
