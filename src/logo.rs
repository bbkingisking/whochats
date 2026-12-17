use tiny_skia::{Path, PathBuilder};

pub const SIZE: f32 = 64.;
pub const GAP_STROKE: f32 = 5.;
pub const EYES: [(f32, f32, f32); 4] = [
    (19.5, 22., 2.5),
    (34.5, 22., 2.5),
    (35., 38.75, 2.25),
    (49., 38.75, 2.25),
];

// Keep the contours identical to the sign-in animation.
pub fn bubble(second: bool) -> Path {
    let mut path = PathBuilder::new();
    if second {
        path.move_to(37., 27.);
        path.line_to(47., 27.);
        path.quad_to(59., 27., 59., 39.);
        path.line_to(59., 41.);
        path.quad_to(59., 48., 53., 51.);
        path.line_to(55., 57.);
        path.line_to(46., 53.);
        path.line_to(37., 53.);
        path.quad_to(25., 53., 25., 41.);
        path.line_to(25., 39.);
        path.quad_to(25., 27., 37., 27.);
    } else {
        path.move_to(20., 7.);
        path.line_to(33., 7.);
        path.quad_to(48., 7., 48., 22.);
        path.line_to(48., 25.);
        path.quad_to(48., 40., 33., 40.);
        path.line_to(21., 40.);
        path.line_to(9., 47.);
        path.line_to(12., 37.);
        path.quad_to(5., 33., 5., 25.);
        path.line_to(5., 22.);
        path.quad_to(5., 7., 20., 7.);
    }
    path.close();
    path.finish().expect("fixed logo path is valid")
}
