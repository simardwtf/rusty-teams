//! When the next turn may be.
//!
//! In sight there are 60 turns a second, as on a usual screen. Evenly apart they would make typing
//! slow in a program that is drawing something else, too: the picture that is ready waits for its
//! turn, only after that the program looks at the key, and the answer waits for a turn again. So
//! both of these come at once after a key or a click, and the turns that follow come later by the
//! same time.

use std::time::{Duration, Instant};

/// The time between two turns, over time.
pub(super) const FRAME: Duration = Duration::from_nanos(16_666_667);
/// The picture that is ready when the user presses something, and the one that answers it.
const AT_ONCE: u32 = 2;
/// Out of sight a program may still want a turn to go on with its work, and gets one a second.
const HIDDEN: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(super) struct Pace {
    last: Option<Instant>,
    /// When the turns taken so far would be over if they had been a frame time apart.
    used_up: Option<Instant>,
    /// How many may still come at once.
    at_once: u32,
}

impl Pace {
    /// The user has pressed something and looks for the answer.
    pub(super) fn hurry(&mut self) {
        self.at_once = AT_ONCE;
    }

    pub(super) fn next(&self, in_sight: bool, now: Instant) -> Instant {
        let next = match (in_sight, self.used_up) {
            (false, _) => self.last.map(|last| last + HIDDEN),
            // Whoever presses something all the time gets no more than this ahead.
            (true, Some(end)) if self.at_once > 0 => end.checked_sub(FRAME * AT_ONCE),
            (true, end) => end,
        };
        next.map_or(now, |next| next.max(now))
    }

    pub(super) fn take(&mut self, now: Instant) {
        self.last = Some(now);
        self.used_up = Some(self.used_up.map_or(now, |end| end.max(now)) + FRAME);
        self.at_once = self.at_once.saturating_sub(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The next turns of a program that always wants one, in milliseconds after `begin`.
    fn turns(pace: &mut Pace, begin: Instant, from: u64, count: usize) -> Vec<u128> {
        let mut now = begin + Duration::from_millis(from);
        let turn = |_| {
            now = pace.next(true, now);
            pace.take(now);
            (now - begin).as_millis()
        };
        (0..count).map(turn).collect()
    }

    #[test]
    fn turns_are_a_frame_apart_and_two_come_at_once_after_a_key() {
        let (mut pace, begin) = (Pace::default(), Instant::now());
        assert_eq!(turns(&mut pace, begin, 0, 4), [0, 16, 33, 50]);
        pace.hurry();
        // The next one would be at 66. Those after the two make up for it.
        assert_eq!(turns(&mut pace, begin, 55, 4), [55, 55, 100, 116]);
        // Nothing is saved up in a quiet moment.
        assert_eq!(turns(&mut pace, begin, 900, 3), [900, 916, 933]);
    }

    #[test]
    fn there_are_never_more_than_sixty_a_second_over_time() {
        let (mut pace, begin) = (Pace::default(), Instant::now());
        let (mut count, mut now) = (0, begin);
        // A key every five milliseconds, and a program that draws all the time.
        while now < begin + Duration::from_secs(10) {
            pace.hurry();
            let until = now + Duration::from_millis(5);
            while pace.next(true, now) <= until {
                now = pace.next(true, now);
                pace.take(now);
                count += 1;
            }
            now = until;
        }
        assert!((600..=603).contains(&count), "{count}");
    }

    #[test]
    fn out_of_sight_there_is_one_a_second() {
        let (mut pace, begin) = (Pace::default(), Instant::now());
        assert_eq!(pace.next(false, begin), begin);
        pace.take(begin);
        pace.hurry();
        assert_eq!(pace.next(false, begin), begin + HIDDEN);
        let later = begin + 3 * HIDDEN;
        assert_eq!(pace.next(false, later), later);
        // Back in sight there is no need to wait for that.
        pace.take(later);
        assert_eq!(pace.next(true, later + FRAME), later + FRAME);
    }
}
