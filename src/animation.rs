//! Frame selection is based on playback time, never on a backlog of redraws.
use std::time::Duration;

pub struct Timeline {
    ends: Vec<u128>,
    cycle: u128,
}
impl Timeline {
    pub fn new(delays: impl IntoIterator<Item = Duration>) -> Self {
        let mut cycle = 0;
        let ends = delays
            .into_iter()
            .map(|delay| {
                // Untimed GIF frames previously advanced once per display frame.
                let delay = if delay.is_zero() {
                    Duration::from_millis(16)
                } else {
                    delay
                };
                cycle += delay.as_nanos();
                cycle
            })
            .collect();
        Self { ends, cycle }
    }
    pub fn frame_at(&self, elapsed: Duration) -> usize {
        if self.cycle == 0 {
            return 0;
        }
        let phase = elapsed.as_nanos() % self.cycle;
        self.ends.partition_point(|end| *end <= phase)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn timeline() -> Timeline {
        Timeline::new([80, 120, 200].map(Duration::from_millis))
    }
    #[test]
    fn resuming_after_a_long_gap_has_no_catch_up_debt() {
        let timeline = timeline();
        assert_eq!(timeline.frame_at(Duration::from_millis(60_230)), 2);
        assert_eq!(timeline.frame_at(Duration::from_millis(60_246)), 2);
        assert_eq!(timeline.frame_at(Duration::from_millis(60_400)), 0);
        assert!(timeline.frame_at(Duration::MAX) < 3);
    }
    #[test]
    fn unequal_delays_and_submillisecond_boundaries_are_preserved() {
        let timeline = timeline();
        for (elapsed, frame) in [
            (0, 0),
            (79, 0),
            (80, 1),
            (199, 1),
            (200, 2),
            (399, 2),
            (400, 0),
        ] {
            assert_eq!(timeline.frame_at(Duration::from_millis(elapsed)), frame);
        }
        let fine = Timeline::new([Duration::from_micros(150), Duration::from_micros(250)]);
        assert_eq!(fine.frame_at(Duration::from_nanos(149_999)), 0);
        assert_eq!(fine.frame_at(Duration::from_nanos(150_000)), 1);
    }
    #[test]
    fn untimed_and_empty_images_cannot_spin_or_divide_by_zero() {
        let timeline = Timeline::new([Duration::ZERO; 3]);
        assert_eq!(timeline.frame_at(Duration::from_millis(15)), 0);
        assert_eq!(timeline.frame_at(Duration::from_millis(16)), 1);
        assert_eq!(timeline.frame_at(Duration::from_millis(48)), 0);
        assert_eq!(Timeline::new([]).frame_at(Duration::MAX), 0);
    }
}
