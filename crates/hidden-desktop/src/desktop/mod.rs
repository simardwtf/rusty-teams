//! The hidden desktop itself: a Wayland compositor without a screen, in the helper's process.
//!
//! One thread, one loop, and nothing in it waits. Something happens (Teams says something, a
//! program does, a picture is due), the state changes, and at the end of the round everybody hears
//! what is new. While nothing happens the process sleeps: there is no timer that runs all the time.

mod alone;
mod area;
mod buffers;
mod clipboard;
mod closing;
mod drops;
mod input;
mod pace;
mod program;
mod protocols;
mod render;
mod scene;
mod teams;
mod windows;

use std::fs::Permissions;
use std::io::{self, Write as _};
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use smithay::desktop::PopupManager;
use smithay::desktop::utils::{
    OutputPresentationFeedback, send_frames_surface_tree, take_presentation_feedback_surface_tree,
};
use smithay::input::keyboard::{KeyboardHandle, XkbConfig};
use smithay::input::pointer::PointerHandle;
use smithay::input::{Seat, SeatState};
use smithay::output::{Output, PhysicalProperties, Subpixel};
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{EventLoop, Interest, LoopHandle, Mode, PostAction};
use smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::WmCapabilities;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Display, DisplayHandle};
use smithay::utils::{Clock, IsAlive as _, Logical, Monotonic, Physical, Point};
use smithay::wayland::compositor::CompositorState;
use smithay::wayland::cursor_shape::CursorShapeManagerState;
use smithay::wayland::dmabuf::{DmabufFeedbackBuilder, DmabufState};
use smithay::wayland::drm_syncobj::{DrmSyncobjState, supports_syncobj_eventfd};
use smithay::wayland::fractional_scale::FractionalScaleManagerState;
use smithay::wayland::output::OutputManagerState;
use smithay::wayland::presentation::{PresentationState, Refresh};
use smithay::wayland::shell::xdg::XdgShellState;
use smithay::wayland::shell::xdg::decoration::XdgDecorationState;
use smithay::wayland::shm::ShmState;
use smithay::wayland::viewporter::ViewporterState;
use smithay::wayland::xdg_activation::XdgActivationState;
use surface::Cursor;
use tempfile::TempDir;

use crate::outside::Outside;
use crate::typist::Typist;
use crate::wire::{Order, Packet, Picture, Report};
use crate::{Program, StartError};
use area::Area;
use buffers::Buffers;
use clipboard::Clipboard;
use closing::Closing;
use drops::Drops;
use pace::{FRAME, Pace};
use program::Running;
use protocols::Connected;
use render::{Card, Graphics, Lost};
use teams::Teams;
use windows::Windows;

/// How often and how long graphics that were lost are looked for. A driver that starts again takes
/// a moment.
const REBUILD_WAIT: Duration = Duration::from_millis(500);
const REBUILDS: u32 = 10;
/// More than the two clocks ever differ by when the computer did not sleep.
const SLEPT: Duration = Duration::from_millis(500);
/// A window that has just opened says it all: no need for attention.
const JUST_OPENED: Duration = Duration::from_secs(1);
/// How long a held key waits until it repeats does not matter, because the program never repeats
/// one: Teams does.
const REPEAT_DELAY: i32 = 600;
const REPEAT_RATE: i32 = 0;
/// What may wait for a program that does not read, in bytes. The library ends the connection of one
/// that has more, and moving the mouse over a busy MailCraft for a second is more than the 4 KiB it
/// allows by itself.
const MOST_WAITING: usize = 1024 * 1024;
/// Until it is tried again to pass on the rest of that. A program that reads again may need the rest
/// before it says anything that would wake this process.
const LEFT_WAIT: Duration = Duration::from_millis(10);
/// How long Teams may take to hear the last word.
const LAST_WORD: Duration = Duration::from_secs(1);

/// The helper's whole life. `tests` also listens to [`Order::Lose`] and [`Order::Hurry`].
pub(crate) fn run(tests: bool) -> ! {
    let code = match live(tests) {
        Ok(()) => 0,
        Err(error) => {
            log::error!("the hidden desktop did not start: {error}");
            1
        }
    };
    std::process::exit(code)
}

fn live(tests: bool) -> io::Result<()> {
    log_to_stderr();
    let socket = take_socket()?;
    let told_to_end = alone::stand_alone(&socket)?;
    // Only for lists of processes.
    let _ = std::fs::write("/proc/self/comm", "teams-desktop");
    let Some((program, size)) = first_order(socket.as_fd())? else {
        return Ok(());
    };
    match Desktop::start(socket.try_clone()?, &program, Area::new(size), tests) {
        Ok((events, desktop)) => {
            closing::end_when_told(told_to_end, &events.handle())?;
            desktop.run(events);
            Ok(())
        }
        Err(error) => {
            let word = Report::Failed(error).pack()?;
            wait_for(socket.as_fd(), PollFlags::OUT, Some(LAST_WORD))?;
            word.send(socket.as_fd())
        }
    }
}

/// Teams gives its connection as standard input. It moves out of the way: the program would get it.
fn take_socket() -> io::Result<OwnedFd> {
    let socket = rustix::io::fcntl_dupfd_cloexec(io::stdin(), 3)?;
    let nothing = std::fs::File::open("/dev/null")?;
    // SAFETY: replaces standard input, which `socket` still holds.
    if unsafe { libc::dup2(std::os::fd::AsRawFd::as_raw_fd(&nothing), 0) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(socket)
}

/// Waits until this can be read or written, for this long or for ever. Says whether it can.
fn wait_for(what: BorrowedFd<'_>, how: PollFlags, longest: Option<Duration>) -> io::Result<bool> {
    let end = longest.map(|longest| Instant::now() + longest);
    loop {
        let left = end.map(|end| end.saturating_duration_since(Instant::now()));
        let left = left.and_then(|left| Timespec::try_from(left).ok());
        match poll(&mut [PollFd::new(&what, how)], left.as_ref()) {
            Ok(ready) => return Ok(ready > 0),
            Err(rustix::io::Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
}

/// What to run; `None` when Teams has gone before it said so.
fn first_order(socket: BorrowedFd<'_>) -> io::Result<Option<(Program, surface::Size)>> {
    loop {
        wait_for(socket, PollFlags::IN, None)?;
        match Packet::receive(socket) {
            Ok(Some(packet)) => {
                if let Some(Order::Start { program, size }) = Order::unpack(packet) {
                    return Ok(Some((program, size)));
                }
            }
            Ok(None) => return Ok(None),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error),
        }
    }
}

/// Warnings go to standard error, which is that of Teams. Only this crate's: the libraries below
/// log what programs send.
fn log_to_stderr() {
    struct Stderr;
    impl log::Log for Stderr {
        fn enabled(&self, about: &log::Metadata<'_>) -> bool {
            about.target().starts_with(env!("CARGO_CRATE_NAME"))
                && about.level() <= log::Level::Warn
        }

        fn log(&self, record: &log::Record<'_>) {
            if self.enabled(record.metadata()) {
                // `eprintln!` would end this process, and with it the program's desktop, when the
                // terminal of Teams has gone.
                let _ = writeln!(io::stderr(), "hidden desktop: {}", record.args());
            }
        }

        fn flush(&self) {}
    }
    if log::set_logger(&Stderr).is_ok() {
        log::set_max_level(log::LevelFilter::Warn);
    }
}

pub(super) struct Desktop {
    events: LoopHandle<'static, Desktop>,
    display: DisplayHandle,
    clock: Clock<Monotonic>,
    teams: Teams,
    /// Whether a test may break things.
    tests: bool,

    program: Running,
    outside: Outside,
    closing: Closing,

    // What programs can use. Some only have to be there.
    compositor: CompositorState,
    shm: ShmState,
    dmabufs: DmabufState,
    fences: Option<DrmSyncobjState>,
    shell: XdgShellState,
    popups: PopupManager,
    seats: SeatState<Desktop>,
    seat: Seat<Desktop>,
    keyboard: KeyboardHandle<Desktop>,
    pointer: PointerHandle<Desktop>,
    activation: XdgActivationState,
    output: Output,
    clipboard: Clipboard,
    drops: Drops,

    windows: Windows,
    /// The size the pictures have.
    area: Area,
    /// The size Teams wants. It counts once the main window has drawn it.
    wanted: Area,

    typist: Typist,
    /// Teams says that the tab has the keyboard.
    focused: bool,
    /// Where the pointer is in the picture; `None` while it is elsewhere in Teams.
    pointer_at: Option<Point<f64, Physical>>,
    /// Where the program was told it is, and over what.
    pointed: Option<Pointed>,
    /// The mouse buttons that are down.
    pressed: Vec<u32>,
    cursor: Cursor,
    /// A pointer the program draws itself. It is not shown, but wants its turns, too.
    drawn_cursor: Option<WlSurface>,

    graphics: Option<Graphics>,
    card: Card,
    rebuild: Rebuild,
    buffers: Buffers,
    /// Whether the tab is in sight.
    visible: bool,
    /// Something has changed since the last turn.
    stale: bool,
    /// Teams needs a picture even if nothing has changed.
    owed: bool,
    pace: Pace,
    turns: u64,
    /// When to try again to pass on what a program had no room for.
    left: Option<Instant>,

    /// It holds the way in for programs, and goes before Teams hears of the end.
    folder: Option<TempDir>,
}

type Pointed = (
    Point<f64, Physical>,
    Option<(WlSurface, Point<f64, Logical>)>,
);

/// Getting lost graphics back.
#[derive(Default)]
struct Rebuild {
    /// How long the computer has slept in all.
    slept: Duration,
    /// How often in a row setting them up or drawing with them has failed.
    failed: u32,
    next: Option<Instant>,
    /// It is not tried any more. Only a test says so at once.
    given_up: bool,
}

impl Desktop {
    fn start(
        socket: OwnedFd,
        program: &Program,
        area: Area,
        tests: bool,
    ) -> Result<(EventLoop<'static, Desktop>, Desktop), StartError> {
        let failed = |error: io::Error| StartError::Helper(error.kind());
        // First, because without it the program must not even start.
        let graphics = Graphics::open().ok_or(StartError::NoGraphics)?;
        program::adopt().map_err(failed)?;
        let folder = private_folder().map_err(failed)?;
        let way_in = folder.path().join("wayland");
        let outside = Outside::prepare(folder.path(), &program.env, way_in.as_os_str());
        let outside = outside.map_err(failed)?;

        let events: EventLoop<'static, Desktop> =
            EventLoop::try_new().map_err(|error| failed(error.into()))?;
        let display = Display::<Desktop>::new().map_err(|error| failed(io::Error::other(error)))?;
        let handle = display.handle();
        handle.set_default_max_buffer_size(MOST_WAITING);
        let teams = Teams::listen(socket, &events.handle()).map_err(failed)?;
        listen(display, &way_in, &outside, &events.handle()).map_err(failed)?;

        let clock = Clock::<Monotonic>::new();
        let mut dmabufs = DmabufState::new();
        if let Some((node, formats)) = graphics.node() {
            let feedback = DmabufFeedbackBuilder::new(node.dev_id(), formats);
            let feedback = feedback.build().map_err(failed)?;
            dmabufs.create_global_with_default_feedback::<Desktop>(&handle, &feedback);
        }
        let fences = graphics.fences().filter(supports_syncobj_eventfd);
        let fences = fences.map(|device| DrmSyncobjState::new::<Desktop>(&handle, device));
        let mut seats = SeatState::new();
        let mut seat = seats.new_wl_seat(&handle, "seat0");
        let keyboard = seat.add_keyboard(XkbConfig::default(), REPEAT_DELAY, REPEAT_RATE);
        let keyboard = keyboard.map_err(|_| failed(io::ErrorKind::InvalidData.into()))?;
        let pointer = seat.add_pointer();
        // Nothing has to be kept of these.
        FractionalScaleManagerState::new::<Desktop>(&handle);
        ViewporterState::new::<Desktop>(&handle);
        CursorShapeManagerState::new::<Desktop>(&handle);
        PresentationState::new::<Desktop>(&handle, clock.id() as u32);
        OutputManagerState::new_with_xdg_output::<Desktop>(&handle);
        XdgDecorationState::new::<Desktop>(&handle);
        let output = Output::new(
            "Teams".into(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "Rusty Teams".into(),
                model: "Tab".into(),
            },
        );
        output.create_global::<Desktop>(&handle);

        let running = Running::start(program, &outside);
        let running = running.map_err(|error| StartError::Program(error.kind()))?;
        let end = running.end.try_clone().map_err(failed)?;
        // `reap` looks after every round; this only wakes the loop.
        let end = Generic::new(end, Interest::READ, Mode::Level);
        let watched = events
            .handle()
            .insert_source(end, |_, _, _| Ok(PostAction::Remove));
        watched.map_err(|error| failed(error.error.into()))?;

        let mut desktop = Desktop {
            events: events.handle(),
            compositor: CompositorState::new_v6::<Desktop>(&handle),
            shm: ShmState::new::<Desktop>(&handle, []),
            dmabufs,
            fences,
            // There is nothing a window could be minimised to, and no menu for it.
            shell: XdgShellState::new_with_capabilities::<Desktop>(
                &handle,
                [WmCapabilities::Maximize, WmCapabilities::Fullscreen],
            ),
            popups: PopupManager::default(),
            seats,
            seat,
            keyboard,
            pointer,
            activation: XdgActivationState::new::<Desktop>(&handle),
            output,
            clipboard: Clipboard::new(&handle),
            drops: Drops::default(),
            display: handle,
            clock,
            teams,
            tests,
            program: running,
            outside,
            closing: Closing::default(),
            windows: Windows::default(),
            area,
            wanted: area,
            typist: Typist::new(),
            focused: false,
            pointer_at: None,
            pointed: None,
            pressed: Vec::new(),
            cursor: Cursor::Default,
            drawn_cursor: None,
            card: graphics.card().clone(),
            graphics: Some(graphics),
            rebuild: Rebuild {
                slept: slept(),
                ..Rebuild::default()
            },
            buffers: Buffers::new(),
            visible: true,
            stale: false,
            owed: false,
            pace: Pace::default(),
            turns: 0,
            left: None,
            folder: Some(folder),
        };
        desktop.describe_output();
        let (keyboard, keymap) = (desktop.keyboard.clone(), desktop.typist.keymap());
        let known = keyboard.set_keymap_from_string(&mut desktop, keymap);
        known.map_err(|_| failed(io::ErrorKind::InvalidData.into()))?;
        let pid = desktop.program.pid();
        desktop.teams.say(Report::Started(pid));
        Ok((events, desktop))
    }

    fn run(mut self, mut events: EventLoop<'static, Desktop>) {
        let ended = loop {
            self.turn();
            self.pass_on();
            if let Err(error) = events.dispatch(self.rest(), &mut self) {
                log::error!("the hidden desktop cannot go on: {error}");
                return;
            }
            let ended = self.program.reap();
            if let Some(ended) = self.is_over(ended) {
                break ended;
            }
        };
        self.leave_nothing();
        // The last word, unless Teams is stuck.
        self.teams.say(Report::Gone(ended));
        let end = Instant::now() + LAST_WORD;
        while !self.teams.has_heard() && Instant::now() < end {
            let _ = events.dispatch(Some(end - Instant::now()), &mut self);
        }
    }

    /// Puts into the sockets of the programs what fits.
    fn pass_on(&mut self) {
        let mut backend = self.display.backend_handle();
        let mut programs = Vec::new();
        backend.with_all_clients(|program| programs.push(program));
        let mut left = false;
        for program in programs {
            // Every other error is of a program that goes, which is noticed where it is read.
            let passed = backend.flush(Some(program));
            left |= passed.is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock);
        }
        self.left = left.then(|| Instant::now() + LEFT_WAIT);
    }

    /// What Teams says.
    fn obey(&mut self, order: Order) {
        match order {
            // Said before it heard the last word. Nobody sees any more what a click would do.
            _ if self.teams.is_gone() => {}
            Order::Resize(size) => self.resize(size),
            Order::Input(input) => self.input(input),
            Order::Visible(visible) => self.set_visible(visible),
            Order::Close => self.close(),
            Order::Copied(buffer) => self.buffers.copied(buffer),
            Order::Lose { for_good } if self.tests => {
                self.rebuild.given_up = for_good;
                self.graphics_lost(&Lost::Told);
            }
            Order::Hurry(waits) if self.tests => self.closing.waits = waits,
            // It runs already, and nothing breaks here.
            Order::Start { .. } | Order::Lose { .. } | Order::Hurry(_) => {}
        }
    }

    fn set_visible(&mut self, visible: bool) {
        if self.visible == visible {
            return;
        }
        if visible {
            self.visible = true;
            self.show_everything();
            // The tab may have got the keyboard a moment before it came into sight.
            self.refocus();
        } else {
            self.lose_focus();
            self.leave();
            self.visible = false;
        }
    }

    /// A page the program wants to see: with Teams, or without it as on the user's own desktop.
    fn open_page(&mut self, address: String) {
        if !self.teams.is_gone() {
            self.teams.say(Report::OpenUrl(address));
        } else if let Err(error) = self.outside.open_page(&address) {
            log::warn!("a web page was not opened: {}", error.kind());
        }
    }

    fn wants_attention(&mut self) {
        let opened = self.windows.opened;
        if opened.is_none_or(|opened| opened.elapsed() >= JUST_OPENED) {
            self.teams.say(Report::Attention);
        }
    }

    /// Lets a program in when it is ours. Everything else of the user could connect, too: the way
    /// in is only closed to other users.
    fn let_in(&mut self, stream: UnixStream) {
        let peer = rustix::net::sockopt::socket_peercred(&stream);
        let ours = peer.is_ok_and(|peer| program::is_ours(peer.pid.as_raw_nonzero().get() as u32));
        if !ours {
            log::warn!("a program that does not belong here was not let in");
            return;
        }
        let known = Arc::new(Connected::default());
        if let Err(error) = self.display.insert_client(stream, known) {
            log::warn!("a program was not let in: {}", error.kind());
        }
    }

    /// The time for events, in milliseconds.
    fn now(&self) -> u32 {
        self.clock.now().as_millis()
    }

    /// Whether pictures are drawn at all.
    fn draws(&self) -> bool {
        self.visible && self.graphics.is_some() && !self.teams.is_gone()
    }

    /// When the next turn is; `None` while nothing changes, or while Teams still reads both
    /// buffers and says when it is done.
    fn due(&self) -> Option<Instant> {
        if !self.stale || self.draws() && !self.buffers.any_free() {
            return None;
        }
        Some(self.pace.next(self.draws(), Instant::now()))
    }

    /// How long nothing has to be done unless something happens.
    fn rest(&self) -> Option<Duration> {
        let next = [self.due(), self.rebuild.next, self.closing.due(), self.left]
            .into_iter()
            .flatten()
            .min()?;
        Some(next.saturating_duration_since(Instant::now()))
    }

    /// Draws what has changed when it is time, then lets the programs draw their next pictures.
    fn turn(&mut self) {
        self.look_after_graphics();
        self.point();
        if self.due().is_none_or(|due| due > Instant::now()) {
            return;
        }
        self.pace.take(Instant::now());
        self.stale = false;
        if self.draws() {
            if let Err(error) = self.draw() {
                self.rebuild.failed += 1;
                self.graphics_lost(&error);
                return;
            }
            self.rebuild.failed = 0;
        }
        self.let_draw();
    }

    fn draw(&mut self) -> Result<(), Lost> {
        let scene = self.scene();
        let Some(graphics) = &mut self.graphics else {
            return Ok(());
        };
        // Before the first window and after the last one there is nothing to see; the tab keeps
        // what it shows.
        if scene.pieces.is_empty() {
            return Ok(());
        }
        self.buffers.resize(self.area.pixels)?;
        if let Some(part) = graphics.draw(&self.area, &scene)? {
            self.buffers.changed(part);
            self.owed = true;
        }
        if !self.owed {
            return Ok(());
        }
        let filled = self.buffers.fill(|part, put| graphics.read(part, put))?;
        if let Some((buffer, memory)) = filled {
            self.owed = false;
            self.teams.say(Report::Picture(Picture {
                buffer,
                width: self.area.pixels.w as u32,
                height: self.area.pixels.h as u32,
                scale: self.area.asked,
                memory,
            }));
        }
        Ok(())
    }

    /// Tells every window that its picture was used, so that it draws the next one now and not at
    /// some later time, and answers those that asked when it was shown.
    fn let_draw(&mut self) {
        let now = self.clock.now();
        let output = self.output.clone();
        let mut asked = OutputPresentationFeedback::new(&output);
        let mut surfaces = self.roots();
        surfaces.extend(self.drawn_cursor.clone().filter(|cursor| cursor.alive()));
        for surface in &surfaces {
            let ours = |_: &WlSurface, _: &_| Some(output.clone());
            send_frames_surface_tree(surface, &output, now, Some(Duration::ZERO), ours);
            let ours = |_: &WlSurface, _: &_| Some(output.clone());
            take_presentation_feedback_surface_tree(surface, &mut asked, ours, |_, _| {
                Kind::empty()
            });
        }
        self.turns += 1;
        if self.draws() {
            asked.presented(now, Refresh::fixed(FRAME), self.turns, Kind::empty());
        } else {
            asked.discarded();
        }
    }

    /// Teams gets a whole picture at once, also when nothing has changed.
    fn show_everything(&mut self) {
        self.buffers.everything_changed();
        self.owed = true;
        self.stale = true;
        self.pace = Pace::default();
    }

    /// A computer that slept may have lost what was in the graphics card without saying so.
    fn look_after_graphics(&mut self) {
        let slept = slept();
        if slept > self.rebuild.slept + SLEPT {
            // The driver may need a moment again. A hidden tab draws nothing that would show that
            // the last time went well.
            self.rebuild.failed = 0;
            if self.graphics.is_some() {
                self.graphics_lost(&"the computer slept");
            }
        }
        self.rebuild.slept = slept;
        if self.rebuild.next.is_some_and(|next| next <= Instant::now()) {
            self.rebuild_graphics();
        }
    }

    fn graphics_lost(&mut self, why: &dyn std::fmt::Display) {
        log::warn!("the graphics have to be set up again: {why}");
        // The old ones first, so that the new ones find room.
        self.graphics = None;
        self.rebuild_graphics();
    }

    fn rebuild_graphics(&mut self) {
        self.rebuild.next = None;
        if !self.rebuild.given_up && self.rebuild.failed <= REBUILDS {
            match Graphics::reopen(&self.card) {
                Ok(graphics) => {
                    self.graphics = Some(graphics);
                    self.show_everything();
                    // They may have lost something as well.
                    self.ask_to_draw();
                }
                Err(error) => {
                    log::warn!("that did not work: {error}");
                    self.rebuild.failed += 1;
                    self.rebuild.next = Some(Instant::now() + REBUILD_WAIT);
                }
            }
            return;
        }
        // The user cannot see the program any more. It may have something to save.
        self.rebuild.given_up = true;
        self.end();
    }
}

/// The socket for programs and the script for web pages are in here.
fn private_folder() -> io::Result<TempDir> {
    let make = |parent: PathBuf| {
        tempfile::Builder::new()
            .prefix("rusty-teams-desktop-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(parent)
    };
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(folder) => make(folder.into()).or_else(|_| make(std::env::temp_dir())),
        None => make(std::env::temp_dir()),
    }
}

/// Listens to programs: to those that come, to what they say, and to the pages they open.
fn listen(
    display: Display<Desktop>,
    way_in: &std::path::Path,
    outside: &Outside,
    events: &LoopHandle<'static, Desktop>,
) -> io::Result<()> {
    let listener = UnixListener::bind(way_in)?;
    listener.set_nonblocking(true)?;
    let listener = Generic::new(listener, Interest::READ, Mode::Level);
    let come = events.insert_source(listener, |_, listener, desktop| {
        while let Ok((stream, _)) = listener.accept() {
            desktop.let_in(stream);
        }
        Ok(PostAction::Continue)
    });
    come.map_err(|error| io::Error::from(error.error))?;
    let display = Generic::new(display, Interest::READ, Mode::Level);
    let said = events.insert_source(display, |_, display, desktop| {
        // SAFETY: the display is not taken out of its source.
        unsafe { display.get_mut() }.dispatch_clients(desktop)?;
        Ok(PostAction::Continue)
    });
    said.map_err(|error| io::Error::from(error.error))?;
    let pages = outside.wake().try_clone_to_owned()?;
    let pages = Generic::new(pages, Interest::READ, Mode::Level);
    let opened = events.insert_source(pages, |_, _, desktop| {
        for address in desktop.outside.pages() {
            desktop.open_page(address);
        }
        Ok(PostAction::Continue)
    });
    opened.map_err(|error| io::Error::from(error.error))?;
    Ok(())
}

/// How long the computer has slept since it started: one clock goes on meanwhile, the other does
/// not.
fn slept() -> Duration {
    let read = |clock| {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `time` is a place for the answer. Both clocks exist on every Linux.
        unsafe { libc::clock_gettime(clock, &mut time) };
        Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
    };
    // In this order, so that a pause between the two never looks like sleep that ended.
    let awake = read(libc::CLOCK_MONOTONIC);
    read(libc::CLOCK_BOOTTIME).saturating_sub(awake)
}
