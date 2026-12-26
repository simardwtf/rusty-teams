//! How a program is brought to its end without losing anything.
//!
//! It is only ever asked, as with the X of its window. MailCraft then saves what is being written,
//! writes its mailbox and may ask something. But when a save has failed it takes the next request
//! for "leave without saving". So one wish of the user is one request, whoever passes it on: Teams
//! that quits, Teams that has gone, a signal.
//!
//! Once this desktop has to end, because Teams has gone or nothing can be drawn any more, the
//! program is waited for. A mailbox after a large download takes minutes to write, so a program
//! that writes gets more time. The end of the desktop is the only force there is: MailCraft still
//! writes its mailbox then. No signal is ever sent to the program.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::time::{Duration, Instant};

use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{Interest, LoopHandle, Mode, PostAction};
use surface::{Ended, Input};

use super::{Desktop, alone, program};
use crate::wire::{Report, Waits};
use crate::{CLOSE_LIMIT, CLOSE_WAIT, MARKER};

/// Whoever writes more than this in a minute is still saving. A program that only waits writes a
/// line into its log now and then.
const STILL_SAVING: u64 = 1_000_000;

impl Default for Waits {
    fn default() -> Waits {
        Waits {
            minute: Duration::from_secs(60),
            wait: CLOSE_WAIT,
            limit: CLOSE_LIMIT,
        }
    }
}

#[derive(Default)]
pub(super) struct Closing {
    request: Request,
    pub(super) waits: Waits,
    /// This desktop ends when that is over, if the program does not end before.
    wait: Option<Wait>,
}

impl Closing {
    /// The program said no, or asked something, and the user works on.
    pub(super) fn the_user_goes_on(&mut self) {
        self.request.used();
    }

    fn is_ending(&self) -> bool {
        self.wait.is_some()
    }

    /// When the wait has to be looked at again.
    pub(super) fn due(&self) -> Option<Instant> {
        self.wait.as_ref().map(Wait::due)
    }
}

/// Whether the user works in the program with this, so that a request to close before it is
/// settled. Looking around is no work.
pub(super) fn is_use(input: &Input) -> bool {
    matches!(
        input,
        Input::Button { down: true, .. }
            | Input::Key { down: true, .. }
            | Input::Text(_)
            | Input::Drop { .. }
    )
}

/// The one request to close.
#[derive(Clone, Copy, Default, PartialEq)]
enum Request {
    #[default]
    None,
    /// There was no window to ask yet.
    Wanted,
    /// From when it was sent until the user has worked in the program again.
    Open,
}

impl Request {
    /// Somebody wants the program to close. Says whether to ask it now.
    fn wish(&mut self, has_window: bool) -> bool {
        let ask = *self != Request::Open && has_window;
        if ask {
            *self = Request::Open;
        } else if *self == Request::None {
            *self = Request::Wanted;
        }
        ask
    }

    /// Says whether to ask the window that has opened, which only the main one is.
    fn window_opened(&mut self, has_main: bool) -> bool {
        *self == Request::Wanted && self.wish(has_main)
    }

    fn used(&mut self) {
        // Without a window there was nothing to use: a wish from then still holds.
        if *self == Request::Open {
            *self = Request::None;
        }
    }
}

/// How much each process has written to disks so far, in bytes.
type Written = HashMap<u32, u64>;

/// Waiting for a program that was asked to close. A computer that sleeps does not wait.
struct Wait {
    waits: Waits,
    began: Instant,
    /// When it last wrote more than a little.
    quiet_since: Instant,
    minute: Instant,
    written: Written,
}

impl Wait {
    fn begin(waits: Waits, now: Instant, written: Written) -> Wait {
        Wait {
            waits,
            began: now,
            quiet_since: now,
            minute: now,
            written,
        }
    }

    fn due(&self) -> Instant {
        let minute = self.minute + self.waits.minute;
        minute.min(self.end())
    }

    fn end(&self) -> Instant {
        let end = self.quiet_since + self.waits.wait;
        end.min(self.began + self.waits.limit)
    }

    /// Whether the program has had its time. `written` is asked once a minute, and before the end.
    fn is_over(&mut self, now: Instant, written: impl FnOnce() -> Written) -> bool {
        if now >= self.due() {
            let written = written();
            let more = written.iter().map(|(process, now)| {
                let before = self.written.get(process).copied().unwrap_or(0);
                now.saturating_sub(before)
            });
            if more.sum::<u64>() > STILL_SAVING {
                self.quiet_since = now;
            }
            self.written = written;
            self.minute = now;
        }
        now >= self.end()
    }
}

/// What the program and the processes it started have written.
fn written(program: u32) -> Written {
    let Ok(processes) = fs::read_dir("/proc") else {
        return Written::new();
    };
    processes
        .filter_map(|process| process.ok()?.file_name().to_str()?.parse().ok())
        .filter(|process| *process == program || program::is_ours(*process) && is_marked(*process))
        .filter_map(|process| Some((process, written_by(process)?)))
        .collect()
}

/// Whether a process belongs to the program. The browser or the viewer it opened something with
/// does not: that one got the user's own environment back, and may write for hours.
fn is_marked(process: u32) -> bool {
    let env = fs::read(format!("/proc/{process}/environ")).unwrap_or_default();
    let mut env = env.split(|byte| *byte == 0);
    env.any(|line| {
        let value = line.strip_prefix(MARKER.as_bytes());
        value.is_some_and(|value| value.starts_with(b"="))
    })
}

fn written_by(process: u32) -> Option<u64> {
    let counts = fs::read_to_string(format!("/proc/{process}/io")).ok()?;
    let mut counts = counts.lines();
    let count = counts.find_map(|line| line.strip_prefix("write_bytes: "))?;
    count.parse().ok()
}

/// Ends the desktop when `told` becomes readable.
pub(super) fn end_when_told(
    told: OwnedFd,
    events: &LoopHandle<'static, Desktop>,
) -> io::Result<()> {
    let told = Generic::new(told, Interest::READ, Mode::Level);
    let source = events.insert_source(told, |_, _, desktop| {
        desktop.end();
        // Told again, it does nothing more.
        Ok(PostAction::Remove)
    });
    source.map_err(|error| io::Error::from(error.error))?;
    Ok(())
}

impl Desktop {
    /// Asks the main window to close, unless it was asked already.
    pub(super) fn close(&mut self) {
        let has_window = self.main_window().is_some();
        if self.closing.request.wish(has_window) {
            self.send_close();
        }
    }

    /// A wish from before there was a window.
    pub(super) fn ask_the_first_window(&mut self) {
        let has_main = self.main_window().is_some();
        if self.closing.request.window_opened(has_main) {
            self.send_close();
        }
    }

    fn send_close(&self) {
        if let Some(main) = self.main_window() {
            main.send_close();
        }
    }

    /// Teams ended, or closed the tab without waiting.
    pub(super) fn teams_has_gone(&mut self) {
        self.teams.has_gone();
        self.end();
    }

    /// This desktop has to end. A Teams that is still there hears so at once and is not needed any
    /// more: a picture that stands still for minutes helps nobody. The program gets the time it
    /// needs to save, and is served meanwhile, but has no keyboard and is not seen any more.
    pub(super) fn end(&mut self) {
        if self.closing.is_ending() {
            return;
        }
        self.set_visible(false);
        self.teams.say_last(Report::Gone(Ended::Stopped));
        alone::let_go_of_output();
        self.close();
        let written = written(self.program.pid());
        let wait = Wait::begin(self.closing.waits, Instant::now(), written);
        self.closing.wait = Some(wait);
    }

    /// Whether this desktop ends now, and how. `program` is how the program ended, if it did.
    pub(super) fn is_over(&mut self, program: Option<Ended>) -> Option<Ended> {
        let Some(wait) = &mut self.closing.wait else {
            return program;
        };
        let pid = self.program.pid();
        let over = program.is_some() || wait.is_over(Instant::now(), || written(pid));
        // Which Teams has heard already.
        over.then_some(Ended::Stopped)
    }

    /// The last that happens before Teams hears that the program has ended.
    pub(super) fn leave_nothing(&mut self) {
        // It may have opened a page and ended at once.
        for address in self.outside.pages() {
            self.open_page(address);
        }
        if let Some(folder) = self.folder.take()
            && let Err(error) = folder.close()
        {
            log::warn!("the folder was not removed: {}", error.kind());
        }
    }
}

#[cfg(test)]
mod tests {
    use surface::{Button, Modifiers};

    use super::*;

    #[test]
    fn one_wish_is_one_request() {
        let mut request = Request::default();
        assert!(request.wish(true));
        // Teams asks again, goes, and a signal comes.
        assert!(!request.wish(true) && !request.wish(true) && !request.wish(false));
        assert!(!request.window_opened(true), "another window is not asked");
        assert!(!request.wish(true));
        request.used();
        assert!(!request.window_opened(true), "nobody wants it any more");
        assert!(request.wish(true));
        assert!(!request.wish(true));
    }

    #[test]
    fn a_wish_without_a_window_waits_for_one() {
        let mut request = Request::default();
        assert!(!request.wish(false) && !request.wish(false));
        request.used();
        // Another one came before the main window. The wish is not used up on it.
        assert!(!request.window_opened(false));
        assert!(request.window_opened(true));
        assert!(!request.window_opened(true) && !request.wish(true));
        // It came before the window, and is repeated just when that is there.
        let mut request = Request::default();
        assert!(!request.wish(false));
        assert!(request.wish(true));
    }

    #[test]
    fn only_work_in_the_program_settles_a_request() {
        let modifiers = Modifiers::default();
        let button = |down| Input::Button {
            x: 0.,
            y: 0.,
            button: Button::Left,
            down,
            modifiers,
        };
        let key = |down| Input::Key {
            name: "Enter".into(),
            modifiers,
            down,
        };
        let paths = Vec::new();
        let drop = Input::Drop {
            x: 0.,
            y: 0.,
            paths,
        };
        for input in [button(true), key(true), Input::Text("a".into()), drop] {
            assert!(is_use(&input), "{input:?}");
        }
        let at = Input::Move {
            x: 0.,
            y: 0.,
            modifiers,
        };
        let wheel = Input::Scroll {
            x: 0.,
            y: 0.,
            dx: 0.,
            dy: 60.,
            modifiers,
        };
        for input in [
            button(false),
            key(false),
            at,
            wheel,
            Input::Leave,
            Input::Focused,
            Input::FocusLost,
            Input::Modifiers(modifiers),
        ] {
            assert!(!is_use(&input), "{input:?}");
        }
    }

    /// The minute in which the wait is over for a program that writes this much in each minute, in
    /// megabytes, and then nothing.
    fn over_after(megabytes: &[u64]) -> u64 {
        let start = Instant::now();
        // What it wrote before does not count.
        let mut total = 7_000_000_000;
        let mut wait = Wait::begin(Waits::default(), start, Written::from([(1, total)]));
        for minute in 1.. {
            let now = start + Duration::from_secs(60 * minute);
            assert!(wait.due() <= now);
            total += megabytes.get(minute as usize - 1).unwrap_or(&0) * 1_000_000;
            assert!(!wait.is_over(now - Duration::from_millis(1), || panic!("too early")));
            if wait.is_over(now, || Written::from([(1, total)])) {
                return minute;
            }
        }
        unreachable!()
    }

    #[test]
    fn who_writes_gets_three_minutes_more_up_to_thirty() {
        assert_eq!(over_after(&[]), 3);
        assert_eq!(over_after(&[1, 1, 1, 1]), 3, "not more than a little");
        assert_eq!(over_after(&[2]), 4);
        assert_eq!(over_after(&[0, 0, 2]), 6, "just before the end");
        assert_eq!(over_after(&[50, 0, 0, 50]), 7);
        assert_eq!(over_after(&[2; 26]), 29);
        assert_eq!(over_after(&[2; 40]), 30);
    }

    #[test]
    fn processes_that_come_and_go_count_for_what_they_write() {
        let start = Instant::now();
        let minute = |count: u64| start + Duration::from_secs(60 * count);
        let mut wait = Wait::begin(Waits::default(), start, Written::from([(1, 5), (2, 9)]));
        // One that ends takes its count along, which hides nothing the others write.
        let mut look = |count, written: &[(u32, u64)]| {
            wait.is_over(minute(count), || written.iter().copied().collect());
            wait.quiet_since == minute(count)
        };
        assert!(look(1, &[(1, 2_000_005)]));
        assert!(look(2, &[(1, 2_000_005), (3, 1_500_000)]));
        assert!(!look(3, &[(1, 2_000_005)]));
        assert!(look(4, &[(1, 2_600_005), (4, 600_000)]));
    }

    #[test]
    fn this_process_has_written_something_somewhere() {
        assert!(written_by(std::process::id()).is_some());
        assert_eq!(written_by(0), None);
        assert!(!is_marked(std::process::id()));
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("60")
            .env(MARKER, "1")
            .spawn()
            .unwrap();
        let found = written(1).contains_key(&child.id());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(found);
    }
}
