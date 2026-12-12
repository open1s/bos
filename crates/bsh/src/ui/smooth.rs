//! Smooth scrolling for the centre column.

/// How much of the remaining distance one frame covers.
pub(crate) const EASE: f32 = 0.6;

/// Below this the target is considered reached and the animation stops, so the
/// shell stops asking for frames.
const SETTLED: f32 = 0.25;

/// One region's eased scroll.
#[derive(Default, Clone, Copy)]
pub(crate) struct Smooth {
    /// Where the offset is heading, or `None` when nothing is animating.
    target: Option<f32>,
}

impl Smooth {
    /// Aim at `offset` (GPUI's scrolled-down offset is negative).
    pub(crate) fn aim(&mut self, offset: f32) {
        self.target = Some(offset);
    }

    /// Where the offset is heading, or `None` when nothing is animating.
    pub(crate) fn target(&self) -> Option<f32> {
        self.target
    }

    /// Whether a frame is still needed.
    pub(crate) fn animating(&self) -> bool {
        self.target.is_some()
    }

    /// Move a target already aimed at, without restarting the motion.
    pub(crate) fn shift(&mut self, delta: f32) {
        if let Some(target) = self.target {
            self.target = Some(target + delta);
        }
    }

    /// The next offset, given the live one.
    pub(crate) fn step(&mut self, current: f32) -> Option<f32> {
        let target = self.target?;
        let remaining = target - current;
        if remaining.abs() <= SETTLED {
            self.target = None;
            return Some(target);
        }
        Some(current + remaining * EASE)
    }
}

/// What one wheel event asks for, and where it lands.
pub(crate) fn wheel_target(current: f32, delta: f32, max: f32) -> f32 {
    (current + delta).clamp(-max, 0.0)
}

/// Split one wheel delta between an inner scroller and the one outside it.
pub(crate) fn split_wheel(target: f32, dy: f32, max: f32) -> (f32, f32) {
    let current = target.clamp(-max, 0.0);
    let next = (current + dy).clamp(-max, 0.0);
    (next, dy - (next - current))
}

#[cfg(test)]
mod tests {
    use super::{Smooth, split_wheel, wheel_target};

    /// An eased scroll walks towards its target instead of jumping to it, and it
    /// stops asking for frames once it arrives.
    #[test]
    fn a_smooth_scroll_eases_in_and_settles() {
        let mut smooth = Smooth::default();
        smooth.aim(-160.0);
        assert!(smooth.animating());
        let first = smooth.step(0.0).expect("a first step");
        assert!(first < 0.0, "it moves towards the target");
        assert!(first > -160.0, "but does not jump the whole way: {first}");

        let mut current = first;
        let mut frames = 1;
        while let Some(next) = smooth.step(current) {
            current = next;
            frames += 1;
            assert!(frames < 100, "the animation terminates");
        }
        assert_eq!(current, -160.0, "and lands exactly on the target");
        assert!(!smooth.animating(), "then stops asking for frames");
    }

    /// The wheel clamps at both ends of the scroller's range.
    /// A scroller with room takes the whole delta; nothing chains.
    #[test]
    fn a_body_with_room_keeps_the_whole_wheel() {
        assert_eq!(
            split_wheel(-100.0, -50.0, 500.0),
            (-150.0, 0.0),
            "room absorbs it"
        );
    }

    /// A scroller already at its end takes none of it.
    #[test]
    fn a_body_at_its_end_passes_the_whole_wheel() {
        assert_eq!(
            split_wheel(-220.0, -120.0, 220.0),
            (-220.0, -120.0),
            "the outer scroller gets the event"
        );
    }

    /// A notch that outruns the room splits: the box lands on its end and the
    /// outer scroller gets exactly the difference.
    #[test]
    fn a_body_with_part_of_the_room_left_splits_the_notch() {
        assert_eq!(
            split_wheel(-100.0, -120.0, 140.0),
            (-140.0, -80.0),
            "40 fits, 80 chains"
        );
    }

    /// The split is symmetric at the top: a scroller 10px from its top hands the
    /// rest of an upward notch out.
    #[test]
    fn the_split_is_symmetric_at_the_top() {
        assert_eq!(
            split_wheel(-10.0, 120.0, 500.0),
            (0.0, 110.0),
            "10 fits, 110 chains"
        );
    }

    /// A body whose content shrank under the target is clamped by a delta it never
    /// asked for, and nothing chains: the clamp is bookkeeping, not a scroll.
    #[test]
    fn a_shrunk_body_clamps_without_consuming_a_delta() {
        assert_eq!(
            split_wheel(-300.0, 0.0, 200.0),
            (-200.0, 0.0),
            "the target lands in range"
        );
    }

    /// A body with no overflow at all has no room to take, so the whole wheel
    /// chains: the dead zone is this case, not a branch.
    #[test]
    fn a_body_that_fits_passes_everything() {
        assert_eq!(
            split_wheel(0.0, -120.0, 0.0),
            (0.0, -120.0),
            "no room means all of it chains"
        );
    }

    #[test]
    fn a_wheel_never_scrolls_past_an_end() {
        assert_eq!(wheel_target(0.0, 300.0, 500.0), 0.0, "not above the top");
        assert_eq!(
            wheel_target(-500.0, -300.0, 500.0),
            -500.0,
            "not past the end"
        );
        assert_eq!(
            wheel_target(-100.0, -50.0, 500.0),
            -150.0,
            "otherwise it moves"
        );
    }
}
