//! The program the tests show: its windows do what a test tells them, and it says back everything
//! it hears from the desktop. Lines of text both ways, over a socket the test listens on.
//!
//! It is this very test program, started again by the hidden desktop (see `puppet` in `desktop.rs`).

use std::collections::BTreeMap;
use std::fmt::Display;
use std::fs::File;
use std::io::{ErrorKind, Read as _, Write as _};
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::fs::FileExt as _;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{MemfdFlags, memfd_create};
use wayland_client::backend::WaylandError;
use wayland_client::globals::{BindError, GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_keyboard::{KeyState, KeymapFormat};
use wayland_client::protocol::wl_pointer::{Axis, AxisSource, ButtonState};
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_subcompositor, wl_subsurface, wl_surface,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1, wp_cursor_shape_manager_v1,
};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1, wp_fractional_scale_v1,
};
use wayland_protocols::wp::presentation_time::client::{wp_presentation, wp_presentation_feedback};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols::xdg::activation::v1::client::{xdg_activation_token_v1, xdg_activation_v1};
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1,
};
use wayland_protocols::xdg::shell::client::{
    xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base,
};
use xkbcommon::xkb;

use super::clipboard::Clipboards;
use super::fences::Fences;

/// Names the socket of the test in the puppet's environment.
pub const STRINGS: &str = "HIDDEN_DESKTOP_PUPPET";
/// Set for a process the puppet started: it only tries to connect, `orphan` after its parent ended.
const CHILD: &str = "HIDDEN_DESKTOP_PUPPET_CHILD";
const PARENT: &str = "HIDDEN_DESKTOP_PUPPET_PARENT";

/// How high the title bar of a window with [`Window::bar`] is.
pub const BAR: i32 = 30;

/// What a window is painted with.
#[derive(Clone, Copy, PartialEq)]
enum Paint {
    Plain(u32),
    /// A quarter each: red, green, blue, white, as in a book.
    Corners,
    /// Every pixel says where it is, see [`pixel`].
    Map,
    /// Another colour each time it is drawn.
    Changing(u32),
}

/// The colour of a pixel of [`Paint::Map`]: which window it belongs to and where in it, in pixels
/// of the window. For sides of up to 1023 pixels.
pub fn pixel(window: u32, x: u32, y: u32) -> u32 {
    window << 20 | y << 10 | x
}

struct Window {
    number: u32,
    surface: wl_surface::WlSurface,
    xdg: xdg_surface::XdgSurface,
    toplevel: Option<xdg_toplevel::XdgToplevel>,
    popup: Option<xdg_popup::XdgPopup>,
    viewport: wp_viewport::WpViewport,
    /// A title bar above the window, as a surface of its own.
    bar: Option<Bar>,
    /// The size it likes when the desktop leaves it the choice.
    own: (i32, i32),
    /// The size the desktop said last; 0 leaves the choice.
    told: (i32, i32),
    /// In 120ths.
    scale: u32,
    paint: Paint,
    busy: bool,
    configured: bool,
    /// It has to be drawn, or only committed.
    stale: bool,
    owed: bool,
    feedback: bool,
}

struct Bar {
    surface: wl_surface::WlSurface,
    _role: wl_subsurface::WlSubsurface,
    viewport: wp_viewport::WpViewport,
}

struct Globals {
    compositor: wl_compositor::WlCompositor,
    subcompositor: wl_subcompositor::WlSubcompositor,
    shm: wl_shm::WlShm,
    shell: xdg_wm_base::XdgWmBase,
    seat: wl_seat::WlSeat,
    decorations: zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
    scales: wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    viewporter: wp_viewporter::WpViewporter,
    shapes: wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
    presentation: wp_presentation::WpPresentation,
    activation: xdg_activation_v1::XdgActivationV1,
}

pub struct Puppet {
    pub(super) test: UnixStream,
    started: Instant,
    globals: Globals,
    list: GlobalList,
    windows: BTreeMap<String, Window>,
    pointer: wl_pointer::WlPointer,
    /// The window under the pointer, where in it, and what the wheel did since the last frame.
    under: String,
    at: (f64, f64),
    scroll: Option<Scroll>,
    entered: u32,
    pressed: u32,
    typing_in: String,
    keys: Option<xkb::State>,
    fences: Option<Fences>,
    /// How long it takes to leave when it is asked to close; `None` stays. And when that is over.
    leaving: Option<Duration>,
    leaves: Option<Instant>,
    pub(super) clipboards: Clipboards,
}

#[derive(Default)]
struct Scroll {
    value: (f64, f64),
    steps: (i32, i32),
    source: Option<AxisSource>,
}

/// Runs until the test ends it. `strings` is the socket of the test.
pub fn run(strings: &Path) -> ! {
    let test = UnixStream::connect(strings).expect("the test listens");
    let told_of = test.try_clone().expect("the socket");
    std::panic::set_hook(Box::new(move |panic| {
        let _ = writeln!(&told_of, "panic {}", panic.to_string().replace('\n', " | "));
        std::process::exit(101);
    }));
    if let Some(kind) = std::env::var_os(CHILD) {
        child(test, kind == "orphan");
    }
    let connection = Connection::connect_to_env().expect("the hidden desktop");
    let (list, mut queue) = registry_queue_init::<Puppet>(&connection).expect("its globals");
    let handle = queue.handle();
    let globals = Globals {
        compositor: bind(&list, &handle, 6),
        subcompositor: bind(&list, &handle, 1),
        shm: bind(&list, &handle, 1),
        shell: bind(&list, &handle, 6),
        // As winit does.
        seat: bind(&list, &handle, 7),
        decorations: bind(&list, &handle, 1),
        scales: bind(&list, &handle, 1),
        viewporter: bind(&list, &handle, 1),
        shapes: bind(&list, &handle, 1),
        presentation: bind(&list, &handle, 1),
        activation: bind(&list, &handle, 1),
    };
    let pointer = globals.seat.get_pointer(&handle, ());
    globals.seat.get_keyboard(&handle, ());
    let clipboards = Clipboards::new(
        bind(&list, &handle, 3),
        bind(&list, &handle, 1),
        &globals.seat,
        &handle,
    );
    let mut puppet = Puppet {
        test,
        started: Instant::now(),
        globals,
        list,
        windows: BTreeMap::new(),
        pointer,
        under: String::new(),
        at: (0., 0.),
        scroll: None,
        entered: 0,
        pressed: 0,
        typing_in: String::new(),
        keys: None,
        fences: None,
        leaving: None,
        leaves: None,
        clipboards,
    };
    let display = std::env::var("WAYLAND_DISPLAY").unwrap_or_default();
    puppet.say(format_args!("display {display}"));
    let offered = puppet.list.contents().with_list(|list| {
        let names: Vec<_> = list.iter().map(|global| global.interface.clone()).collect();
        names.join(" ")
    });
    puppet.say(format_args!("offered {offered}"));

    let mut told = Vec::new();
    loop {
        queue.dispatch_pending(&mut puppet).expect("the desktop");
        puppet.draw_what_is_stale(&handle);
        if connection.flush().is_err() {
            puppet.is_left_alone();
        }
        // Something may have come in between.
        let Some(reading) = connection.prepare_read() else {
            continue;
        };
        let desktop = reading.connection_fd();
        let mut ready = [
            PollFd::new(&desktop, PollFlags::IN),
            PollFd::new(&puppet.test, PollFlags::IN),
        ];
        let left = puppet
            .leaves
            .map(|end| end.saturating_duration_since(Instant::now()));
        if left == Some(Duration::ZERO) {
            puppet.say("left");
            std::process::exit(0);
        }
        let left = left.and_then(|left| Timespec::try_from(left).ok());
        poll(&mut ready, left.as_ref()).expect("poll");
        let [from_desktop, from_test] = ready.map(|fd| !fd.revents().is_empty());
        if from_desktop {
            match reading.read() {
                Ok(_) => {}
                // Not a whole message yet.
                Err(WaylandError::Io(error)) if error.kind() == ErrorKind::WouldBlock => {}
                Err(_) => puppet.is_left_alone(),
            }
        } else {
            drop(reading);
        }
        if from_test {
            let mut chunk = [0; 4096];
            let read = puppet.test.read(&mut chunk).unwrap_or(0);
            if read == 0 {
                // The test is over, one way or the other.
                std::process::exit(0);
            }
            told.extend_from_slice(&chunk[..read]);
            while let Some(end) = told.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = told.drain(..=end).collect();
                let line = String::from_utf8(line).expect("text");
                if line.trim() == "sync" {
                    queue.roundtrip(&mut puppet).expect("the desktop");
                    puppet.draw_what_is_stale(&handle);
                    // Whatever was drawn has reached the desktop now.
                    queue.roundtrip(&mut puppet).expect("the desktop");
                    puppet.say("synced");
                } else {
                    puppet.obey(line.trim(), &handle);
                }
            }
        }
    }
}

fn bind<I>(list: &GlobalList, handle: &QueueHandle<Puppet>, version: u32) -> I
where
    I: Proxy + 'static,
    Puppet: Dispatch<I, ()>,
{
    match list.bind(handle, 1..=version, ()) {
        Ok(global) => global,
        Err(BindError::NotPresent) => panic!("no {}", I::interface().name),
        Err(error) => panic!("{}: {error}", I::interface().name),
    }
}

/// Another process that belongs to the program.
fn child(mut test: UnixStream, orphan: bool) -> ! {
    let left_behind_by = std::env::var(PARENT).ok().and_then(|pid| pid.parse().ok());
    while orphan && left_behind_by == Some(std::os::unix::process::parent_id()) {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let let_in = Connection::connect_to_env()
        .ok()
        .is_some_and(|connection| registry_queue_init::<Puppet>(&connection).is_ok());
    let kind = if orphan { "orphan" } else { "child" };
    let _ = writeln!(test, "{kind} {}", if let_in { "let in" } else { "refused" });
    std::process::exit(0);
}

impl Puppet {
    pub(super) fn say(&mut self, line: impl Display) {
        say_to(&self.test, line);
    }

    /// Not a failure: some tests wait for it.
    fn is_left_alone(&mut self) -> ! {
        self.say("the desktop has gone");
        std::process::exit(1);
    }

    fn obey(&mut self, line: &str, handle: &QueueHandle<Puppet>) {
        let words: Vec<&str> = line.split_whitespace().collect();
        let number = |index: usize| -> i32 { words[index].parse().expect(line) };
        let name = words.get(1).copied().unwrap_or_default();
        match words[0] {
            // open NAME WIDTH HEIGHT PAINT [bar]
            "open" => {
                let own = (number(2), number(3));
                self.open(
                    name,
                    own,
                    paint(words[4]),
                    words.get(5) == Some(&"bar"),
                    handle,
                );
            }
            // popup NAME PARENT X Y WIDTH HEIGHT PAINT
            "popup" => self.popup(
                name,
                words[2],
                [number(3), number(4), number(5), number(6)],
                paint(words[7]),
                handle,
            ),
            "paint" => {
                let window = self.windows.get_mut(name).expect(line);
                window.paint = paint(words[2]);
                window.stale = true;
            }
            "busy" => {
                let window = self.windows.get_mut(name).expect(line);
                window.busy = words[2] == "on";
                window.stale = true;
            }
            "feedback" => {
                let window = self.windows.get_mut(name).expect(line);
                window.feedback = true;
                window.stale = true;
            }
            "size" => {
                let window = self.windows.get_mut(name).expect(line);
                window.own = (number(2), number(3));
                window.told = (0, 0);
                window.stale = true;
            }
            "destroy" => {
                let window = self.windows.remove(name).expect(line);
                close(window);
            }
            "maximize" => self.toplevel(name).set_maximized(),
            "unmaximize" => self.toplevel(name).unset_maximized(),
            "minimize" => self.toplevel(name).set_minimized(),
            "move" => {
                let (seat, pressed) = (self.globals.seat.clone(), self.pressed);
                self.toplevel(name)._move(&seat, pressed);
            }
            "resize" => {
                let edge = match words[2] {
                    "left" => xdg_toplevel::ResizeEdge::Left,
                    "bottom_right" => xdg_toplevel::ResizeEdge::BottomRight,
                    other => panic!("no edge {other}"),
                };
                let (seat, pressed) = (self.globals.seat.clone(), self.pressed);
                self.toplevel(name).resize(&seat, pressed, edge);
            }
            "cursor" => self.cursor(name, handle),
            "attention" => {
                let surface = self.windows[name].surface.clone();
                let token = self
                    .globals
                    .activation
                    .get_activation_token(handle, surface.clone());
                token.set_surface(&surface);
                token.commit();
            }
            // Draws with a buffer of the graphics card whose fence comes only with `signal`.
            "fence" => {
                let window = &self.windows[name];
                let fences = self
                    .fences
                    .get_or_insert_with(|| Fences::new(&self.list, handle));
                let said = fences.draw(&window.surface, &window.viewport, window.told, handle);
                self.say(format_args!("{name} fence {said}"));
            }
            "signal" => self.fences.as_ref().expect("a fence").signal(),
            "child" | "orphan" => self.start_child(words[0]),
            "browse" => {
                let browser = std::env::var_os("BROWSER").expect("BROWSER");
                let ended = Command::new(browser).arg(name).status().expect("it starts");
                self.say(format_args!("browsed {}", ended.success()));
            }
            "variable" => {
                let value = std::env::var(name).unwrap_or_default();
                self.say(format_args!("{name} is {value:?}"));
            }
            "pid" => self.say(format_args!("pid {}", std::process::id())),
            // write MEGABYTES FILE
            "write" => {
                let much = vec![7; 1_000_000 * number(1) as usize];
                std::fs::write(words[2], much).expect(line);
            }
            // leave MILLISECONDS, once it is asked to close
            "leave" => self.leaving = Some(Duration::from_millis(number(1) as u64)),
            // Nothing of the desktop is read meanwhile.
            "sleep" => std::thread::sleep(Duration::from_millis(number(1) as u64)),
            "exit" => std::process::exit(name.parse().expect(line)),
            "die" => {
                // SAFETY: ends this process, nothing else.
                unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
            }
            _ if self.obey_clipboard(&words, handle) => {}
            other => panic!("the puppet does not know {other}"),
        }
    }

    fn start_child(&mut self, kind: &str) {
        let itself = std::env::current_exe().expect("this program");
        let strings = std::env::var_os(STRINGS).expect("the socket");
        let mut command = if kind == "orphan" {
            // The shell ends at once and leaves its child behind.
            let mut shell = Command::new("/bin/sh");
            let leave = format!("{PARENT}=$$ \"$0\" \"$@\" &");
            shell.arg("-c").arg(leave).arg(itself);
            shell
        } else {
            Command::new(itself)
        };
        command
            .args(["puppet", "--exact", "--nocapture"])
            .env(STRINGS, strings)
            .env(CHILD, kind);
        command.status().expect("it starts");
    }

    fn toplevel(&self, name: &str) -> &xdg_toplevel::XdgToplevel {
        let window = self.windows.get(name).expect("a window of this name");
        window.toplevel.as_ref().expect("not a popup")
    }

    fn surface(
        &self,
        name: &str,
        handle: &QueueHandle<Puppet>,
    ) -> (
        wl_surface::WlSurface,
        xdg_surface::XdgSurface,
        wp_viewport::WpViewport,
    ) {
        let globals = &self.globals;
        let surface = globals.compositor.create_surface(handle, name.to_owned());
        let xdg = globals
            .shell
            .get_xdg_surface(&surface, handle, name.to_owned());
        globals
            .scales
            .get_fractional_scale(&surface, handle, name.to_owned());
        let viewport = globals.viewporter.get_viewport(&surface, handle, ());
        (surface, xdg, viewport)
    }

    fn open(
        &mut self,
        name: &str,
        own: (i32, i32),
        paint: Paint,
        bar: bool,
        handle: &QueueHandle<Puppet>,
    ) {
        let (surface, xdg, viewport) = self.surface(name, handle);
        let toplevel = xdg.get_toplevel(handle, name.to_owned());
        toplevel.set_title("a title nobody may log".into());
        self.globals
            .decorations
            .get_toplevel_decoration(&toplevel, handle, name.to_owned())
            // What it asks for does not count.
            .set_mode(zxdg_toplevel_decoration_v1::Mode::ServerSide);
        let bar = bar.then(|| {
            let globals = &self.globals;
            // Its pointer events count for a window of its own.
            let own = globals
                .compositor
                .create_surface(handle, format!("{name}-bar"));
            let role = globals
                .subcompositor
                .get_subsurface(&own, &surface, handle, ());
            role.set_position(0, -BAR);
            Bar {
                viewport: globals.viewporter.get_viewport(&own, handle, ()),
                surface: own,
                _role: role,
            }
        });
        surface.commit();
        self.add(name, surface, xdg, viewport, own, paint);
        let window = self.windows.get_mut(name).expect("just added");
        window.toplevel = Some(toplevel);
        window.bar = bar;
    }

    fn popup(
        &mut self,
        name: &str,
        parent: &str,
        [x, y, width, height]: [i32; 4],
        paint: Paint,
        handle: &QueueHandle<Puppet>,
    ) {
        use xdg_positioner::{Anchor, ConstraintAdjustment, Gravity};
        let (surface, xdg, viewport) = self.surface(name, handle);
        let place = self.globals.shell.create_positioner(handle, ());
        place.set_size(width, height);
        place.set_anchor_rect(x, y, 1, 1);
        place.set_anchor(Anchor::TopLeft);
        place.set_gravity(Gravity::BottomRight);
        place
            .set_constraint_adjustment(ConstraintAdjustment::SlideX | ConstraintAdjustment::SlideY);
        let popup = xdg.get_popup(
            Some(&self.windows[parent].xdg),
            &place,
            handle,
            name.to_owned(),
        );
        popup.grab(&self.globals.seat, self.pressed);
        surface.commit();
        self.add(name, surface, xdg, viewport, (width, height), paint);
        self.windows.get_mut(name).expect("just added").popup = Some(popup);
    }

    fn add(
        &mut self,
        name: &str,
        surface: wl_surface::WlSurface,
        xdg: xdg_surface::XdgSurface,
        viewport: wp_viewport::WpViewport,
        own: (i32, i32),
        paint: Paint,
    ) {
        let taken: Vec<u32> = self.windows.values().map(|window| window.number).collect();
        let number = (1..).find(|number| !taken.contains(number)).expect("one");
        self.windows.insert(
            name.to_owned(),
            Window {
                number,
                surface,
                xdg,
                toplevel: None,
                popup: None,
                viewport,
                bar: None,
                own,
                told: (0, 0),
                scale: 120,
                paint,
                busy: false,
                configured: false,
                stale: false,
                owed: false,
                feedback: false,
            },
        );
    }

    fn cursor(&mut self, shape: &str, handle: &QueueHandle<Puppet>) {
        use wp_cursor_shape_device_v1::Shape;
        let shape = match shape {
            "none" => {
                self.pointer.set_cursor(self.entered, None, 0, 0);
                return;
            }
            "drawn" => {
                let surface = self
                    .globals
                    .compositor
                    .create_surface(handle, "cursor".to_owned());
                self.pointer.set_cursor(self.entered, Some(&surface), 0, 0);
                return;
            }
            "text" => Shape::Text,
            "pointer" => Shape::Pointer,
            "ew-resize" => Shape::EwResize,
            other => panic!("no shape {other}"),
        };
        let device = self.globals.shapes.get_pointer(&self.pointer, handle, ());
        device.set_shape(self.entered, shape);
        device.destroy();
    }

    fn draw_what_is_stale(&mut self, handle: &QueueHandle<Puppet>) {
        let shm = &self.globals.shm;
        for (name, window) in &mut self.windows {
            if !window.configured {
                continue;
            }
            if std::mem::take(&mut window.stale) {
                window.owed = false;
                if window.busy {
                    window.surface.frame(handle, name.clone());
                }
                if std::mem::take(&mut window.feedback) {
                    self.globals
                        .presentation
                        .feedback(&window.surface, handle, name.clone());
                }
                window.draw(shm, handle);
            } else if std::mem::take(&mut window.owed) {
                window.surface.commit();
            }
        }
    }

    fn now(&self) -> u128 {
        self.started.elapsed().as_millis()
    }

    /// Whose surface this is.
    pub(super) fn name(surface: &wl_surface::WlSurface) -> String {
        surface.data::<String>().cloned().unwrap_or_default()
    }
}

/// A line in one piece: several threads may say something.
pub(super) fn say_to(mut test: &UnixStream, line: impl Display) {
    // A test that is over does not listen any more.
    let _ = test.write_all(format!("{line}\n").as_bytes());
}

fn close(window: Window) {
    if let Some(toplevel) = window.toplevel {
        toplevel.destroy();
    }
    if let Some(popup) = window.popup {
        popup.destroy();
    }
    window.xdg.destroy();
    window.surface.destroy();
}

fn paint(word: &str) -> Paint {
    match word {
        "corners" => Paint::Corners,
        "map" => Paint::Map,
        "changing" => Paint::Changing(0),
        colour => Paint::Plain(u32::from_str_radix(colour, 16).expect("a colour")),
    }
}

impl Window {
    fn draw(&mut self, shm: &wl_shm::WlShm, handle: &QueueHandle<Puppet>) {
        let pick = |told: i32, own: i32| if told > 0 { told } else { own };
        let bar = if self.bar.is_some() { BAR } else { 0 };
        // What the desktop says is the size with the title bar.
        let (width, height) = (
            pick(self.told.0, self.own.0),
            pick(self.told.1 - bar, self.own.1),
        );
        if let Paint::Changing(count) = &mut self.paint {
            *count += 1;
        }
        // Surfaces of a window are shown together, so the bar goes first.
        if let Some(bar) = &self.bar {
            self.xdg.set_window_geometry(0, -BAR, width, height + BAR);
            let number = self.number + 8;
            fill(
                &bar.surface,
                &bar.viewport,
                (width, BAR),
                self.scale,
                shm,
                handle,
                |x, y, _, _| pixel(number, x, y),
            );
        }
        let (number, paint) = (self.number, self.paint);
        fill(
            &self.surface,
            &self.viewport,
            (width, height),
            self.scale,
            shm,
            handle,
            |x, y, width, height| match paint {
                Paint::Plain(colour) => colour,
                Paint::Corners => match (x < width / 2, y < height / 2) {
                    (true, true) => 0xff0000,
                    (false, true) => 0x00ff00,
                    (true, false) => 0x0000ff,
                    (false, false) => 0xffffff,
                },
                Paint::Map => pixel(number, x, y),
                Paint::Changing(count) => count * 0x010203,
            },
        );
    }
}

/// Gives a surface a new picture and commits it: `size` in logical pixels, drawn at `scale`.
fn fill(
    surface: &wl_surface::WlSurface,
    viewport: &wp_viewport::WpViewport,
    size: (i32, i32),
    scale: u32,
    shm: &wl_shm::WlShm,
    handle: &QueueHandle<Puppet>,
    colour: impl Fn(u32, u32, u32, u32) -> u32,
) {
    // Rounded as the protocol says: halves away from zero.
    let side = |logical: i32| ((logical as u32 * scale) as f64 / 120.).round() as u32;
    let (width, height) = (side(size.0), side(size.1));
    let mut bytes = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            bytes.extend_from_slice(&colour(x, y, width, height).to_le_bytes());
        }
    }
    let file = File::from(memfd_create("puppet", MemfdFlags::CLOEXEC).expect("memory"));
    file.write_all_at(&bytes, 0).expect("memory");
    let pool = shm.create_pool(file.as_fd(), bytes.len() as i32, handle, ());
    let (width, height) = (width as i32, height as i32);
    let buffer = pool.create_buffer(
        0,
        width,
        height,
        width * 4,
        // The byte that is not used must not matter: it is 0 here.
        wl_shm::Format::Xrgb8888,
        handle,
        (),
    );
    pool.destroy();
    surface.attach(Some(&buffer), 0, 0);
    surface.damage_buffer(0, 0, width, height);
    viewport.set_destination(size.0, size.1);
    surface.commit();
}

/// Listens to an object whose events a test asks about. `$data` is what it was made with.
macro_rules! listen {
    ($interface:ty, $data:ty, |$puppet:ident, $object:pat_param, $event:pat_param, $with:pat_param, $handle:pat_param| $body:block) => {
        impl Dispatch<$interface, $data> for Puppet {
            fn event(
                $puppet: &mut Self,
                $object: &$interface,
                $event: <$interface as Proxy>::Event,
                $with: &$data,
                _: &Connection,
                $handle: &QueueHandle<Self>,
            ) $body
        }
    };
}

listen!(
    xdg_wm_base::XdgWmBase,
    (),
    |_puppet, shell, event, (), _| {
        if let xdg_wm_base::Event::Ping { serial } = event {
            shell.pong(serial);
        }
    }
);

listen!(
    xdg_surface::XdgSurface,
    String,
    |puppet, xdg, event, name, _| {
        let xdg_surface::Event::Configure { serial } = event else {
            return;
        };
        xdg.ack_configure(serial);
        if let Some(window) = puppet.windows.get_mut(name) {
            window.stale |= !window.configured;
            window.configured = true;
            // An answer without a new picture still has to be committed.
            window.owed = true;
        }
    }
);

listen!(
    xdg_toplevel::XdgToplevel,
    String,
    |puppet, _, event, name, _| {
        match event {
            xdg_toplevel::Event::Configure {
                width,
                height,
                states,
            } => {
                let mut names: Vec<_> = states
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .filter_map(|state| {
                        xdg_toplevel::State::try_from(u32::from_ne_bytes(*state)).ok()
                    })
                    .map(|state| format!(" {state:?}").to_lowercase())
                    .collect();
                names.sort();
                puppet.say(format_args!(
                    "{name} configured {width} {height}{}",
                    names.concat()
                ));
                if let Some(window) = puppet.windows.get_mut(name) {
                    window.stale |= window.told != (width, height);
                    window.told = (width, height);
                }
            }
            xdg_toplevel::Event::ConfigureBounds { width, height } => {
                puppet.say(format_args!("{name} bounds {width} {height}"));
            }
            xdg_toplevel::Event::WmCapabilities { capabilities } => {
                let mut names: Vec<_> = capabilities
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .filter_map(|able| {
                        xdg_toplevel::WmCapabilities::try_from(u32::from_ne_bytes(*able)).ok()
                    })
                    .map(|able| format!(" {able:?}").to_lowercase())
                    .collect();
                names.sort();
                puppet.say(format_args!("{name} able{}", names.concat()));
            }
            xdg_toplevel::Event::Close => {
                puppet.say(format_args!("{name} asked to close"));
                puppet.leaves = puppet.leaving.map(|time| Instant::now() + time);
            }
            _ => {}
        }
    }
);

listen!(xdg_popup::XdgPopup, String, |puppet, _, event, name, _| {
    match event {
        xdg_popup::Event::Configure {
            x,
            y,
            width,
            height,
        } => {
            puppet.say(format_args!("{name} placed {x} {y} {width} {height}"));
            if let Some(window) = puppet.windows.get_mut(name) {
                window.told = (width, height);
                window.stale = true;
            }
        }
        xdg_popup::Event::PopupDone => {
            puppet.say(format_args!("{name} dismissed"));
            if let Some(window) = puppet.windows.remove(name) {
                close(window);
            }
        }
        _ => {}
    }
});

listen!(
    zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1,
    String,
    |puppet, _, event, name, _| {
        if let zxdg_toplevel_decoration_v1::Event::Configure {
            mode: WEnum::Value(mode),
        } = event
        {
            puppet.say(format_args!("{name} decorated {mode:?}"));
        }
    }
);

listen!(
    wp_fractional_scale_v1::WpFractionalScaleV1,
    String,
    |puppet, _, event, name, _| {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            puppet.say(format_args!("{name} scale {scale}"));
            if let Some(window) = puppet.windows.get_mut(name) {
                window.stale |= window.scale != scale;
                window.scale = scale;
            }
        }
    }
);

listen!(
    wl_callback::WlCallback,
    String,
    |puppet, _, event, name, _| {
        if let wl_callback::Event::Done { .. } = event {
            puppet.say(format_args!("{name} turn {}", puppet.now()));
            if let Some(window) = puppet.windows.get_mut(name)
                && window.busy
            {
                window.stale = true;
            }
        }
    }
);

listen!(
    wp_presentation_feedback::WpPresentationFeedback,
    String,
    |puppet, _, event, name, _| {
        match event {
            wp_presentation_feedback::Event::Presented { .. } => {
                puppet.say(format_args!("{name} answered presented"));
            }
            wp_presentation_feedback::Event::Discarded => {
                puppet.say(format_args!("{name} answered discarded"));
            }
            _ => {}
        }
    }
);

listen!(
    xdg_activation_token_v1::XdgActivationTokenV1,
    wl_surface::WlSurface,
    |puppet, _, event, surface, _| {
        if let xdg_activation_token_v1::Event::Done { token } = event {
            puppet.globals.activation.activate(token, surface);
            puppet.say("asked for attention");
        }
    }
);

listen!(wl_buffer::WlBuffer, (), |_puppet, buffer, event, (), _| {
    if let wl_buffer::Event::Release = event {
        buffer.destroy();
    }
});

listen!(wl_pointer::WlPointer, (), |puppet, _, event, (), _| {
    match event {
        wl_pointer::Event::Enter {
            serial,
            surface,
            surface_x,
            surface_y,
        } => {
            puppet.entered = serial;
            puppet.under = Puppet::name(&surface);
            puppet.at = (surface_x, surface_y);
            let name = puppet.under.clone();
            puppet.say(format_args!("{name} entered {surface_x} {surface_y}"));
        }
        wl_pointer::Event::Leave { surface, .. } => {
            puppet.say(format_args!("{} left", Puppet::name(&surface)));
        }
        wl_pointer::Event::Motion {
            surface_x,
            surface_y,
            ..
        } => {
            puppet.at = (surface_x, surface_y);
            let name = puppet.under.clone();
            puppet.say(format_args!("{name} moved {surface_x} {surface_y}"));
        }
        wl_pointer::Event::Button {
            serial,
            button,
            state: WEnum::Value(state),
            ..
        } => {
            let down = state == ButtonState::Pressed;
            if down {
                puppet.pressed = serial;
            }
            let (name, (x, y)) = (puppet.under.clone(), puppet.at);
            let how = if down { "down" } else { "up" };
            puppet.say(format_args!("{name} button {button:#x} {how} {x} {y}"));
        }
        wl_pointer::Event::Axis {
            axis: WEnum::Value(axis),
            value,
            ..
        } => {
            let scroll = puppet.scroll.get_or_insert_default();
            match axis {
                Axis::HorizontalScroll => scroll.value.0 += value,
                _ => scroll.value.1 += value,
            }
        }
        wl_pointer::Event::AxisDiscrete {
            axis: WEnum::Value(axis),
            discrete,
        } => {
            let scroll = puppet.scroll.get_or_insert_default();
            match axis {
                Axis::HorizontalScroll => scroll.steps.0 += discrete,
                _ => scroll.steps.1 += discrete,
            }
        }
        wl_pointer::Event::AxisSource {
            axis_source: WEnum::Value(source),
        } => puppet.scroll.get_or_insert_default().source = Some(source),
        wl_pointer::Event::Frame => {
            if let Some(scroll) = puppet.scroll.take() {
                let name = puppet.under.clone();
                puppet.say(format_args!(
                    "{name} scrolled {} {} steps {} {} {:?}",
                    scroll.value.0, scroll.value.1, scroll.steps.0, scroll.steps.1, scroll.source
                ));
            }
        }
        _ => {}
    }
});

listen!(wl_keyboard::WlKeyboard, (), |puppet, _, event, (), _| {
    match event {
        wl_keyboard::Event::Keymap {
            format: WEnum::Value(KeymapFormat::XkbV1),
            fd,
            size,
        } => puppet.keys = Some(xkb::State::new(&keymap(fd, size))),
        wl_keyboard::Event::RepeatInfo { rate, .. } => {
            puppet.say(format_args!("repeats {rate}"));
        }
        wl_keyboard::Event::Enter { surface, keys, .. } => {
            puppet.typing_in = Puppet::name(&surface);
            let name = puppet.typing_in.clone();
            puppet.say(format_args!("{name} has the keyboard {}", keys.len() / 4));
        }
        wl_keyboard::Event::Leave { surface, .. } => {
            puppet.say(format_args!("{} lost the keyboard", Puppet::name(&surface)));
        }
        wl_keyboard::Event::Key {
            key,
            state: WEnum::Value(state),
            ..
        } => {
            let down = state == KeyState::Pressed;
            let keys = puppet.keys.as_ref().expect("a keymap before the first key");
            let text = keys.key_get_utf8((key + 8).into());
            let name = puppet.typing_in.clone();
            let how = if down { "down" } else { "up" };
            puppet.say(format_args!("{name} key {key} {how} {text:?}"));
        }
        wl_keyboard::Event::Modifiers {
            mods_depressed,
            mods_latched,
            mods_locked,
            group,
            ..
        } => {
            if let Some(keys) = &mut puppet.keys {
                keys.update_mask(mods_depressed, mods_latched, mods_locked, 0, 0, group);
            }
        }
        _ => {}
    }
});

fn keymap(fd: OwnedFd, size: u32) -> xkb::Keymap {
    let mut text = vec![0; size as usize];
    File::from(fd)
        .read_exact_at(&mut text, 0)
        .expect("a keymap");
    // It ends with a zero.
    text.retain(|byte| *byte != 0);
    xkb::Keymap::new_from_string(
        &xkb::Context::new(xkb::CONTEXT_NO_DEFAULT_INCLUDES),
        String::from_utf8(text).expect("text"),
        xkb::KEYMAP_FORMAT_TEXT_V1,
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )
    .expect("a keymap xkb understands")
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Puppet {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(Puppet: wl_compositor::WlCompositor);
delegate_noop!(Puppet: wl_subcompositor::WlSubcompositor);
delegate_noop!(Puppet: wl_subsurface::WlSubsurface);
delegate_noop!(Puppet: ignore wl_shm::WlShm);
delegate_noop!(Puppet: wl_shm_pool::WlShmPool);
delegate_noop!(Puppet: ignore wl_seat::WlSeat);
delegate_noop!(Puppet: xdg_positioner::XdgPositioner);
delegate_noop!(Puppet: zxdg_decoration_manager_v1::ZxdgDecorationManagerV1);
delegate_noop!(Puppet: wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1);
delegate_noop!(Puppet: wp_viewporter::WpViewporter);
delegate_noop!(Puppet: wp_viewport::WpViewport);
delegate_noop!(Puppet: wp_cursor_shape_manager_v1::WpCursorShapeManagerV1);
delegate_noop!(Puppet: wp_cursor_shape_device_v1::WpCursorShapeDeviceV1);
delegate_noop!(Puppet: ignore wp_presentation::WpPresentation);
delegate_noop!(Puppet: xdg_activation_v1::XdgActivationV1);

impl Dispatch<wl_surface::WlSurface, String> for Puppet {
    fn event(
        _: &mut Self,
        _: &wl_surface::WlSurface,
        _: wl_surface::Event,
        _: &String,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
