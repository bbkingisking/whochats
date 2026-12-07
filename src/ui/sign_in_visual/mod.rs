//! Sign-in artwork shared by the login window and native preview.
mod choreography;
mod paint;

pub use choreography::{Animation, BACKGROUND, Frame, INK, LOGO, PreparedQr, Rectangle, VIEWBOX};
pub use paint::element;

use std::{sync::Arc, time::Instant};

/// Owns playback across repeated snapshots and challenge replacement.
pub struct Visual {
    animation: Animation,
    started: Instant,
    challenge: Option<(String, Option<u64>)>,
}

impl Default for Visual {
    fn default() -> Self {
        Self {
            animation: Animation::default(),
            started: Instant::now(),
            challenge: None,
        }
    }
}

impl Visual {
    pub fn update(
        &mut self,
        challenge: Option<(String, Option<u64>)>,
        qr: Option<&crate::qr::Matrix>,
        restart_loading: bool,
    ) {
        self.update_at(challenge, qr, restart_loading, Instant::now());
    }

    fn update_at(
        &mut self,
        challenge: Option<(String, Option<u64>)>,
        qr: Option<&crate::qr::Matrix>,
        restart_loading: bool,
        now: Instant,
    ) {
        if self.challenge != challenge {
            if self.challenge.is_some() {
                self.animation.reset();
                self.started = now;
            }
            self.challenge = challenge;
        } else if restart_loading {
            self.started = now;
        }
        if self.animation.module_count().is_none()
            && let Some(qr) = qr
        {
            self.animation.handoff(
                Arc::new(PreparedQr::from_matrix(qr)),
                now.duration_since(self.started),
            );
        }
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn module_count(&self) -> Option<i32> {
        self.animation.module_count()
    }

    pub fn frame(&self, reduced_motion: bool) -> Frame {
        self.animation.frame(self.started.elapsed(), reduced_motion)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn delayed_geometry_hands_off_for_the_same_challenge() {
        let mut visual = Visual::default();
        let start = visual.started;
        let identity = Some(("operation".into(), Some(1)));
        visual.update_at(identity.clone(), None, false, start);
        let qr = crate::qr::Matrix::from_payload(b"delayed challenge").unwrap();
        let arrival = start + Duration::from_secs(2);
        visual.update_at(identity, Some(&qr), false, arrival);
        assert_eq!(visual.started, start);
        assert_eq!(visual.module_count(), Some(qr.size()));
        assert!(
            !visual
                .animation
                .frame(Duration::from_secs(2), false)
                .complete
        );
        assert!(
            visual
                .animation
                .frame(Duration::from_secs(4), false)
                .complete
        );
    }

    #[test]
    fn challenge_identity_preserves_playback_and_replacement_discards_old_geometry() {
        let mut visual = Visual::default();
        let start = visual.started;
        let arrival = start + Duration::from_secs(2);
        let qr = crate::qr::Matrix::from_payload(b"first challenge").unwrap();
        let identity = Some(("operation".into(), Some(1)));
        visual.update_at(identity.clone(), Some(&qr), false, arrival);
        assert_eq!(visual.started, start);
        assert!(visual.frame(true).complete);

        let trigger = visual.animation.frame(Duration::from_secs(3), false);
        visual.update_at(identity, Some(&qr), false, arrival + Duration::from_secs(1));
        assert_eq!(visual.started, start);
        let repeated = visual.animation.frame(Duration::from_secs(3), false);
        assert_eq!(trigger.rectangles.len(), repeated.rectangles.len());
        for (a, b) in trigger.rectangles.iter().zip(&repeated.rectangles) {
            assert_eq!(
                (a.x, a.y, a.width, a.opacity),
                (b.x, b.y, b.width, b.opacity)
            );
        }

        let replacement = arrival + Duration::from_secs(2);
        visual.update_at(
            Some(("operation".into(), Some(2))),
            None,
            false,
            replacement,
        );
        assert_eq!(visual.started, replacement);
        assert_eq!(visual.module_count(), None);
        assert!(!visual.frame(true).complete);
        visual.update_at(None, None, true, replacement + Duration::from_secs(1));
        assert_eq!(visual.module_count(), None);
    }
}
