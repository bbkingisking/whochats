//! Procedural Bagua loader and QR handoff in a 300 × 300 coordinate space.
//! Geometry and playback use explicit elapsed time and have no UI dependencies.

use crate::qr::Matrix;
use std::{sync::Arc, time::Duration};

/// What a rectangle is painted in; `paint` gives each its theme colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    /// The stage behind the artwork; painting it erases.
    Background,
    Ink,
}
pub const VIEWBOX: f64 = 300.;
#[cfg(test)]
const DEMO_PAYLOAD: &str = "https://example.com/loader/demo/0123456789a";
const FPS: f64 = 60.;
const LOOP: f64 = 240.;
const STEP: f64 = 30.;
const FULL: f64 = 14.4;
const DRAW_TOTAL: f64 = 3. * FULL;
// Later Heaven, south at the top; clockwise from Zhen (east, left) for spring emergence.
// The Shuogua's seasonal circuit returns from Gen to Zhen:
// https://zh.wikisource.org/wiki/周易/說卦
const CELLS: [(f64, f64); 8] = [
    (0., 100.),
    (0., 0.),
    (100., 0.),
    (200., 0.),
    (200., 100.),
    (200., 200.),
    (100., 200.),
    (0., 200.),
];
// Bottom-to-top lines: Zhen, Xun, Li, Kun, Dui, Qian, Kan, Gen.
const TRIGRAMS: [[bool; 3]; 8] = [
    [true, false, false],
    [false, true, true],
    [true, false, true],
    [false, false, false],
    [true, true, false],
    [true, true, true],
    [false, true, false],
    [false, false, true],
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rectangle {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub opacity: f64,
    pub color: Tone,
}

pub struct Frame {
    /// Paint in order, followed by the logo border and logo.
    pub rectangles: Vec<Rectangle>,
    pub logo_border_opacity: f64,
    pub complete: bool,
}

struct Segment {
    rect: Rectangle,
    draw: f64,
    erase: f64,
    duration: f64,
}

struct Row {
    bars: Vec<Rectangle>,
    index: i32,
    start: f64,
    x0: f64,
    x1: f64,
}

pub struct PreparedQr {
    cells: [Vec<Row>; 8],
    modules: i32,
    rectangle_count: usize,
}
impl PreparedQr {
    pub fn from_payload(payload: &[u8]) -> anyhow::Result<Self> {
        anyhow::ensure!(!payload.is_empty(), "QR payload cannot be empty");
        let code = Matrix::from_payload(payload)?;
        Ok(Self::from_matrix(&code))
    }

    pub fn from_matrix(code: &Matrix) -> Self {
        let modules = code.size();
        let unit = 264. / f64::from(modules);
        let mut cells: [Vec<Row>; 8] = std::array::from_fn(|_| Vec::new());
        for row in 0..modules {
            let mut column = 0;
            while column < modules {
                if !code.get_module(column, row) {
                    column += 1;
                    continue;
                }
                let start = column;
                while column < modules && code.get_module(column, row) {
                    column += 1;
                }
                let finder = (row < 7 && (start < 7 || column > modules - 7))
                    || (row > modules - 8 && start < 7);
                let height = if finder { 1. } else { 0.55 };
                let pad = if finder { 0.3 } else { 0. };
                let yc = 18. + (f64::from(row) + 0.5) * unit;
                let ya = yc - unit * height / 2. - pad;
                let yb = yc + unit * height / 2. + pad;
                let a = 18. + f64::from(start) * unit;
                let b = 18. + f64::from(column) * unit;
                let pieces = if yb > 120. && ya < 180. {
                    vec![(a, b.min(120.)), (a.max(180.), b)]
                } else {
                    vec![(a, b)]
                };
                for (a, b) in pieces {
                    if b <= a {
                        continue;
                    }
                    let mut cuts = vec![a];
                    cuts.extend([100., 200.].into_iter().filter(|x| *x > a && *x < b));
                    cuts.push(b);
                    for pair in cuts.windows(2) {
                        let (a, b) = (pair[0], pair[1]);
                        let cell = cell_of((a + b) / 2., yc);
                        let rows = &mut cells[cell];
                        let index = rows.iter().position(|r| r.index == row).unwrap_or_else(|| {
                            rows.push(Row {
                                bars: Vec::new(),
                                index: row,
                                start: 0.,
                                x0: a,
                                x1: b,
                            });
                            rows.len() - 1
                        });
                        let target = &mut rows[index];
                        target.x0 = target.x0.min(a);
                        target.x1 = target.x1.max(b);
                        target.bars.push(Rectangle {
                            x: a,
                            y: ya,
                            width: b - a,
                            height: yb - ya,
                            opacity: 1.,
                            color: Tone::Ink,
                        });
                    }
                }
            }
        }
        for rows in &mut cells {
            rows.sort_by_key(|r| -r.index);
            let count = rows.len();
            for (index, row) in rows.iter_mut().enumerate() {
                row.start = if count > 1 {
                    (DRAW_TOTAL - FULL) * index as f64 / (count - 1) as f64
                } else {
                    0.
                };
            }
        }
        let rectangle_count = cells.iter().flatten().map(|row| row.bars.len()).sum();
        Self {
            cells,
            modules,
            rectangle_count,
        }
    }
}

fn cell_of(mut x: f64, mut y: f64) -> usize {
    // The 120..180 logo cutout excludes the center, where radial projection
    // would have no direction (and its scale would divide by zero).
    if x > 100. && x < 200. && y > 100. && y < 200. {
        let (dx, dy) = (x - 150., y - 150.);
        let factor = 149. / dx.abs().max(dy.abs());
        x = 150. + dx * factor;
        y = 150. + dy * factor;
    }
    let cell = (
        (x / 100.).floor().min(2.) * 100.,
        (y / 100.).floor().min(2.) * 100.,
    );
    CELLS
        .iter()
        .position(|candidate| *candidate == cell)
        .expect("QR bars belong to one of eight cells")
}

fn segments(cell: usize) -> Vec<Segment> {
    let (x, y) = CELLS[cell];
    let mut segments = Vec::new();
    for (solid, line_y) in TRIGRAMS[cell].iter().zip([67., 50., 33.]) {
        let spans: &[(f64, f64)] = if *solid {
            &[(18., 82.)]
        } else {
            &[(18., 44.), (56., 82.)]
        };
        for &(a, b) in spans {
            segments.push(Segment {
                rect: Rectangle {
                    x: x + a,
                    y: y + line_y - 5.,
                    width: b - a,
                    height: 10.,
                    opacity: 1.,
                    color: Tone::Ink,
                },
                draw: 0.,
                erase: 0.,
                duration: if *solid { FULL } else { FULL / 2. },
            });
        }
    }
    let mut draw = 0.;
    for segment in &mut segments {
        segment.draw = draw;
        draw += segment.duration;
    }
    // Overlap the last line's erase with the opposite cell's first stroke.
    let mut erase = 90.;
    for segment in &mut segments {
        segment.erase = erase;
        erase += segment.duration;
    }
    segments
}

fn ease(x: f64) -> f64 {
    let x = x.clamp(0., 1.);
    if x == 0. || x == 1. {
        return x;
    }
    let (mut lo, mut hi): (f64, f64) = (0., 1.);
    for _ in 0..20 {
        let t = (lo + hi) / 2.;
        let bx = 3. * (1. - t).powi(2) * t * 0.42 + 3. * (1. - t) * t * t * 0.58 + t.powi(3);
        if bx < x {
            lo = t;
        } else {
            hi = t;
        }
    }
    let t = (lo + hi) / 2.;
    3. * (1. - t) * t * t + t.powi(3)
}

fn loader_frame(seconds: f64, trigger: Option<f64>) -> f64 {
    let Some(trigger) = trigger else {
        return seconds * FPS;
    };
    let elapsed = (seconds - trigger).max(0.);
    let r = elapsed.min(0.25) / 0.25;
    let integral = 0.25 * (r.powi(3) - r.powi(4) / 2.);
    (seconds + 5. * (integral + (elapsed - 0.25).max(0.))) * FPS
}

pub struct Animation {
    segments: [Vec<Segment>; 8],
    qr: Option<Arc<PreparedQr>>,
    trigger: Option<f64>,
}
impl Default for Animation {
    fn default() -> Self {
        Self {
            segments: std::array::from_fn(segments),
            qr: None,
            trigger: None,
        }
    }
}
impl Animation {
    /// A valid handoff is idempotent until reset; invalid payloads leave the loader untouched.
    pub fn finish(&mut self, payload: &str, elapsed: Duration) -> anyhow::Result<()> {
        if self.trigger.is_some() {
            return Ok(());
        }
        let qr = Arc::new(PreparedQr::from_payload(payload.as_bytes())?);
        self.handoff(qr, elapsed);
        Ok(())
    }

    /// Attach prepared geometry while preserving the current loader pose.
    pub fn handoff(&mut self, qr: Arc<PreparedQr>, elapsed: Duration) {
        if self.trigger.is_none() {
            self.qr = Some(qr);
            self.trigger = Some(elapsed.as_secs_f64());
        }
    }
    pub fn reset(&mut self) {
        self.qr = None;
        self.trigger = None;
    }
    pub fn module_count(&self) -> Option<i32> {
        self.qr.as_ref().map(|qr| qr.modules)
    }

    pub fn frame(&self, elapsed: Duration, reduced_motion: bool) -> Frame {
        let t = loader_frame(elapsed.as_secs_f64(), self.trigger);
        let handoff = self.trigger.map(|s| s * FPS).unwrap_or(f64::INFINITY);
        let mut frame = Frame {
            rectangles: Vec::with_capacity(
                self.segments
                    .iter()
                    .map(|segments| segments.len() * 4)
                    .sum::<usize>()
                    + self.qr.as_ref().map_or(0, |qr| qr.rectangle_count),
            ),
            logo_border_opacity: if reduced_motion && self.qr.is_some() {
                1.
            } else {
                ease((t - handoff) / DRAW_TOTAL)
            },
            complete: self.qr.is_some(),
        };
        for cell in 0..8 {
            let offset = cell as f64 * STEP;
            let last = offset + LOOP * ((t - offset) / LOOP).floor();
            let (phase, qr_phase) = if reduced_motion {
                (
                    0.,
                    if self.qr.is_some() {
                        f64::INFINITY
                    } else {
                        -1.
                    },
                )
            } else if last < handoff {
                // Before a cell's first turn, keep only its track; there is no prior cycle.
                (if last < 0. { 0. } else { t - last }, -1.)
            } else {
                let previous = last - LOOP;
                let start = offset + LOOP * ((handoff - offset) / LOOP).ceil();
                (
                    if previous >= handoff {
                        f64::INFINITY
                    } else if previous < 0. {
                        0.
                    } else {
                        t - previous
                    },
                    t - start,
                )
            };
            for segment in &self.segments[cell] {
                let mut track = segment.rect;
                track.opacity = 0.14 * (1. - (qr_phase / DRAW_TOTAL).clamp(0., 1.));
                frame.rectangles.push(track);
                let value = if reduced_motion {
                    if self.qr.is_some() { 0. } else { 1. }
                } else if phase < segment.draw {
                    0.
                } else if phase < segment.draw + segment.duration {
                    ease((phase - segment.draw) / segment.duration)
                } else {
                    1.
                };
                let mut ink = segment.rect;
                ink.width *= value;
                frame.rectangles.push(ink);
                if !reduced_motion && phase >= segment.erase {
                    // Erase by painting over the bar in its original drawing
                    // direction, rather than retracting its right edge.
                    let mut wipe = segment.rect;
                    wipe.color = Tone::Background;
                    wipe.width *= ease((phase - segment.erase) / segment.duration);
                    frame.rectangles.push(wipe);
                    // Restore the track over the cleared area. Painting translucent
                    // ink directly over the bright bar would leave it bright.
                    wipe.color = Tone::Ink;
                    wipe.opacity = track.opacity;
                    frame.rectangles.push(wipe);
                }
            }
            if let Some(qr) = &self.qr {
                for row in &qr.cells[cell] {
                    let progress = if qr_phase < 0. {
                        0.
                    } else {
                        ease((qr_phase - row.start) / FULL)
                    };
                    let sweep = row.x0 + (row.x1 - row.x0) * progress;
                    for bar in &row.bars {
                        let mut rect = *bar;
                        rect.width = (sweep - rect.x).clamp(0., rect.width);
                        frame.rectangles.push(rect);
                    }
                }
            }
            if qr_phase < DRAW_TOTAL {
                frame.complete = false;
            }
        }
        frame
    }
}

/// The expanded strip alternates opposite trigrams in each of four slots.
/// The collapsed slot cycles through all eight in sequence.
const STRIP_STEP: f64 = 30.;
const TRIGRAM_WIDTH: f64 = 19.2;

pub(super) fn strip_size(collapsed: bool) -> (f64, f64) {
    if collapsed {
        (38., 38.)
    } else {
        (3. * STRIP_STEP + TRIGRAM_WIDTH, 13.2)
    }
}

pub fn strip(elapsed: Duration, collapsed: bool, reduced: bool) -> Vec<Rectangle> {
    static ART: std::sync::LazyLock<Animation> = std::sync::LazyLock::new(Animation::default);
    let count = if collapsed { 1 } else { 4 };
    let period = 4. * STEP;
    let (_, height) = strip_size(collapsed);
    let width = if collapsed { 38. } else { TRIGRAM_WIDTH };
    let time = if reduced {
        0.
    } else {
        elapsed.as_secs_f64() * FPS
    };
    let mut bars = Vec::with_capacity(count * 12);
    for slot in 0..count {
        let local = time - slot as f64 * period / count as f64;
        let phase = local.rem_euclid(period);
        let turn = (local / period).floor() as i64;
        let cell = if reduced {
            slot
        } else {
            (slot as i64 + turn * count as i64).rem_euclid(8) as usize
        };
        let (x, y) = CELLS[cell];
        for segment in &ART.segments[cell] {
            let mut bar = segment.rect;
            // Fit the painted bounds (18..82, 28..72), excluding the login artwork's margins.
            bar.x = (bar.x - x - 18.) * width / 64. + slot as f64 * STRIP_STEP;
            bar.y = (bar.y - y - 28.) * height / 44.;
            bar.width *= width / 64.;
            bar.height *= height / 44.;
            bars.push(Rectangle {
                opacity: 0.16,
                ..bar
            });
            let draw = if reduced {
                1.
            } else {
                ease((phase - segment.draw) / segment.duration)
            };
            let erase = period - DRAW_TOTAL + segment.draw;
            let wipe = ease((phase - erase) / segment.duration);
            bar.x += bar.width * wipe;
            bar.width *= draw - wipe;
            if bar.width > 0. {
                bars.push(bar);
            }
        }
    }
    bars
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_loops_without_drift_and_respects_reduced_motion() {
        for (collapsed, seconds) in [(true, 16), (false, 4)] {
            let start = strip(Duration::ZERO, collapsed, false);
            let right = start.iter().map(|b| b.x + b.width).fold(0., f64::max);
            let bottom = start.iter().map(|b| b.y + b.height).fold(0., f64::max);
            assert!((right - if collapsed { 38. } else { 109.2 }).abs() < 1e-9);
            assert!((bottom - if collapsed { 38. } else { 13.2 }).abs() < 1e-9);
            assert_eq!(start, strip(Duration::from_secs(seconds), collapsed, false));
            assert_ne!(start, strip(Duration::from_millis(250), collapsed, false));
            assert_eq!(
                strip(Duration::ZERO, collapsed, true),
                strip(Duration::from_secs(3), collapsed, true)
            );
        }
    }

    #[test]
    fn later_heaven_layout_starts_at_zhen_and_runs_clockwise() {
        let animation = Animation::default();
        // Independent expected positions and bottom-to-top line shapes.
        let expected = [
            ((0., 100.), [true, false, false]),   // Zhen, east
            ((0., 0.), [false, true, true]),      // Xun, southeast
            ((100., 0.), [true, false, true]),    // Li, south
            ((200., 0.), [false, false, false]),  // Kun, southwest
            ((200., 100.), [true, true, false]),  // Dui, west
            ((200., 200.), [true, true, true]),   // Qian, northwest
            ((100., 200.), [false, true, false]), // Kan, north
            ((0., 200.), [false, false, true]),   // Gen, northeast
        ];
        for (segments, ((x, y), lines)) in animation.segments.iter().zip(expected) {
            for (solid, line_y) in lines.into_iter().zip([67., 50., 33.]) {
                let bars: Vec<_> = segments
                    .iter()
                    .filter(|s| s.rect.y == y + line_y - 5.)
                    .map(|s| (s.rect.x, s.rect.width))
                    .collect();
                assert_eq!(
                    bars,
                    if solid {
                        vec![(x + 18., 64.)]
                    } else {
                        vec![(x + 18., 26.), (x + 56., 26.)]
                    }
                );
            }
        }
        // Sample inside the first stroke, before the next cell starts, regardless
        // of playback speed or stroke/stagger duration changes.
        let elapsed = Duration::from_secs_f64(STEP.min(FULL) * 0.25 / FPS);
        let ink = visible(animation.frame(elapsed, false))
            .into_iter()
            .filter(|r| r.color == Tone::Ink && r.opacity == 1.)
            .collect::<Vec<_>>();
        assert_eq!(ink.len(), 1);
        assert_eq!((ink[0].x, ink[0].y), (18., 162.));
        assert!(ink[0].width > 0. && ink[0].width < 64.);
    }

    #[test]
    fn opposite_cells_overlap_top_line_erasure_even_across_the_loop_boundary() {
        let animation = Animation::default();
        assert_eq!(
            4. * STEP,
            LOOP / 2.,
            "opposite cells must stay half a cycle apart"
        );

        for incoming in 0..8 {
            let outgoing = (incoming + 4) % 8;
            let (x, y) = CELLS[outgoing];
            let (next_x, next_y) = CELLS[incoming];
            assert_eq!((x + next_x, y + next_y), (200., 200.));
            let top: Vec<_> = animation.segments[outgoing]
                .iter()
                .filter(|s| s.rect.y == y + 28.)
                .collect();
            let erase_start = top.first().unwrap().erase;
            let last = top.last().unwrap();
            let erase_end = last.erase + last.duration;
            let opposite_start = LOOP / 2.;
            assert!(
                erase_start < opposite_start && opposite_start < erase_end,
                "cell {incoming} must begin during opposite cell {outgoing}'s top-line erase"
            );

            // Sample established playback, including Gen -> Zhen at the loop seam.
            // Stay inside both the remaining erase and the incoming first stroke.
            let overlap =
                (erase_end - opposite_start).min(animation.segments[incoming][0].duration) / 2.;
            for cycle in [1., 2.] {
                let t = cycle * LOOP + incoming as f64 * STEP + overlap;
                let frame = animation.frame(Duration::from_secs_f64(t / FPS), false);
                let erased: f64 = frame
                    .rectangles
                    .iter()
                    .filter(|r| {
                        r.color == Tone::Background && r.y == y + 28. && r.x >= x && r.x < x + 100.
                    })
                    .map(|r| r.width)
                    .sum();
                let top_width: f64 = top.iter().map(|s| s.rect.width).sum();
                assert!(
                    erased > 0. && erased < top_width,
                    "opposite top line must still be erasing at cell {incoming}'s onset"
                );
                let first = animation.segments[incoming][0].rect;
                let drawn = frame
                    .rectangles
                    .iter()
                    .find(|r| {
                        r.color == Tone::Ink && r.opacity == 1. && r.x == first.x && r.y == first.y
                    })
                    .unwrap();
                assert!(
                    drawn.width > 0. && drawn.width < first.width,
                    "incoming cell {incoming} must be drawing its first stroke"
                );
            }
        }
    }

    #[test]
    fn erase_sweeps_reveal_the_faint_track_in_drawing_direction_and_order() {
        let animation = Animation::default();
        let offset = 5. * STEP; // Qian now occupies the sixth cell in the circuit.
        let drawing = animation.frame(Duration::from_secs_f64((offset + 7.2) / FPS), false);
        let filling = drawing
            .rectangles
            .iter()
            .find(|r| r.x == 218. && r.y == 262. && r.opacity == 1.)
            .unwrap();
        let erasing = animation.frame(Duration::from_secs_f64((offset + 90. + 7.2) / FPS), false);
        let wipe = erasing
            .rectangles
            .iter()
            .find(|r| r.x == 218. && r.y == 262. && r.color == Tone::Background)
            .unwrap();
        assert!((filling.width - 32.).abs() < 0.001);
        assert!((wipe.width - filling.width).abs() < 0.001);
        assert!(erasing.rectangles.iter().any(|r| r.x == wipe.x
            && r.y == wipe.y
            && r.width == wipe.width
            && r.color == Tone::Ink
            && r.opacity == 0.14));
        let cleared = animation.frame(Duration::from_secs_f64((offset + 140.) / FPS), false);
        let restored = cleared
            .rectangles
            .iter()
            .rev()
            .find(|r| r.x == 218. && r.y == 262.)
            .unwrap();
        assert_eq!(restored.color, Tone::Ink);
        assert_eq!(restored.opacity, 0.14);
        assert_eq!(restored.width, 64.);

        assert!(
            !erasing
                .rectangles
                .iter()
                .any(|r| r.x == 218. && r.y == 245. && r.color == Tone::Background)
        );
    }

    #[test]
    fn easing_and_acceleration_follow_the_integrated_speed_ramp() {
        let expected = [
            0.,
            0.019722138288123307,
            0.12916100730682412,
            0.4999985694885254,
            0.8708389926931759,
            0.9802778617118768,
            1.,
        ];
        for (x, expected) in [0., 0.1, 0.25, 0.5, 0.75, 0.9, 1.]
            .into_iter()
            .zip(expected)
        {
            assert!((ease(x) - expected).abs() < 0.000002);
        }
        // Acceleration is an integrated speed ramp, not an abrupt clock multiplier.
        assert_eq!(loader_frame(1.234, Some(1.234)), 1.234 * FPS);
        assert!((loader_frame(1.484, Some(1.234)) - 126.54).abs() < 0.000001);
        assert!((loader_frame(2., Some(1.234)) - 312.3).abs() < 0.000001);
    }

    fn visible(frame: Frame) -> Vec<Rectangle> {
        frame
            .rectangles
            .into_iter()
            .filter(|r| r.width > 0.000001 && r.opacity > 0.000001)
            .collect()
    }

    #[test]
    fn handing_off_preserves_the_current_loader_pose_and_finishes_every_cell() {
        let mut animation = Animation::default();
        let trigger = Duration::from_secs_f64(1.234);
        let before = visible(animation.frame(trigger, false));
        animation.finish(DEMO_PAYLOAD, trigger).unwrap();
        assert_eq!(animation.module_count(), Some(37));
        assert_eq!(before, visible(animation.frame(trigger, false)));
        assert!(
            !animation
                .frame(trigger + Duration::from_millis(100), false)
                .complete
        );
        let final_frame = animation.frame(trigger + Duration::from_secs(2), false);
        assert!(final_frame.complete);
        assert_eq!(final_frame.logo_border_opacity, 1.);
        assert_eq!(
            visible(final_frame),
            visible(animation.frame(Duration::from_secs(100), false))
        );
    }

    #[test]
    fn rejected_payloads_leave_the_animation_untouched_and_finish_is_idempotent() {
        let mut animation = Animation::default();
        assert!(animation.finish("", Duration::ZERO).is_err());
        assert!(animation.finish(&"x".repeat(4000), Duration::ZERO).is_err());
        assert_eq!(animation.module_count(), None);
        animation.finish(DEMO_PAYLOAD, Duration::ZERO).unwrap();
        let before = visible(animation.frame(Duration::from_secs(10), false));
        animation
            .finish("different payload", Duration::from_secs(10))
            .unwrap();
        assert_eq!(
            before,
            visible(animation.frame(Duration::from_secs(10), false))
        );
        animation.reset();
        assert_eq!(animation.module_count(), None);
        assert_eq!(
            visible(animation.frame(Duration::ZERO, false)),
            visible(Animation::default().frame(Duration::ZERO, false))
        );
    }

    #[test]
    fn reduced_motion_shows_the_complete_code_immediately() {
        let mut animation = Animation::default();
        assert!(!animation.frame(Duration::ZERO, true).complete);
        assert_eq!(
            visible(animation.frame(Duration::ZERO, true)),
            visible(animation.frame(Duration::from_secs(10), true))
        );
        animation
            .finish("한글 and UTF-8", Duration::from_secs(1))
            .unwrap();
        let frame = animation.frame(Duration::from_secs(1), true);
        assert!(frame.complete);
        for rect in frame.rectangles {
            assert!(
                [rect.x, rect.y, rect.width, rect.height, rect.opacity]
                    .iter()
                    .all(|v| v.is_finite())
            );
            assert!(rect.width >= 0. && rect.height > 0.);
        }
    }
}
