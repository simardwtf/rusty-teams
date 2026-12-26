//! Files the user drops on the tab.
//!
//! Teams hears of them only when they are dropped, so the whole drag is played at once: it enters
//! the window at that place, waits until the program takes it, and is dropped. The user's own
//! pointer stays out of it meanwhile and is afterwards where it is by then.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use smithay::input::Seat;
use smithay::input::pointer::{GrabStartData, MotionEvent};
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::wayland_server::protocol::wl_data_device_manager::DndAction;
use smithay::utils::{Physical, Point, SERIAL_COUNTER};
use smithay::wayland::selection::data_device::{ServerDndGrabHandler, SourceMetadata, start_dnd};
use surface::Button;

use super::Desktop;
use super::clipboard::Content;
use super::input::code;

/// How long a program may take to say that it takes the files, and then to read which ones.
const LIMIT: Duration = Duration::from_secs(2);
const FILES: &str = "text/uri-list";

#[derive(Default)]
pub(super) struct Drops {
    /// Counts the drags, so that the end of an older one means nothing.
    drags: u64,
    stage: Stage,
    /// The program wants the files, and in a way that is offered. It says both on its own.
    accepted: bool,
    agreed: bool,
    /// The files of the last drag. A program may read them late.
    list: Content,
    /// Dropped while another drag was still played.
    waiting: VecDeque<(Point<f64, Physical>, Content)>,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Stage {
    #[default]
    Idle,
    /// Over the window, until the program takes it.
    Hovers,
    /// Dropped, until the program has read what it is.
    Dropped,
}

impl Desktop {
    pub(super) fn drop_files(&mut self, x: f32, y: f32, paths: &[PathBuf]) {
        let list = uri_list(paths);
        if list.is_empty() {
            return;
        }
        let drop = (self.area.point(x, y), Rc::new(list));
        self.drops.waiting.push_back(drop);
        if self.drops.stage == Stage::Idle {
            self.play_next_drag();
        }
    }

    /// The pointer of the desktop belongs to the files, not to the user.
    pub(super) fn is_playing_drag(&self) -> bool {
        self.drops.stage == Stage::Hovers
    }

    fn play_next_drag(&mut self) {
        self.drops.stage = Stage::Idle;
        let Some((at, list)) = self.drops.waiting.pop_front() else {
            return;
        };
        // As with a click elsewhere.
        self.dismiss_menu();
        self.end_drag();
        let drops = &mut self.drops;
        drops.drags += 1;
        drops.stage = Stage::Hovers;
        (drops.accepted, drops.agreed) = (false, false);
        drops.list = list;

        let location = at.to_logical(self.area.scale());
        let under = self.scene().under(at);
        let focus = under.map(|(surface, inside)| (surface, location - inside));
        let (display, seat) = (self.display.clone(), self.seat.clone());
        let start = GrabStartData {
            focus: None,
            button: code(Button::Left),
            location,
        };
        let files = SourceMetadata {
            mime_types: vec![FILES.into()],
            dnd_action: DndAction::Copy,
        };
        let serial = SERIAL_COUNTER.next_serial();
        start_dnd(&display, &seat, self, serial, Some(start), None, files);
        let event = MotionEvent {
            location,
            serial,
            time: self.now(),
        };
        let pointer = self.pointer.clone();
        pointer.motion(self, focus, &event);
        pointer.frame(self);
        self.wait_for_program();
    }

    /// Goes on without the program when that says nothing.
    fn wait_for_program(&mut self) {
        let (drag, stage) = (self.drops.drags, self.drops.stage);
        let limit = Timer::from_duration(LIMIT);
        let limited = self.events.insert_source(limit, move |_, _, desktop| {
            if (desktop.drops.drags, desktop.drops.stage) == (drag, stage) {
                desktop.go_on_with_drag();
            }
            TimeoutAction::Drop
        });
        if limited.is_err() {
            self.go_on_with_drag();
        }
    }

    fn go_on_with_drag(&mut self) {
        match self.drops.stage {
            Stage::Idle => {}
            Stage::Hovers => self.let_files_go(),
            Stage::Dropped => self.play_next_drag(),
        }
    }

    /// Drops the files if the program takes them; otherwise the drag is over. The pointer is the
    /// user's again.
    pub(super) fn let_files_go(&mut self) {
        if self.drops.stage != Stage::Hovers {
            return;
        }
        let pointer = self.pointer.clone();
        // The end of the grab is the drop.
        pointer.unset_grab(self, SERIAL_COUNTER.next_serial(), self.now());
        pointer.frame(self);
        let taken = self.drops.accepted && self.drops.agreed;
        self.drops.stage = Stage::Dropped;
        self.pointed = None;
        if self.pointer_at.is_some() {
            self.point();
        } else {
            self.move_to(None, pointer.current_location());
        }
        if taken {
            self.wait_for_program();
        } else {
            self.play_next_drag();
        }
    }

    /// The program has said something about the drag.
    fn hear_about_drag(&mut self) {
        let (drops, drag) = (&self.drops, self.drops.drags);
        if drops.accepted && drops.agreed && drops.stage == Stage::Hovers {
            // It can be dropped only after this has returned.
            self.events.insert_idle(move |desktop| {
                let drops = &desktop.drops;
                // It may have thought better of it.
                if drops.drags == drag && drops.accepted && drops.agreed {
                    desktop.let_files_go();
                }
            });
        }
    }
}

impl ServerDndGrabHandler for Desktop {
    fn accept(&mut self, kind: Option<String>, _: Seat<Desktop>) {
        self.drops.accepted = kind.is_some_and(|kind| kind == FILES);
        self.hear_about_drag();
    }

    fn action(&mut self, action: DndAction, _: Seat<Desktop>) {
        self.drops.agreed = !action.is_empty();
        self.hear_about_drag();
    }

    fn send(&mut self, _: String, pipe: OwnedFd, _: Seat<Desktop>) {
        self.write_to(pipe, self.drops.list.clone());
    }

    fn finished(&mut self, _: Seat<Desktop>) {
        if self.drops.stage == Stage::Dropped {
            let drag = self.drops.drags;
            self.events.insert_idle(move |desktop| {
                if (desktop.drops.drags, desktop.drops.stage) == (drag, Stage::Dropped) {
                    desktop.play_next_drag();
                }
            });
        }
    }
}

/// The addresses of the files, one in a line. Only a whole path has one.
fn uri_list(paths: &[PathBuf]) -> Vec<u8> {
    let mut list = String::new();
    for path in paths.iter().filter(|path| path.is_absolute()) {
        list.push_str("file://");
        escape(path, &mut list);
        list.push_str("\r\n");
    }
    list.into_bytes()
}

/// A path is bytes, whatever they mean. All but the ones no address needs to escape are escaped.
fn escape(path: &Path, into: &mut String) {
    for byte in path.as_os_str().as_bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'/' | b'-' | b'.' | b'_' | b'~' => {
                into.push(char::from(*byte));
            }
            // Writing to a string cannot fail.
            _ => drop(write!(into, "%{byte:02X}")),
        }
    }
}
