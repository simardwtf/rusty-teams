//! The clipboard between Teams and the program.
//!
//! What Teams hands over is offered like the copy of another program, for as long as the tab has
//! the keyboard. What the program copies is read once and goes to Teams, when the user can have
//! meant it: over data-control a program can copy at any time, and what nobody copied must not
//! replace what the user has in the clipboard. Marked text, which a middle click pastes, stays
//! between the program's own windows.
//!
//! All content goes through pipes to and from programs that may be slow, stuck or gone. Nothing
//! here waits for them: each pipe is served when it can be, and only for some time.
//!
//! Nothing about a clipboard may be logged, not even how much it is or of which kind.

use std::io;
use std::os::fd::{AsFd as _, OwnedFd};
use std::rc::Rc;
use std::time::{Duration, Instant};

use rustix::buffer::spare_capacity;
use smithay::input::Seat;
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::calloop::{Interest, LoopHandle, Mode, PostAction, RegistrationToken};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{DisplayHandle, Resource as _};
use smithay::wayland::selection::data_device::{
    ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, clear_data_device_selection,
    request_data_device_client_selection, set_data_device_focus, set_data_device_selection,
};
use smithay::wayland::selection::ext_data_control::{
    DataControlHandler as ExtDataControlHandler, DataControlState as ExtDataControlState,
};
use smithay::wayland::selection::primary_selection::{
    PrimarySelectionHandler, PrimarySelectionState, set_primary_focus,
};
use smithay::wayland::selection::wlr_data_control::{
    DataControlHandler as WlrDataControlHandler, DataControlState as WlrDataControlState,
};
use smithay::wayland::selection::{SelectionHandler, SelectionSource, SelectionTarget};
use smithay::{
    delegate_data_control, delegate_data_device, delegate_ext_data_control,
    delegate_primary_selection,
};
use surface::{Clip, Secret};

use super::Desktop;
use crate::wire::{LONGEST_PNG, LONGEST_TEXT, Report};

/// How long after the tab has lost the keyboard a copy may still be the user's: the program can be
/// slow to answer the key, and the user quick to go on elsewhere.
const STILL_MEANT: Duration = Duration::from_secs(2);
/// How long a program may take to give what it copied.
const READ_LIMIT: Duration = Duration::from_secs(2);
/// How long one may take to read what it pastes. Programs give up earlier.
const WRITE_LIMIT: Duration = Duration::from_secs(10);
/// As much as is read at once, so that a large picture holds up nothing else. A pipe has no more.
const CHUNK: usize = 64 * 1024;

/// What a clipboard can hold, by the names programs have for it. The first one there is is read.
const TEXT: [&str; 5] = [
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain",
    "STRING",
    "TEXT",
];
const HTML: [&str; 2] = ["text/html", "text/html;charset=utf-8"];
const PNG: [&str; 1] = ["image/png"];
/// Password managers put this beside a password, with the word `secret`.
const HINT: [&str; 1] = ["x-kde-passwordManagerHint"];
const HINT_SECRET: &[u8] = b"secret";

/// The parts that are read of a copy.
#[derive(Clone, Copy, PartialEq)]
enum Part {
    Text,
    Html,
    Png,
    Hint,
}

impl Part {
    const ALL: [Part; 4] = [Part::Text, Part::Html, Part::Png, Part::Hint];

    fn names(self) -> &'static [&'static str] {
        match self {
            Part::Text => &TEXT,
            Part::Html => &HTML,
            Part::Png => &PNG,
            Part::Hint => &HINT,
        }
    }

    fn longest(self) -> usize {
        match self {
            Part::Text | Part::Html => LONGEST_TEXT,
            Part::Png => LONGEST_PNG,
            Part::Hint => CHUNK,
        }
    }
}

/// Shared with the pipes it is written to.
pub(super) type Content = Rc<Vec<u8>>;

pub(super) struct Clipboard {
    data_device: DataDeviceState,
    primary: PrimarySelectionState,
    ext_control: ExtDataControlState,
    wlr_control: WlrDataControlState,
    /// Counts what was copied, here and in Teams: what belongs to an older one comes too late.
    copies: u64,
    /// What Teams handed over, while that is what can be pasted.
    from_teams: Option<FromTeams>,
    /// What the program copied, while it is read.
    reading: Option<Reading>,
    /// When the tab lost the keyboard.
    left: Option<Instant>,
}

struct FromTeams {
    copy: u64,
    text: Option<Content>,
    html: Option<Content>,
    png: Option<Content>,
}

#[derive(Default)]
struct Reading {
    /// The parts that have not come yet.
    open: Vec<(Part, RegistrationToken)>,
    text: Option<Vec<u8>>,
    html: Option<Vec<u8>>,
    png: Option<Vec<u8>>,
    hint: Option<Vec<u8>>,
    /// There is a hint, whatever it says.
    hinted: bool,
}

impl Clipboard {
    pub(super) fn new(display: &DisplayHandle) -> Clipboard {
        let primary = PrimarySelectionState::new::<Desktop>(display);
        // Everybody who is let in belongs to the program.
        Clipboard {
            data_device: DataDeviceState::new::<Desktop>(display),
            ext_control: ExtDataControlState::new::<Desktop, _>(display, Some(&primary), |_| true),
            wlr_control: WlrDataControlState::new::<Desktop, _>(display, Some(&primary), |_| true),
            primary,
            copies: 0,
            from_teams: None,
            reading: None,
            left: None,
        }
    }
}

impl Desktop {
    /// Teams has something new to paste.
    pub(super) fn take_clipboard(&mut self, clip: Clip) {
        // It was on its way when the tab lost the keyboard.
        if !self.focused {
            return;
        }
        if clip == Clip::default() {
            self.forget_clipboard();
            return;
        }
        let copy = self.overtake();
        let mut names: Vec<&str> = Vec::new();
        if clip.text.is_some() {
            names.extend(TEXT);
        }
        if clip.html.is_some() {
            names.push(HTML[0]);
        }
        if clip.png.is_some() {
            names.extend(PNG);
        }
        self.clipboard.from_teams = Some(FromTeams {
            copy,
            text: clip.text.map(|text| Rc::new(text.into_bytes())),
            html: clip.html.map(|html| Rc::new(html.into_bytes())),
            png: clip.png.map(Rc::new),
        });
        let names = names.into_iter().map(str::to_owned).collect();
        set_data_device_selection::<Desktop>(&self.display, &self.seat, names, copy);
    }

    /// Takes back what Teams handed over. What the program copied itself stays.
    pub(super) fn forget_clipboard(&mut self) {
        if self.clipboard.from_teams.take().is_some() {
            clear_data_device_selection::<Desktop>(&self.display, &self.seat);
        }
    }

    /// The tab is about to lose the keyboard, if it has it.
    pub(super) fn leave_clipboard(&mut self) {
        if self.has_keyboard() {
            self.clipboard.left = Some(Instant::now());
        }
        self.forget_clipboard();
    }

    /// Whether the user can have made a copy that comes now.
    fn is_meant(&self) -> bool {
        let left = self.clipboard.left;
        self.has_keyboard() || left.is_some_and(|left| left.elapsed() < STILL_MEANT)
    }

    /// Only the program that has the keyboard is told what can be pasted.
    pub(super) fn show_clipboard_to(&self, window: Option<&WlSurface>) {
        let client = window.and_then(|window| window.client());
        set_data_device_focus::<Desktop>(&self.display, &self.seat, client.clone());
        set_primary_focus::<Desktop>(&self.display, &self.seat, client);
    }

    /// Something newer was copied. What was being read is not wanted any more.
    fn overtake(&mut self) -> u64 {
        if let Some(reading) = self.clipboard.reading.take() {
            for (_, pipe) in reading.open {
                self.events.remove(pipe);
            }
        }
        self.clipboard.copies += 1;
        self.clipboard.copies
    }

    /// Asks the program for what it copied.
    fn read_copy(&mut self, copy: u64, names: &[String]) {
        if copy != self.clipboard.copies {
            return;
        }
        let mut reading = Reading::default();
        for part in Part::ALL {
            let mut known = part.names().iter();
            let Some(name) = known.find(|name| names.iter().any(|there| there == *name)) else {
                continue;
            };
            reading.hinted |= part == Part::Hint;
            // One that cannot be asked for is missing, like one that never comes.
            if let Ok(pipe) = self.ask_for(copy, part, name) {
                reading.open.push((part, pipe));
            }
        }
        if reading.open.is_empty() {
            return;
        }
        self.clipboard.reading = Some(reading);
        let limit = Timer::from_duration(READ_LIMIT);
        let limited = self.events.insert_source(limit, move |_, _, desktop| {
            if copy == desktop.clipboard.copies {
                desktop.tell_copy();
            }
            TimeoutAction::Drop
        });
        if limited.is_err() {
            self.overtake();
        }
    }

    fn ask_for(&self, copy: u64, part: Part, name: &str) -> io::Result<RegistrationToken> {
        let (reader, writer) = io::pipe()?;
        rustix::io::ioctl_fionbio(&reader, true)?;
        request_data_device_client_selection::<Desktop>(&self.seat, name.into(), writer.into())
            .map_err(io::Error::other)?;
        let mut bytes = Vec::new();
        let reader = Generic::new(reader, Interest::READ, Mode::Level);
        let reading = self.events.insert_source(reader, move |_, pipe, desktop| {
            bytes.reserve(CHUNK);
            match rustix::io::read(pipe.as_fd(), spare_capacity(&mut bytes)) {
                Ok(0) => desktop.has_read(copy, part, Some(std::mem::take(&mut bytes))),
                Ok(_) if bytes.len() <= part.longest() => return Ok(PostAction::Continue),
                Err(rustix::io::Errno::AGAIN | rustix::io::Errno::INTR) => {
                    return Ok(PostAction::Continue);
                }
                // Too long, or broken.
                Ok(_) | Err(_) => desktop.has_read(copy, part, None),
            }
            Ok(PostAction::Remove)
        });
        reading.map_err(|error| error.error.into())
    }

    /// A part of a copy is whole, or will never be.
    fn has_read(&mut self, copy: u64, part: Part, bytes: Option<Vec<u8>>) {
        if copy != self.clipboard.copies {
            return;
        }
        let Some(reading) = &mut self.clipboard.reading else {
            return;
        };
        reading.open.retain(|(open, _)| *open != part);
        let place = match part {
            Part::Text => &mut reading.text,
            Part::Html => &mut reading.html,
            Part::Png => &mut reading.png,
            Part::Hint => &mut reading.hint,
        };
        *place = bytes;
        if reading.open.is_empty() {
            self.tell_copy();
        }
    }

    /// Tells Teams what the program copied, as far as it has come.
    fn tell_copy(&mut self) {
        let Some(reading) = self.clipboard.reading.take() else {
            return;
        };
        for (_, pipe) in &reading.open {
            self.events.remove(*pipe);
        }
        if let Some(report) = reading.report() {
            self.teams.say(report);
        }
    }

    /// Writes to a program that pastes or takes dropped files, as fast as that reads.
    pub(super) fn write_to(&self, pipe: OwnedFd, content: Content) {
        if rustix::io::ioctl_fionbio(&pipe, true).is_err() {
            return;
        }
        let mut done = 0;
        // Most fits at once.
        if write_some(&pipe, &content, &mut done) {
            return;
        }
        let pipe = Generic::new(pipe, Interest::WRITE, Mode::Level);
        let writing = self.events.insert_source(pipe, move |_, pipe, _| {
            Ok(if write_some(pipe.as_ref(), &content, &mut done) {
                PostAction::Remove
            } else {
                PostAction::Continue
            })
        });
        // Otherwise it is nothing that can be waited for. It ends here.
        if let Ok(writing) = writing {
            remove_after(&self.events, writing, WRITE_LIMIT);
        }
    }
}

/// Ends a source that has not ended by itself.
fn remove_after(events: &LoopHandle<'static, Desktop>, source: RegistrationToken, limit: Duration) {
    let limited = events.insert_source(Timer::from_duration(limit), move |_, _, desktop| {
        desktop.events.remove(source);
        TimeoutAction::Drop
    });
    if limited.is_err() {
        events.remove(source);
    }
}

/// Writes what fits now. Says whether that was the end, one way or the other.
fn write_some(pipe: &OwnedFd, content: &[u8], done: &mut usize) -> bool {
    let end = content.len().min(*done + CHUNK);
    match rustix::io::write(pipe, &content[*done..end]) {
        Ok(written) => {
            *done += written;
            *done == content.len()
        }
        Err(rustix::io::Errno::AGAIN | rustix::io::Errno::INTR) => false,
        // Nobody reads any more.
        Err(_) => true,
    }
}

impl Reading {
    /// `None` when nothing has come that Teams could use.
    fn report(self) -> Option<Report> {
        let there = |part: Option<Vec<u8>>| part.filter(|bytes| !bytes.is_empty());
        let text = |part| there(part).and_then(|bytes| String::from_utf8(bytes).ok());
        let clip = Clip {
            text: text(self.text),
            html: text(self.html),
            png: there(self.png),
        };
        // A hint that did not come may have said so, too.
        let secret = self.hinted
            && self
                .hint
                .is_none_or(|hint| hint.trim_ascii() == HINT_SECRET);
        if secret {
            return clip.text.map(|text| Report::Secret(Secret::new(text)));
        }
        (clip != Clip::default()).then_some(Report::Copied(clip))
    }
}

impl SelectionHandler for Desktop {
    /// The number of a copy, not its content: programs keep offers that were taken back.
    type SelectionUserData = u64;

    fn new_selection(
        &mut self,
        target: SelectionTarget,
        source: Option<SelectionSource>,
        _: Seat<Desktop>,
    ) {
        if target == SelectionTarget::Primary {
            return;
        }
        self.clipboard.from_teams = None;
        let copy = self.overtake();
        // Any other stays a copy of the program's own, and is not told later either.
        if let Some(source) = source.filter(|_| self.is_meant()) {
            let names = source.mime_types();
            // It can be read only after this has returned.
            self.events
                .insert_idle(move |desktop| desktop.read_copy(copy, &names));
        }
    }

    fn send_selection(
        &mut self,
        _: SelectionTarget,
        name: String,
        pipe: OwnedFd,
        _: Seat<Desktop>,
        copy: &u64,
    ) {
        let from_teams = self.clipboard.from_teams.as_ref();
        let Some(from_teams) = from_teams.filter(|from_teams| from_teams.copy == *copy) else {
            return;
        };
        let part = Part::ALL
            .into_iter()
            .find(|part| part.names().contains(&name.as_str()));
        let content = match part {
            Some(Part::Text) => &from_teams.text,
            Some(Part::Html) => &from_teams.html,
            Some(Part::Png) => &from_teams.png,
            Some(Part::Hint) | None => return,
        };
        if let Some(content) = content {
            self.write_to(pipe, content.clone());
        }
    }
}

impl DataDeviceHandler for Desktop {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.clipboard.data_device
    }
}

// The program may drag something from one of its windows to another.
impl ClientDndGrabHandler for Desktop {}

impl PrimarySelectionHandler for Desktop {
    fn primary_selection_state(&self) -> &PrimarySelectionState {
        &self.clipboard.primary
    }
}

impl ExtDataControlHandler for Desktop {
    fn data_control_state(&self) -> &ExtDataControlState {
        &self.clipboard.ext_control
    }
}

impl WlrDataControlHandler for Desktop {
    fn data_control_state(&self) -> &WlrDataControlState {
        &self.clipboard.wlr_control
    }
}

delegate_data_device!(Desktop);
delegate_primary_selection!(Desktop);
delegate_ext_data_control!(Desktop);
delegate_data_control!(Desktop);
