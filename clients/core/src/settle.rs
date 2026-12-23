//! Wait for the screen to react to an action, then let it settle.
//!
//! A damage-driven capture (PipeWire on Wayland) delivers a frame only when
//! the compositor redraws, so "a new frame arrived" means "something on screen
//! changed", however small (a row unfolding, a checkbox ticking). After an
//! action the client waits for the first such frame, then until no new frame
//! comes for a short quiet window, so the brain sees the finished change
//! instead of the first pixel of an animation. A caret blink (about every
//! 500 ms) does not hold the wait open; a spinner that never stops is cut off
//! by a cap. Backends that cannot tell when a frame arrived (X11 polling,
//! Windows) take a fixed short delay instead (`FALLBACK_DELAY`).

use std::time::{Duration, Instant};

/// How long to wait for the first changed frame after an action.
pub const FIRST_CHANGE: Duration = Duration::from_millis(1500);
/// No new frame for this long: the screen has settled.
pub const QUIET: Duration = Duration::from_millis(120);
/// The same outside Drive mode. The brain plans on the element table there,
/// which an animation does not change, and what comes later is looked for and
/// sent as well (`session::LATE_LOOK`).
pub const QUIET_ELEMENTS: Duration = Duration::from_millis(50);
/// And the longest it waits for that quiet there: a GTK 4 button fades for
/// 200 ms after the press has long done its work.
pub const SETTLE_CAP_ELEMENTS: Duration = Duration::from_millis(100);
/// The longest the settle phase runs after the first change (animations).
pub const SETTLE_CAP: Duration = Duration::from_millis(800);
/// Backends without frame notifications capture this long after an action.
pub const FALLBACK_DELAY: Duration = Duration::from_millis(200);
/// The same after a press that did its work late
/// (`Accessibility::press_pending`), counted from then.
pub const LATE_PRESS_DELAY: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Timing {
    pub first_change: Duration,
    pub quiet: Duration,
    pub cap: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            first_change: FIRST_CHANGE,
            quiet: QUIET,
            cap: SETTLE_CAP,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Frames arrived and then stopped for the quiet window.
    Settled { frames: u32 },
    /// Frames kept coming until the cap (an animation): capture anyway.
    Capped { frames: u32 },
    /// No frame within `first_change`: the screen did not change.
    NoChange,
}

/// Run the wait. `wait(after, timeout)` blocks until a frame newer than serial
/// `after` arrives (returning the newest serial) or `timeout` passes (None).
/// `start` is the serial read before the action ran.
pub fn settle(
    start: u64,
    timing: Timing,
    mut wait: impl FnMut(u64, Duration) -> Option<u64>,
    mut now: impl FnMut() -> Instant,
) -> Outcome {
    let Some(mut last) = wait(start, timing.first_change) else {
        return Outcome::NoChange;
    };
    let first = now();
    let mut frames = 1;
    loop {
        let left = timing.cap.saturating_sub(now().saturating_duration_since(first));
        if left.is_zero() {
            return Outcome::Capped { frames };
        }
        match wait(last, timing.quiet.min(left)) {
            None if left <= timing.quiet => return Outcome::Capped { frames },
            None => return Outcome::Settled { frames },
            Some(serial) => {
                last = serial.max(last);
                frames += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// A scripted damage source on a virtual clock: frames arrive at the
    /// given offsets (ms) from the action.
    fn run(arrivals: &[u64]) -> (Outcome, u64) {
        let clock = Cell::new(0u64);
        let base = Instant::now();
        let wait = |after: u64, timeout: Duration| {
            let deadline = clock.get() + timeout.as_millis() as u64;
            // Frame n (1-based) arrives at arrivals[n - 1].
            match arrivals.get(after as usize) {
                Some(&at) if at <= deadline => {
                    clock.set(clock.get().max(at));
                    // Every frame that has arrived by now counts.
                    let newest = arrivals.iter().filter(|&&a| a <= clock.get()).count() as u64;
                    Some(newest)
                }
                _ => {
                    clock.set(deadline);
                    None
                }
            }
        };
        let out = settle(0, Timing::default(), wait, || base + Duration::from_millis(clock.get()));
        (out, clock.get())
    }

    #[test]
    fn no_frame_means_no_change() {
        assert_eq!(run(&[]), (Outcome::NoChange, 1500));
        assert_eq!(run(&[1600]), (Outcome::NoChange, 1500));
    }

    #[test]
    fn one_small_change_settles_after_the_quiet_window() {
        // A row unfolds 40 ms after the click: done at 40 + 120 ms.
        assert_eq!(run(&[40]), (Outcome::Settled { frames: 1 }, 160));
    }

    #[test]
    fn a_short_animation_is_waited_out() {
        let (out, t) = run(&[30, 46, 62, 78, 94, 110]);
        assert_eq!(out, Outcome::Settled { frames: 6 });
        assert_eq!(t, 230);
    }

    #[test]
    fn a_caret_blink_does_not_hold_the_wait_open() {
        // The change at 50 ms, then a caret blink every 500 ms.
        assert_eq!(run(&[50, 550, 1050]), (Outcome::Settled { frames: 1 }, 170));
    }

    #[test]
    fn an_endless_spinner_is_cut_off_by_the_cap() {
        let spinner: Vec<u64> = (1..200).map(|i| 20 + i * 16).collect();
        let (out, t) = run(&spinner);
        assert!(matches!(out, Outcome::Capped { .. }), "{out:?}");
        assert!(t <= 36 + 800 + 16, "{t}");
    }
}
