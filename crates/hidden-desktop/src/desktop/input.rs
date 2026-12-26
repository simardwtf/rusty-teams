//! What the user does in the tab reaches the program as from a real keyboard and a real mouse.

use smithay::backend::input::{Axis, AxisSource, ButtonState, KeyState, Keycode};
use smithay::input::keyboard::FilterResult;
use smithay::input::pointer::{AxisFrame, ButtonEvent, CursorIcon, CursorImageStatus, MotionEvent};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, SERIAL_COUNTER};
use surface::{Button, Cursor, Input};

use super::Desktop;
use crate::typist::Stroke;
use crate::wire::Report;

/// What one notch of a mouse wheel is on the page, in logical pixels.
const NOTCH: f32 = 60.;
/// And in the Wayland protocol, which has mice that turn by less.
const NOTCH_PARTS: f32 = 120.;
/// Between the codes of the kernel and those of a keymap.
const KEYMAP_OFFSET: u32 = 8;

impl Desktop {
    pub(super) fn input(&mut self, input: Input) {
        if matches!(
            input,
            Input::Button { down: true, .. }
                | Input::Key { down: true, .. }
                | Input::Text(_)
                | Input::Drop { .. }
        ) {
            self.the_user_goes_on();
            self.pace.hurry();
        }
        match input {
            Input::Move { x, y, .. } | Input::Button { x, y, .. } | Input::Scroll { x, y, .. } => {
                self.pointer_at = Some(self.area.point(x, y))
            }
            _ => {}
        }
        // Modifiers come with every kind of input, and count before the rest of it.
        for stroke in self.typist.input(&input) {
            self.stroke(stroke);
        }
        match input {
            Input::Move { .. } => self.point(),
            Input::Button { button, down, .. } => {
                self.point();
                self.press(code(button), down);
            }
            Input::Leave => self.leave(),
            Input::Scroll { dx, dy, .. } => {
                self.point();
                self.scroll(dx, dy);
            }
            Input::Focused => {
                self.focused = true;
                self.refocus();
            }
            Input::FocusLost => self.lose_focus(),
            Input::Clipboard(clip) => self.take_clipboard(clip),
            Input::Drop { x, y, paths } => self.drop_files(x, y, &paths),
            // The strokes were all of it, or it means nothing here.
            _ => {}
        }
    }

    fn stroke(&mut self, stroke: Stroke) {
        let keyboard = self.keyboard.clone();
        let (code, state) = match stroke {
            Stroke::Keymap(keymap) => {
                if keyboard.set_keymap_from_string(self, keymap).is_err() {
                    log::warn!("a keymap was not understood");
                }
                return;
            }
            Stroke::Down(code) => (code, KeyState::Pressed),
            Stroke::Up(code) => (code, KeyState::Released),
        };
        let code = Keycode::new(code + KEYMAP_OFFSET);
        let (serial, time) = (SERIAL_COUNTER.next_serial(), self.now());
        keyboard.input::<(), _>(self, code, state, serial, time, |_, _, _| {
            FilterResult::Forward
        });
    }

    /// Nothing stays held down when the user goes elsewhere.
    pub(super) fn lose_focus(&mut self) {
        // While the program still listens.
        self.forget_clipboard();
        for stroke in self.typist.input(&Input::FocusLost) {
            self.stroke(stroke);
        }
        for code in self.pressed.clone() {
            self.press(code, false);
        }
        self.dismiss_menu();
        self.focused = false;
        self.refocus();
    }

    /// Tells the program where the pointer is, when that has changed: it moved, or a window did.
    pub(super) fn point(&mut self) {
        let Some(at) = self.pointer_at else {
            return;
        };
        if self.is_dragging() {
            self.drag_to(at);
        }
        let under = if self.is_dragging() {
            None
        } else {
            self.scene().under(at)
        };
        let pointed = Some((at, under.clone()));
        if self.pointed == pointed {
            return;
        }
        self.pointed = pointed;
        let location = at.to_logical(self.area.scale());
        let focus = under.map(|(surface, inside)| (surface, location - inside));
        self.move_to(focus, location);
    }

    /// The pointer is somewhere else in Teams.
    pub(super) fn leave(&mut self) {
        if let Some(at) = self.pointer_at.take() {
            self.pointed = None;
            self.move_to(None, at.to_logical(self.area.scale()));
            self.show_cursor(&CursorImageStatus::default_named());
        }
    }

    /// While files are dragged over the program, the pointer stays with them.
    pub(super) fn move_to(
        &mut self,
        focus: Option<(WlSurface, Point<f64, Logical>)>,
        location: Point<f64, Logical>,
    ) {
        if self.is_playing_drag() {
            return;
        }
        let pointer = self.pointer.clone();
        let event = MotionEvent {
            location,
            serial: SERIAL_COUNTER.next_serial(),
            time: self.now(),
        };
        pointer.motion(self, focus, &event);
        pointer.frame(self);
    }

    fn press(&mut self, code: u32, down: bool) {
        // A click does not wait for files that are dragged over the program. More may follow.
        while self.is_playing_drag() {
            self.let_files_go();
        }
        let pointer = self.pointer.clone();
        self.pressed.retain(|pressed| *pressed != code);
        if down {
            self.pressed.push(code);
        }
        if down && let Some((_, Some((surface, _)))) = &self.pointed {
            let window = self.window_of(surface);
            if let Some(window) = window {
                self.activate(&window);
            }
        }
        let event = ButtonEvent {
            serial: SERIAL_COUNTER.next_serial(),
            time: self.now(),
            button: code,
            state: if down {
                ButtonState::Pressed
            } else {
                ButtonState::Released
            },
        };
        pointer.button(self, &event);
        pointer.frame(self);
        if self.pressed.is_empty() && self.is_dragging() {
            self.end_drag();
            self.point();
        }
        // A click elsewhere can have closed a menu.
        self.refocus();
    }

    /// A program takes the notches of a wheel or the way in pixels, whichever it likes. A wheel
    /// that turns whole notches gives both. Everything else gives only the way: programs that
    /// count notches would add up the pixels and jump.
    fn scroll(&mut self, dx: f32, dy: f32) {
        if (dx, dy) == (0., 0.) {
            return;
        }
        let notches = |way: f32| way % NOTCH == 0.;
        let wheel = notches(dx) && notches(dy);
        let mut frame = AxisFrame::new(self.now()).source(if wheel {
            AxisSource::Wheel
        } else {
            AxisSource::Continuous
        });
        for (axis, way) in [(Axis::Horizontal, dx), (Axis::Vertical, dy)] {
            if way == 0. {
                continue;
            }
            frame = frame.value(axis, way.into());
            if wheel {
                frame = frame.v120(axis, (way / NOTCH * NOTCH_PARTS) as i32);
            }
        }
        let pointer = self.pointer.clone();
        pointer.axis(self, frame);
        pointer.frame(self);
    }

    pub(super) fn show_cursor(&mut self, image: &CursorImageStatus) {
        let cursor = match image {
            CursorImageStatus::Hidden => Cursor::None,
            CursorImageStatus::Named(icon) => shape(*icon),
            // One the program draws itself, as games do.
            CursorImageStatus::Surface(_) => Cursor::Default,
        };
        if self.cursor != cursor {
            self.cursor = cursor;
            self.teams.say(Report::Cursor(cursor));
        }
    }
}

/// The codes of the kernel for the buttons of a mouse.
pub(super) fn code(button: Button) -> u32 {
    match button {
        Button::Left => 0x110,
        Button::Right => 0x111,
        Button::Middle => 0x112,
    }
}

fn shape(icon: CursorIcon) -> Cursor {
    match icon {
        CursorIcon::Pointer => Cursor::Pointer,
        CursorIcon::Text | CursorIcon::VerticalText => Cursor::Text,
        CursorIcon::Crosshair | CursorIcon::Cell => Cursor::Crosshair,
        CursorIcon::Grab => Cursor::Grab,
        CursorIcon::Grabbing | CursorIcon::Move | CursorIcon::AllScroll => Cursor::Grabbing,
        CursorIcon::ColResize => Cursor::ResizeColumn,
        CursorIcon::RowResize => Cursor::ResizeRow,
        CursorIcon::EResize | CursorIcon::WResize | CursorIcon::EwResize => {
            Cursor::ResizeHorizontal
        }
        CursorIcon::NResize | CursorIcon::SResize | CursorIcon::NsResize => Cursor::ResizeVertical,
        CursorIcon::NwResize | CursorIcon::SeResize | CursorIcon::NwseResize => Cursor::ResizeNwse,
        CursorIcon::NeResize | CursorIcon::SwResize | CursorIcon::NeswResize => Cursor::ResizeNesw,
        CursorIcon::NoDrop | CursorIcon::NotAllowed => Cursor::NotAllowed,
        _ => Cursor::Default,
    }
}
