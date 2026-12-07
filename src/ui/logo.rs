use gpui_kit::{prelude::*, *};

pub(super) fn element(accent: u32, background: u32) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let logo = Transform {
                origin: bounds.origin,
                scale: bounds.size.width.as_f32() / 64.,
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
// Keep the contours identical to the sign-in animation.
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
fn paint_logo(logo: Transform, accent: u32, background: u32, window: &mut Window) {
    window.paint_path(bubble(logo, false, false), rgb(accent));
    let eye = |x: f64, y: f64, radius: f64, window: &mut Window| {
        let mut circle = fill(
            logo.bounds(x - radius, y - radius, radius * 2., radius * 2.),
            rgb(background),
        );
        circle.corner_radii = px(radius as f32 * logo.scale).into();
        window.paint_quad(circle);
    };
    eye(19.5, 22., 2.5, window);
    eye(34.5, 22., 2.5, window);
    // The stage is uniformly dark inside the exclusion zone, so overpainting
    // cuts out the rear bubble without a texture or an offscreen raster surface.
    window.paint_path(bubble(logo, true, true), rgb(background));
    window.paint_path(bubble(logo, true, false), rgb(accent));
    eye(35., 38.75, 2.25, window);
    eye(49., 38.75, 2.25, window);
}
