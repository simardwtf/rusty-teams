//! When lost graphics are set up again, and when that is given up.
//!
//! A driver that starts again takes a moment, so there are several tries with time between them.
//! Setting up can work and drawing still fail: that counts like a try that did not work, or all
//! tries would be used up at once.

use std::time::{Duration, Instant};

/// How often and how long graphics that were lost are looked for.
const WAIT: Duration = Duration::from_millis(500);
const TRIES: u32 = 10;

#[derive(Default)]
pub(super) struct Rebuild {
    /// How often they were lost since the last picture that was drawn.
    lost: u32,
    /// When to set them up again.
    pub(super) next: Option<Instant>,
    /// It is not tried any more. Only a test says so at once.
    pub(super) given_up: bool,
}

impl Rebuild {
    /// Setting them up or drawing has failed. The first time this is answered at once.
    pub(super) fn has_failed(&mut self, now: Instant) {
        self.lost += 1;
        let wait = if self.lost == 1 { Duration::ZERO } else { WAIT };
        self.next = Some(now + wait);
    }

    /// Something else took them away, as when the computer sleeps. That says nothing about how
    /// well they work, and a hidden tab draws nothing that would show it.
    pub(super) fn is_needed(&mut self, now: Instant) {
        self.lost = 0;
        self.has_failed(now);
    }

    /// A picture was drawn.
    pub(super) fn works(&mut self) {
        self.lost = 0;
    }

    /// Whether to set them up now, once for each time they were lost.
    pub(super) fn is_due(&mut self, now: Instant) -> bool {
        self.next.take_if(|next| *next <= now).is_some()
    }

    pub(super) fn is_hopeless(&self) -> bool {
        self.given_up || self.lost > TRIES
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    /// Lets time pass until it is given up, for at most a minute. `works` says for each try
    /// whether setting up works and whether drawing does then. The answer is when it was tried, in
    /// milliseconds after `begin`.
    fn tries(
        rebuild: &mut Rebuild,
        begin: Instant,
        works: impl Fn(usize) -> (bool, bool),
    ) -> Vec<u32> {
        let mut tries = Vec::new();
        for ms in 0..60_000 {
            let now = begin + ms * MS;
            // As often as the loop comes round while it has something to do.
            while rebuild.is_due(now) {
                if rebuild.is_hopeless() {
                    return tries;
                }
                tries.push(ms);
                match works(tries.len()) {
                    (true, true) => rebuild.works(),
                    _ => rebuild.has_failed(now),
                }
            }
        }
        tries
    }

    #[test]
    fn a_picture_that_fails_each_time_is_tried_for_seconds() {
        let (mut rebuild, begin) = (Rebuild::default(), Instant::now());
        rebuild.has_failed(begin);
        // At once, and then with time for the driver.
        let expected: Vec<u32> = (0..10).map(|time| time * 500).collect();
        assert_eq!(tries(&mut rebuild, begin, |_| (true, false)), expected);
        assert!(rebuild.is_hopeless());
    }

    #[test]
    fn a_driver_that_is_gone_is_looked_for_as_long() {
        let (mut rebuild, begin) = (Rebuild::default(), Instant::now());
        rebuild.is_needed(begin);
        let tried = tries(&mut rebuild, begin, |_| (false, false));
        assert_eq!(tried[..3], [0, 500, 1000]);
        assert_eq!(tried.len(), 10);
        assert!(rebuild.is_hopeless());
    }

    #[test]
    fn one_that_comes_back_starts_a_new_count() {
        let (mut rebuild, begin) = (Rebuild::default(), Instant::now());
        for hour in 0..50 {
            let begin = begin + Duration::from_secs(3600 * hour);
            rebuild.has_failed(begin);
            assert_eq!(
                tries(&mut rebuild, begin, |tried| (true, tried == 3)),
                [0, 500, 1000]
            );
        }
        assert!(!rebuild.is_hopeless());
    }

    #[test]
    fn a_sleep_is_no_failure() {
        let (mut rebuild, begin) = (Rebuild::default(), Instant::now());
        for _ in 0..50 {
            rebuild.is_needed(begin);
            assert!(rebuild.is_due(begin) && !rebuild.is_due(begin));
            assert!(!rebuild.is_hopeless());
        }
    }
}
