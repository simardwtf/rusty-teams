//! The program's windows: how large they are, where, which one is in front and which one has the
//! keyboard.
//!
//! The first one is the main window and covers the desktop. The others float over it with a title
//! bar the program draws itself, centred until the user moves them.
//!
//! A window takes a new size when the program has drawn it, not when it is asked to. So a change
//! of the whole desktop, or of a window's place that belongs to a new size, waits for that picture:
//! none is ever sent that shows a window in the wrong size.

use std::time::Instant;

use smithay::desktop::utils::{bbox_from_surface_tree, with_surfaces_surface_tree};
use smithay::desktop::{
    PopupGrab, PopupKind, PopupManager, PopupPointerGrab, PopupUngrabStrategy,
    find_popup_root_surface, get_popup_toplevel_coords,
};
use smithay::input::pointer::Focus;
use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as Decoration;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::{ResizeEdge, State};
use smithay::reexports::wayland_server::DisplayHandle;
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::protocol::wl_seat::WlSeat;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Physical, Point, Rectangle, SERIAL_COUNTER, Serial, Size, Transform};
use smithay::wayland::compositor::{
    Cacheable, add_pre_commit_hook, send_surface_state, with_states,
};
use smithay::wayland::fractional_scale::with_fractional_scale;
use smithay::wayland::shell::xdg::decoration::XdgDecorationHandler;
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, SurfaceCachedState, ToplevelSurface, XdgShellHandler,
    XdgShellState, XdgToplevelSurfaceData,
};
use smithay::{
    backend::renderer::utils::with_renderer_surface_state, delegate_xdg_decoration,
    delegate_xdg_shell,
};

use super::Desktop;
use super::area::Area;
use super::scene::{Piece, Scene};

/// As much of a window stays in sight, in logical pixels, however far the user moves it.
const GRIP: f64 = 48.;

struct Window {
    surface: ToplevelSurface,
    /// The oldest one takes the place of a main window that has closed.
    born: u64,
    mapped: bool,
    /// The top left corner in pixels of the picture. A shadow around the window does not count, as
    /// for its size.
    at: Point<i32, Physical>,
    size: Size<i32, Logical>,
    /// The user has put it there.
    placed: bool,
    /// It covers the desktop for as long as the program wants, with this state.
    whole: Option<Whole>,
    asked: Option<Asked>,
}

struct Whole {
    state: State,
    /// Where it was and how large.
    before: (Point<i32, Physical>, Size<i32, Logical>),
}

/// A size a floating window was asked to take.
struct Asked {
    size: Size<i32, Logical>,
    /// The message that says so, once it is sent.
    serial: Option<Serial>,
    then: Then,
}

/// Where a window goes with its new size.
#[derive(Clone, Copy)]
enum Then {
    Moves(Point<i32, Physical>),
    /// The right or the lower edge stays where it is: the user drags the other one.
    Keeps {
        right: Option<i32>,
        bottom: Option<i32>,
    },
}

/// A window the user moves or resizes with the pointer.
struct Drag {
    window: WlSurface,
    /// Where the pointer went down.
    from: Point<f64, Physical>,
    kind: DragKind,
}

#[derive(Clone, Copy)]
enum DragKind {
    /// From this place.
    Move(Point<i32, Physical>),
    /// From this size, at these edges, and what stays where it is.
    Resize(Size<i32, Logical>, ResizeEdge, Then),
}

#[derive(Default)]
pub(super) struct Windows {
    /// From back to front. The first one is the main window.
    list: Vec<Window>,
    /// The one used last: it has the keyboard when the tab has it.
    active: Option<WlSurface>,
    /// Sizes the main window was told and has not drawn yet.
    told: Vec<(Serial, Area)>,
    drag: Option<Drag>,
    /// The menu that is open.
    menu: Option<PopupGrab<Desktop>>,
    born: u64,
    /// When one was shown for the first time last.
    pub(super) opened: Option<Instant>,
}

/// Which size a picture of a window answers. It belongs to the picture, which may wait for the
/// graphics card while the program has answered newer sizes already.
#[derive(Clone, Copy, Default)]
struct Answer(Option<Serial>);

impl Cacheable for Answer {
    fn commit(&mut self, _: &DisplayHandle) -> Answer {
        *self
    }

    fn merge_into(self, into: &mut Answer, _: &DisplayHandle) {
        *into = self;
    }
}

fn note_answer(surface: &WlSurface) {
    with_states(surface, |data| {
        let role = data.data_map.get::<XdgToplevelSurfaceData>();
        let answer = role.and_then(|role| role.lock().ok()?.configure_serial);
        data.cached_state.get::<Answer>().pending().0 = answer;
    });
}

impl Window {
    fn is(&self, surface: &WlSurface) -> bool {
        self.surface.wl_surface() == surface
    }

    /// Whether its picture answers this message or a later one.
    fn has_answered(&self, serial: Serial) -> bool {
        let answer = with_states(self.surface.wl_surface(), |data| {
            data.cached_state.get::<Answer>().current().0
        });
        answer.is_some_and(|answer| answer.is_no_older_than(&serial))
    }
}

/// The part of a surface that is the window, without the shadow around it.
fn geometry(surface: &WlSurface) -> Rectangle<i32, Logical> {
    let all = bbox_from_surface_tree(surface, (0, 0));
    let own = with_states(surface, |data| {
        data.cached_state
            .get::<SurfaceCachedState>()
            .current()
            .geometry
    });
    own.and_then(|own| own.intersection(all)).unwrap_or(all)
}

fn has_picture(surface: &WlSurface) -> bool {
    with_renderer_surface_state(surface, |state| state.buffer().is_some()).unwrap_or(false)
}

fn pixels(size: Size<i32, Logical>, scale: f64) -> Size<i32, Physical> {
    size.to_f64().to_physical(scale).to_i32_round()
}

fn centred(size: Size<i32, Physical>, desktop: Size<i32, Physical>) -> Point<i32, Physical> {
    let place = ((desktop.w - size.w) / 2, (desktop.h - size.h) / 2);
    (place.0.max(0), place.1.max(0)).into()
}

/// The nearest place where all of the window is in sight, or its title bar if it is too large.
fn inside(
    at: Point<i32, Physical>,
    size: Size<i32, Physical>,
    desktop: Size<i32, Physical>,
) -> Point<i32, Physical> {
    let x = at.x.min(desktop.w - size.w).max(0);
    let y = at.y.min(desktop.h - size.h).max(0);
    (x, y).into()
}

/// The nearest place where the user can still take the window at its title bar.
fn reachable(
    at: Point<i32, Physical>,
    size: Size<i32, Physical>,
    desktop: Size<i32, Physical>,
    grip: i32,
) -> Point<i32, Physical> {
    let x = at.x.min(desktop.w - grip).max(grip - size.w).min(desktop.w);
    let y = at.y.min(desktop.h - grip).max(0);
    (x, y).into()
}

impl Desktop {
    /// The tab has another size or scale.
    pub(super) fn resize(&mut self, size: surface::Size) {
        let area = Area::new(size);
        if area == self.wanted {
            return;
        }
        let same = area.logical() == self.wanted.logical() && area.scale() == self.wanted.scale();
        self.wanted = area;
        if let Some((_, told)) = self.windows.told.last_mut().filter(|_| same) {
            // The programs cannot tell the two apart.
            *told = area;
        }
        self.describe_output();
        for window in &self.windows.list {
            self.tell_scale(window.surface.wl_surface());
        }
        for index in 0..self.windows.list.len() {
            // The main window has to answer: the desktop changes with its next picture.
            self.tell(index, index == 0 && !same);
        }
        let main = self.windows.list.first();
        let answers = main.is_some_and(|main| main.mapped) && !self.windows.told.is_empty();
        if !answers {
            self.set_area(area);
        }
        self.stale = true;
    }

    /// The desktop has this size from now on. All windows come back into sight.
    fn set_area(&mut self, area: Area) {
        let (before, scale) = (self.area.scale(), area.scale());
        self.area = area;
        if let Some(main) = self.windows.list.first_mut() {
            main.at = Point::default();
        }
        for window in self.windows.list.iter_mut().skip(1) {
            if window.whole.is_some() {
                continue;
            }
            let size = pixels(window.size, scale);
            window.at = if window.placed {
                let moved = window.at.to_f64().upscale(scale / before).to_i32_round();
                inside(moved, size, area.pixels)
            } else {
                centred(size, area.pixels)
            };
        }
        for index in 1..self.windows.list.len() {
            self.fit(index);
        }
    }

    /// Tells the programs what kind of screen this is.
    pub(super) fn describe_output(&self) {
        let mode = smithay::output::Mode {
            size: self.wanted.pixels,
            refresh: 60_000,
        };
        let scale = smithay::output::Scale::Fractional(self.wanted.scale());
        self.output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            Some(scale),
            Some((0, 0).into()),
        );
        self.output.set_preferred(mode);
    }

    /// Tells a window and everything on it which scale to draw at.
    fn tell_scale(&self, root: &WlSurface) {
        let scale = self.wanted.scale();
        let tell = |surface: &WlSurface| {
            with_surfaces_surface_tree(surface, |surface, data| {
                send_surface_state(surface, data, scale.ceil() as i32, Transform::Normal);
                with_fractional_scale(data, |state| state.set_preferred_scale(scale));
            });
        };
        tell(root);
        for (popup, _) in PopupManager::popups_for_surface(root) {
            tell(popup.wl_surface());
        }
    }

    /// Tells a window its size and state when they have changed, or `always`. Before its first
    /// commit nothing may be said; then it is told everything anyway.
    fn tell(&mut self, index: usize, always: bool) {
        self.prepare(index);
        if self.windows.list[index].surface.is_initial_configure_sent() {
            self.send(index, always);
        }
    }

    /// Puts together what there is to tell a window.
    fn prepare(&mut self, index: usize) {
        let main = index == 0;
        let desktop = self.wanted.logical();
        let has_keyboard = self.focused && self.visible;
        let windows = &mut self.windows;
        let window = &mut windows.list[index];
        if let (Some(_), Some(asked)) = (&window.whole, &mut window.asked) {
            asked.size = desktop;
        }
        let surface = window.surface.wl_surface();
        let active = has_keyboard && windows.active.as_ref() == Some(surface);
        let resizing = windows.drag.as_ref().is_some_and(|drag| {
            drag.window == *surface && matches!(drag.kind, DragKind::Resize(..))
        });
        let whole = window.whole.as_ref().map(|whole| whole.state);
        window.surface.with_pending_state(|pending| {
            // No size: a floating window has the one it likes.
            pending.size = match &window.asked {
                _ if main || whole.is_some() => Some(desktop),
                asked => asked.as_ref().map(|asked| asked.size),
            };
            pending.bounds = Some(desktop);
            pending.decoration_mode = Some(if main {
                Decoration::ServerSide
            } else {
                Decoration::ClientSide
            });
            for (state, set) in [
                (State::Fullscreen, main || whole == Some(State::Fullscreen)),
                (State::Maximized, !main && whole == Some(State::Maximized)),
                (State::Activated, active),
                (State::Resizing, resizing),
            ] {
                if set {
                    pending.states.set(state);
                } else {
                    pending.states.unset(state);
                }
            }
        });
    }

    fn send(&mut self, index: usize, always: bool) {
        let windows = &mut self.windows;
        let window = &mut windows.list[index];
        let sent = if always {
            Some(window.surface.send_configure())
        } else {
            window.surface.send_pending_configure()
        };
        if let Some(serial) = sent {
            if let Some(asked) = &mut window.asked {
                asked.serial = Some(serial);
            }
            if index == 0 {
                windows.told.push((serial, self.wanted));
            }
        }
    }

    fn tell_all(&mut self) {
        for index in 0..self.windows.list.len() {
            self.tell(index, false);
        }
    }

    /// Asks every window to draw again.
    pub(super) fn ask_to_draw(&mut self) {
        for index in 0..self.windows.list.len() {
            self.tell(index, true);
        }
    }

    /// Asks a floating window to take a size.
    fn ask(&mut self, index: usize, size: Size<i32, Logical>, then: Then) {
        self.windows.list[index].asked = Some(Asked {
            size,
            serial: None,
            then,
        });
        self.tell(index, false);
    }

    /// A window that is larger than the desktop has to get smaller.
    fn fit(&mut self, index: usize) {
        let desktop = self.wanted.logical();
        let window = &self.windows.list[index];
        let size = window.size;
        let too_large = size.w > desktop.w || size.h > desktop.h;
        if too_large && window.whole.is_none() && window.asked.is_none() {
            let size = (size.w.min(desktop.w), size.h.min(desktop.h));
            let then = Then::Keeps {
                right: None,
                bottom: None,
            };
            self.ask(index, size.into(), then);
        }
    }

    /// A window has a new picture, its first one, or none any more.
    pub(super) fn window_has_drawn(&mut self, surface: &WlSurface) {
        let mut windows = self.windows.list.iter();
        let Some(index) = windows.position(|window| window.is(surface)) else {
            return;
        };
        if !self.windows.list[index].surface.is_initial_configure_sent() {
            self.tell_scale(surface);
            self.prepare(index);
            self.send(index, true);
        }
        let mapped = has_picture(surface);
        let before = std::mem::replace(&mut self.windows.list[index].mapped, mapped);
        if mapped {
            self.take_size(index);
        }
        match (before, mapped) {
            (false, true) => self.window_has_opened(surface),
            (true, false) => self.window_has_gone(surface, index == 0),
            _ => {}
        }
    }

    /// The window has the size its new picture has.
    fn take_size(&mut self, index: usize) {
        if index == 0 {
            let (main, told) = (&self.windows.list[0], &self.windows.told);
            if let Some(last) = told.iter().rposition(|told| main.has_answered(told.0)) {
                let area = self.windows.told.drain(..=last).next_back();
                self.set_area(area.map_or(self.area, |(_, area)| area));
            }
        }
        let (desktop, scale) = (self.area.pixels, self.area.scale());
        let dragged = self.windows.drag.as_ref().map(|drag| drag.window.clone());
        let window = &mut self.windows.list[index];
        let surface = window.surface.wl_surface().clone();
        window.size = geometry(&surface).size;
        if index == 0 {
            return;
        }
        let size = pixels(window.size, scale);
        let mut fixed = window.whole.is_some();
        if let Some(asked) = &window.asked {
            let answered = asked
                .serial
                .is_some_and(|serial| window.has_answered(serial));
            match asked.then {
                Then::Moves(at) if answered => window.at = at,
                Then::Moves(_) => fixed = true,
                Then::Keeps { right, bottom } => {
                    fixed |= right.is_some() || bottom.is_some();
                    window.at.x = right.map_or(window.at.x, |right| right - size.w);
                    window.at.y = bottom.map_or(window.at.y, |bottom| bottom - size.h);
                }
            }
            if answered && dragged.as_ref() != Some(&surface) {
                window.asked = None;
            }
        }
        if !fixed {
            let grip = (GRIP * scale) as i32;
            window.at = if window.placed {
                reachable(window.at, size, desktop, grip)
            } else {
                centred(size, desktop)
            };
        }
        self.fit(index);
    }

    fn window_has_opened(&mut self, surface: &WlSurface) {
        self.windows.opened = Some(Instant::now());
        self.output.enter(surface);
        self.activate(surface);
        self.ask_the_first_window();
    }

    /// It closed, or shows nothing any more.
    fn window_has_gone(&mut self, surface: &WlSurface, was_main: bool) {
        let windows = &mut self.windows;
        if windows
            .drag
            .as_ref()
            .is_some_and(|drag| drag.window == *surface)
        {
            windows.drag = None;
        }
        // The next one that can do its part.
        let mut others = windows.list.iter().filter(|window| window.mapped);
        if windows.active.as_ref() == Some(surface) {
            let next = others.next_back();
            windows.active = next.map(|window| window.surface.wl_surface().clone());
        }
        if was_main {
            let mapped = windows.list.iter().enumerate();
            let mapped = mapped.filter(|(_, window)| window.mapped);
            if let Some((oldest, _)) = mapped.min_by_key(|(_, window)| window.born) {
                let mut window = windows.list.remove(oldest);
                window.whole = None;
                window.asked = None;
                windows.list.insert(0, window);
                windows.told.clear();
                // It covers the desktop when it has drawn that, and floats until then.
                self.tell(0, true);
            }
        }
        self.refocus();
        self.stale = true;
    }

    /// Brings a window to the front, except the main one, and gives it the keyboard.
    pub(super) fn activate(&mut self, surface: &WlSurface) {
        let windows = &mut self.windows;
        let Some(index) = windows.list.iter().position(|window| window.is(surface)) else {
            return;
        };
        if index > 0 && index + 1 < windows.list.len() {
            let window = windows.list.remove(index);
            windows.list.push(window);
            self.stale = true;
        }
        self.windows.active = Some(surface.clone());
        self.refocus();
    }

    /// Gives the keyboard to the window used last, or to its open menu; to nobody while the tab
    /// does not have it.
    pub(super) fn refocus(&mut self) {
        let menu = self.windows.menu.as_ref();
        let menu = menu.filter(|menu| !menu.has_ended());
        let focus = match menu {
            _ if !self.focused || !self.visible => None,
            Some(menu) => menu.current_grab(),
            None => self.windows.active.clone(),
        };
        let keyboard = self.keyboard.clone();
        if keyboard.current_focus() != focus {
            self.show_clipboard_to(focus.as_ref());
            keyboard.set_focus(self, focus, SERIAL_COUNTER.next_serial());
        }
        self.tell_all();
    }

    /// Closes the open menu, as when the user goes to another program.
    pub(super) fn dismiss_menu(&mut self) {
        if let Some(mut menu) = self.windows.menu.take()
            && !menu.has_ended()
        {
            menu.ungrab(PopupUngrabStrategy::All);
        }
    }

    /// The windows and menus that show something.
    pub(super) fn scene(&self) -> Scene {
        let scale = self.area.scale();
        let mut pieces = Vec::new();
        let windows = self.windows.list.iter().rev();
        for window in windows.filter(|window| window.mapped) {
            let surface = window.surface.wl_surface();
            let corner = window.at.to_f64();
            for (popup, place) in PopupManager::popups_for_surface(surface) {
                let place = place - popup.geometry().loc;
                pieces.push(Piece {
                    surface: popup.wl_surface().clone(),
                    origin: corner + place.to_f64().to_physical(scale),
                });
            }
            let shadow = geometry(surface).loc;
            pieces.push(Piece {
                surface: surface.clone(),
                origin: corner - shadow.to_f64().to_physical(scale),
            });
        }
        Scene { scale, pieces }
    }

    /// The window a surface belongs to: one of its parts, or one of its menus.
    pub(super) fn window_of(&self, surface: &WlSurface) -> Option<WlSurface> {
        let mut root = surface.clone();
        while let Some(parent) = smithay::wayland::compositor::get_parent(&root) {
            root = parent;
        }
        match self.popups.find_popup(&root) {
            Some(popup) => find_popup_root_surface(&popup).ok(),
            None => Some(root),
        }
    }

    /// Every window and every menu, also those that show nothing yet.
    pub(super) fn roots(&self) -> Vec<WlSurface> {
        let mut roots = Vec::new();
        for window in &self.windows.list {
            let surface = window.surface.wl_surface();
            roots.push(surface.clone());
            let popups = PopupManager::popups_for_surface(surface);
            roots.extend(popups.map(|(popup, _)| popup.wl_surface().clone()));
        }
        roots
    }

    /// The main window, once it shows something.
    pub(super) fn main_window(&self) -> Option<&ToplevelSurface> {
        let main = self.windows.list.first()?;
        main.mapped.then_some(&main.surface)
    }

    pub(super) fn is_dragging(&self) -> bool {
        self.windows.drag.is_some()
    }

    /// The program lets the user move or resize a window with the button that is down.
    fn drag(&mut self, surface: &ToplevelSurface, serial: Serial, edges: Option<ResizeEdge>) {
        let root = surface.wl_surface();
        let windows = self.windows.list.iter();
        let mut floating = windows.skip(1).filter(|window| window.whole.is_none());
        let Some(window) = floating.find(|window| window.is(root)) else {
            return;
        };
        let pointer = self.pointer.clone();
        let start = pointer.grab_start_data();
        let Some(start) = start.filter(|_| pointer.has_grab(serial)) else {
            return;
        };
        let scale = self.area.scale();
        let kind = match edges {
            Some(edges) => {
                let ((left, _, top, _), size) = (sides(edges), pixels(window.size, scale));
                let then = Then::Keeps {
                    right: left.then_some(window.at.x + size.w),
                    bottom: top.then_some(window.at.y + size.h),
                };
                DragKind::Resize(window.size, edges, then)
            }
            None => DragKind::Move(window.at),
        };
        self.windows.drag = Some(Drag {
            window: root.clone(),
            from: start.location.to_physical(scale),
            kind,
        });
        // Until the button is up the pointer belongs to the desktop.
        pointer.unset_grab(self, SERIAL_COUNTER.next_serial(), self.now());
        self.point();
    }

    /// The pointer has moved to this place with a window.
    pub(super) fn drag_to(&mut self, place: Point<f64, Physical>) {
        let (desktop, scale) = (self.area.pixels, self.area.scale());
        let windows = &mut self.windows;
        let Some(drag) = &windows.drag else {
            return;
        };
        let mut list = windows.list.iter_mut();
        let Some(index) = list.position(|window| window.is(&drag.window)) else {
            return;
        };
        let window = &mut windows.list[index];
        let way = place - drag.from;
        match drag.kind {
            DragKind::Move(from) => {
                let size = pixels(window.size, scale);
                let at = from + way.to_i32_round();
                window.at = reachable(at, size, desktop, (GRIP * scale) as i32);
                window.placed = true;
                self.stale = true;
            }
            DragKind::Resize(from, edges, then) => {
                let way = way.to_logical(scale).to_i32_round::<i32>();
                let (left, right, top, bottom) = sides(edges);
                let grow = |way: i32, less: bool, more: bool| match (less, more) {
                    (true, _) => -way,
                    (_, true) => way,
                    _ => 0,
                };
                let (least, most) = limits(window.surface.wl_surface());
                let side = |size: i32, least: i32, most: i32, desktop: i32| {
                    let most = if most > 0 { most.min(desktop) } else { desktop };
                    size.min(most).max(least).max(1)
                };
                let whole = self.wanted.logical();
                let width = from.w + grow(way.x, left, right);
                let height = from.h + grow(way.y, top, bottom);
                let size = (
                    side(width, least.w, most.w, whole.w),
                    side(height, least.h, most.h, whole.h),
                );
                window.placed = true;
                self.ask(index, size.into(), then);
            }
        }
    }

    /// The button is up again.
    pub(super) fn end_drag(&mut self) {
        let Some(drag) = self.windows.drag.take() else {
            return;
        };
        let mut windows = self.windows.list.iter();
        if let Some(index) = windows.position(|window| window.is(&drag.window))
            && matches!(drag.kind, DragKind::Resize(..))
        {
            // Without the word that it is being resized, but with the size.
            let window = &mut self.windows.list[index];
            let size = window.size;
            window.asked.get_or_insert(Asked {
                size,
                serial: None,
                then: Then::Keeps {
                    right: None,
                    bottom: None,
                },
            });
            self.tell(index, false);
        }
    }

    /// The program wants a window to cover the desktop, or not any more. The main one always does.
    fn cover(&mut self, surface: &ToplevelSurface, state: State, on: bool) {
        let mut windows = self.windows.list.iter();
        let Some(index) = windows.position(|window| window.surface == *surface) else {
            return;
        };
        let window = &mut self.windows.list[index];
        if index > 0 {
            let desktop = self.wanted.logical();
            if on {
                let before = match window.whole.take() {
                    Some(whole) => whole.before,
                    None => (window.at, window.size),
                };
                window.whole = Some(Whole { state, before });
                window.asked = Some(Asked {
                    size: desktop,
                    serial: None,
                    then: Then::Moves(Point::default()),
                });
            } else if window
                .whole
                .as_ref()
                .is_some_and(|whole| whole.state == state)
                && let Some(Whole { before, .. }) = window.whole.take()
            {
                // One that began like this has no size of its own yet.
                window.asked = (!before.1.is_empty()).then_some(Asked {
                    size: before.1,
                    serial: None,
                    then: Then::Moves(before.0),
                });
            }
        }
        // It waits for an answer, whatever that is.
        self.tell(index, true);
    }

    /// Finds the place for a menu inside the desktop.
    fn place_popup(&self, popup: &PopupSurface, positioner: PositionerState) {
        let kind = PopupKind::Xdg(popup.clone());
        let window = find_popup_root_surface(&kind).ok();
        let window = window.and_then(|root| self.windows.list.iter().find(|w| w.is(&root)));
        // The desktop as the window it hangs on sees it.
        let corner = window.map_or(Point::default(), |window| {
            window
                .at
                .to_f64()
                .to_logical(self.area.scale())
                .to_i32_ceil()
        });
        let mut desktop = Rectangle::from_size(self.area.logical());
        desktop.loc -= corner + get_popup_toplevel_coords(&kind);
        popup.with_pending_state(|pending| {
            pending.geometry = positioner.get_unconstrained_geometry(desktop);
            pending.positioner = positioner;
        });
    }
}

/// Whether the left, right, upper and lower edge move.
fn sides(edges: ResizeEdge) -> (bool, bool, bool, bool) {
    use ResizeEdge::{Bottom, BottomLeft, BottomRight, Left, Right, Top, TopLeft, TopRight};
    (
        matches!(edges, Left | TopLeft | BottomLeft),
        matches!(edges, Right | TopRight | BottomRight),
        matches!(edges, Top | TopLeft | TopRight),
        matches!(edges, Bottom | BottomLeft | BottomRight),
    )
}

/// The smallest and the largest size the program wants for a window; 0 is no limit.
fn limits(surface: &WlSurface) -> (Size<i32, Logical>, Size<i32, Logical>) {
    with_states(surface, |data| {
        let mut state = data.cached_state.get::<SurfaceCachedState>();
        let state = state.current();
        (state.min_size, state.max_size)
    })
}

impl XdgShellHandler for Desktop {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.shell
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        add_pre_commit_hook::<Desktop, _>(surface.wl_surface(), |_, _, surface| {
            note_answer(surface);
        });
        self.windows.born += 1;
        self.windows.list.push(Window {
            surface,
            born: self.windows.born,
            mapped: false,
            at: Point::default(),
            size: Size::default(),
            placed: false,
            whole: None,
            asked: None,
        });
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        let windows = &mut self.windows.list;
        let Some(index) = windows.iter().position(|window| window.surface == surface) else {
            return;
        };
        windows.remove(index);
        self.window_has_gone(surface.wl_surface(), index == 0);
    }

    fn move_request(&mut self, surface: ToplevelSurface, _: WlSeat, serial: Serial) {
        self.drag(&surface, serial, None);
    }

    fn resize_request(
        &mut self,
        surface: ToplevelSurface,
        _: WlSeat,
        serial: Serial,
        edges: ResizeEdge,
    ) {
        self.drag(&surface, serial, Some(edges));
    }

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        self.cover(&surface, State::Maximized, true);
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        self.cover(&surface, State::Maximized, false);
    }

    fn fullscreen_request(&mut self, surface: ToplevelSurface, _: Option<WlOutput>) {
        self.cover(&surface, State::Fullscreen, true);
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        self.cover(&surface, State::Fullscreen, false);
    }

    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        self.place_popup(&surface, positioner);
        // It can only be dead already.
        let _ = self.popups.track_popup(PopupKind::Xdg(surface));
    }

    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        positioner: PositionerState,
        token: u32,
    ) {
        self.place_popup(&surface, positioner);
        surface.send_repositioned(token);
    }

    fn grab(&mut self, surface: PopupSurface, _: WlSeat, serial: Serial) {
        let kind = PopupKind::Xdg(surface);
        let Ok(root) = find_popup_root_surface(&kind) else {
            return;
        };
        let seat = self.seat.clone();
        let Ok(mut menu) = self.popups.grab_popup::<Desktop>(root, kind, &seat, serial) else {
            return;
        };
        let pointer = self.pointer.clone();
        let before = menu.previous_serial().unwrap_or(serial);
        let used = pointer.is_grabbed() && !pointer.has_grab(serial) && !pointer.has_grab(before);
        // Nobody would close it when the user is elsewhere.
        if used || !self.focused || !self.visible {
            menu.ungrab(PopupUngrabStrategy::All);
            return;
        }
        let grab = PopupPointerGrab::new(&menu);
        pointer.set_grab(self, grab, serial, Focus::Keep);
        self.windows.menu = Some(menu);
        self.refocus();
    }

    fn popup_destroyed(&mut self, _: PopupSurface) {
        self.popups.cleanup();
        self.refocus();
        self.stale = true;
    }
}

impl XdgDecorationHandler for Desktop {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        self.answer_decoration(&toplevel);
    }

    // The main window has no title bar and the others have one, whatever the program asks for.
    fn request_mode(&mut self, toplevel: ToplevelSurface, _: Decoration) {
        self.answer_decoration(&toplevel);
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        self.answer_decoration(&toplevel);
    }
}

impl Desktop {
    fn answer_decoration(&mut self, toplevel: &ToplevelSurface) {
        let mut windows = self.windows.list.iter();
        if let Some(index) = windows.position(|window| window.surface == *toplevel) {
            self.tell(index, true);
        }
    }
}

delegate_xdg_shell!(Desktop);
delegate_xdg_decoration!(Desktop);

#[cfg(test)]
mod tests {
    use super::*;

    const DESKTOP: (i32, i32) = (800, 600);

    #[test]
    fn a_window_stays_within_reach() {
        let at = |x, y, size: (i32, i32)| {
            let place = reachable((x, y).into(), size.into(), DESKTOP.into(), 48);
            (place.x, place.y)
        };
        assert_eq!(at(100, 100, (300, 200)), (100, 100));
        // Partly outside is fine, but the title bar stays.
        assert_eq!(at(-200, -10, (300, 200)), (-200, 0));
        assert_eq!(at(-900, 900, (300, 200)), (48 - 300, 600 - 48));
        assert_eq!(at(900, 0, (300, 200)), (800 - 48, 0));
        // Narrower than the grip.
        assert_eq!(at(900, 0, (10, 10)), (752, 0));
        assert_eq!(at(-900, 0, (10, 10)), (38, 0));
    }

    #[test]
    fn all_of_a_window_comes_back_into_sight() {
        let at = |x, y, size: (i32, i32)| {
            let place = inside((x, y).into(), size.into(), DESKTOP.into());
            (place.x, place.y)
        };
        assert_eq!(at(700, 550, (300, 200)), (500, 400));
        assert_eq!(at(-50, -50, (300, 200)), (0, 0));
        // Too large: its title bar is what counts.
        assert_eq!(at(10, 10, (900, 700)), (0, 0));
        let middle = centred((301, 700).into(), DESKTOP.into());
        assert_eq!((middle.x, middle.y), (249, 0));
    }
}
