//! Turns the surface's [`Input`] into DevTools `Input.*` calls. Keeps what the protocol needs
//! across calls: held keys and buttons (so losing focus can release them), the click count of a
//! double click and whether text is being composed. Never logs: the calls carry typed text.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use surface::{Button, Input, Modifiers};

const DOUBLE_CLICK: Duration = Duration::from_millis(500);
const DOUBLE_CLICK_SLOP: f32 = 4.0;

/// One protocol call.
#[derive(Clone, PartialEq)]
pub(crate) struct Call {
    pub method: &'static str,
    pub params: Value,
}

// The parameters carry typed text, the master password among it: only the method is printed.
impl std::fmt::Debug for Call {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Call")
            .field("method", &self.method)
            .finish_non_exhaustive()
    }
}

fn call(method: &'static str, params: Value) -> Call {
    Call { method, params }
}

#[derive(Clone)]
struct HeldKey {
    key: String,
    code: String,
    vk: u32,
}

#[derive(Default)]
pub(crate) struct InputState {
    held: BTreeMap<String, HeldKey>,
    buttons: u32,
    position: (f32, f32),
    last_click: Option<(Instant, Button, f32, f32, u32)>,
    composing: bool,
}

fn modifier_bits(modifiers: Modifiers) -> u32 {
    u32::from(modifiers.alt)
        | u32::from(modifiers.ctrl) << 1
        | u32::from(modifiers.meta) << 2
        | u32::from(modifiers.shift) << 3
}

fn button_name(button: Button) -> &'static str {
    match button {
        Button::Left => "left",
        Button::Middle => "middle",
        Button::Right => "right",
    }
}

fn button_bit(button: Button) -> u32 {
    match button {
        Button::Left => 1,
        Button::Right => 2,
        Button::Middle => 4,
    }
}

/// `(code, windowsVirtualKeyCode, text)` of the keys that have a name.
fn named_key(name: &str) -> Option<(&'static str, u32, Option<&'static str>)> {
    Some(match name {
        "Enter" => ("Enter", 13, Some("\r")),
        "Tab" => ("Tab", 9, None),
        "Escape" => ("Escape", 27, None),
        "Backspace" => ("Backspace", 8, None),
        "Delete" => ("Delete", 46, None),
        "Insert" => ("Insert", 45, None),
        "ArrowLeft" => ("ArrowLeft", 37, None),
        "ArrowUp" => ("ArrowUp", 38, None),
        "ArrowRight" => ("ArrowRight", 39, None),
        "ArrowDown" => ("ArrowDown", 40, None),
        "Home" => ("Home", 36, None),
        "End" => ("End", 35, None),
        "PageUp" => ("PageUp", 33, None),
        "PageDown" => ("PageDown", 34, None),
        "Shift" => ("ShiftLeft", 16, None),
        "Control" => ("ControlLeft", 17, None),
        "Alt" => ("AltLeft", 18, None),
        "Meta" => ("MetaLeft", 91, None),
        "CapsLock" => ("CapsLock", 20, None),
        " " => ("Space", 32, None),
        "F1" => ("F1", 112, None),
        "F2" => ("F2", 113, None),
        "F3" => ("F3", 114, None),
        "F4" => ("F4", 115, None),
        "F5" => ("F5", 116, None),
        "F6" => ("F6", 117, None),
        "F7" => ("F7", 118, None),
        "F8" => ("F8", 119, None),
        "F9" => ("F9", 120, None),
        "F10" => ("F10", 121, None),
        "F11" => ("F11", 122, None),
        "F12" => ("F12", 123, None),
        _ => return None,
    })
}

/// `(code, virtual key code)` of a one-character key; the code is empty when the layout decides.
fn character_key(name: &str) -> (String, u32) {
    let mut chars = name.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else {
        return (String::new(), 0);
    };
    if c.is_ascii_alphabetic() {
        (
            format!("Key{}", c.to_ascii_uppercase()),
            u32::from(c.to_ascii_uppercase()),
        )
    } else if c.is_ascii_digit() {
        (format!("Digit{c}"), u32::from(c))
    } else {
        (String::new(), 0)
    }
}

/// The editing command a Ctrl shortcut stands for. Paste is not here: the host reads the
/// clipboard and sends [`Input::Paste`].
fn shortcut_command(name: &str, modifiers: Modifiers) -> Option<&'static str> {
    if !modifiers.ctrl || modifiers.alt || modifiers.meta {
        return None;
    }
    match name.to_ascii_lowercase().as_str() {
        "a" => Some("selectAll"),
        "c" => Some("copy"),
        "x" => Some("cut"),
        "z" if modifiers.shift => Some("redo"),
        "z" => Some("undo"),
        "y" => Some("redo"),
        _ => None,
    }
}

impl InputState {
    /// The calls that carry `input` out, in order.
    pub(crate) fn translate(&mut self, input: Input, now: Instant) -> Vec<Call> {
        match input {
            Input::Move { x, y, modifiers } => {
                self.position = (x, y);
                vec![self.mouse("mouseMoved", x, y, None, 0, modifiers)]
            }
            Input::Button {
                x,
                y,
                button,
                down,
                modifiers,
            } => {
                self.position = (x, y);
                if down {
                    let count = self.click_count(now, button, x, y);
                    self.buttons |= button_bit(button);
                    vec![self.mouse("mousePressed", x, y, Some(button), count, modifiers)]
                } else {
                    self.buttons &= !button_bit(button);
                    let count = self.last_click.map_or(1, |click| click.4);
                    vec![self.mouse("mouseReleased", x, y, Some(button), count, modifiers)]
                }
            }
            // Off the page: hover states end, no element is under the pointer.
            Input::Leave => {
                vec![self.mouse("mouseMoved", -1.0, -1.0, None, 0, Modifiers::default())]
            }
            Input::Scroll {
                x,
                y,
                dx,
                dy,
                modifiers,
            } => vec![call(
                "Input.dispatchMouseEvent",
                json!({"type": "mouseWheel", "x": x, "y": y, "deltaX": dx, "deltaY": dy,
                       "buttons": self.buttons, "modifiers": modifier_bits(modifiers)}),
            )],
            Input::Key {
                name,
                modifiers,
                down,
            } => self.key(&name, modifiers, down),
            Input::Text(text) => {
                self.composing = false;
                vec![call("Input.insertText", json!({ "text": text }))]
            }
            Input::Preedit(text) => {
                if text.is_empty() && !self.composing {
                    return Vec::new();
                }
                self.composing = !text.is_empty();
                let end = text.encode_utf16().count();
                vec![call(
                    "Input.imeSetComposition",
                    json!({"text": text, "selectionStart": end, "selectionEnd": end}),
                )]
            }
            Input::Paste(text) => {
                self.composing = false;
                vec![call("Input.insertText", json!({ "text": text }))]
            }
            Input::FocusLost => self.release_all(),
            // For desktop programs; a web page has no use for them.
            Input::Focused | Input::Modifiers(_) | Input::Clipboard(_) | Input::Drop { .. } => {
                Vec::new()
            }
        }
    }

    fn mouse(
        &self,
        kind: &str,
        x: f32,
        y: f32,
        button: Option<Button>,
        click_count: u32,
        modifiers: Modifiers,
    ) -> Call {
        let button = button.or_else(|| {
            [Button::Left, Button::Right, Button::Middle]
                .into_iter()
                .find(|button| self.buttons & button_bit(*button) != 0)
        });
        let mut params = json!({"type": kind, "x": x, "y": y, "buttons": self.buttons,
                                "modifiers": modifier_bits(modifiers),
                                "button": button.map_or("none", button_name)});
        if click_count > 0 {
            params["clickCount"] = json!(click_count);
        }
        call("Input.dispatchMouseEvent", params)
    }

    fn click_count(&mut self, now: Instant, button: Button, x: f32, y: f32) -> u32 {
        let count = match self.last_click {
            Some((at, last, lx, ly, count))
                if last == button
                    && now.duration_since(at) <= DOUBLE_CLICK
                    && (lx - x).abs() <= DOUBLE_CLICK_SLOP
                    && (ly - y).abs() <= DOUBLE_CLICK_SLOP =>
            {
                count + 1
            }
            _ => 1,
        };
        self.last_click = Some((now, button, x, y, count));
        count
    }

    fn key(&mut self, name: &str, modifiers: Modifiers, down: bool) -> Vec<Call> {
        let bits = modifier_bits(modifiers);
        if !down {
            let held = self.held.remove(name).unwrap_or_else(|| {
                let (code, vk) = code_of(name);
                HeldKey {
                    key: name.to_owned(),
                    code,
                    vk,
                }
            });
            return vec![key_call("keyUp", &held, bits, None, false, None)];
        }
        let (code, vk) = code_of(name);
        let text = named_key(name).and_then(|key| key.2);
        let repeat = self.held.contains_key(name);
        let held = HeldKey {
            key: name.to_owned(),
            code,
            vk,
        };
        let command = shortcut_command(name, modifiers);
        let call = key_call("down", &held, bits, text, repeat, command);
        self.held.insert(name.to_owned(), held);
        vec![call]
    }

    /// Releases what is held and ends a composition: the surface is no longer being typed on.
    fn release_all(&mut self) -> Vec<Call> {
        let mut calls = Vec::new();
        if self.composing {
            self.composing = false;
            calls.push(call(
                "Input.imeSetComposition",
                json!({"text": "", "selectionStart": 0, "selectionEnd": 0}),
            ));
        }
        for held in std::mem::take(&mut self.held).into_values() {
            calls.push(key_call("keyUp", &held, 0, None, false, None));
        }
        for button in [Button::Left, Button::Right, Button::Middle] {
            if self.buttons & button_bit(button) != 0 {
                self.buttons &= !button_bit(button);
                let (x, y) = self.position;
                calls.push(self.mouse(
                    "mouseReleased",
                    x,
                    y,
                    Some(button),
                    1,
                    Modifiers::default(),
                ));
            }
        }
        calls
    }
}

fn code_of(name: &str) -> (String, u32) {
    match named_key(name) {
        Some((code, vk, _)) => (code.to_owned(), vk),
        None => character_key(name),
    }
}

fn key_call(
    kind: &str,
    held: &HeldKey,
    modifiers: u32,
    text: Option<&str>,
    repeat: bool,
    command: Option<&str>,
) -> Call {
    let kind = match (kind, text) {
        ("keyUp", _) => "keyUp",
        (_, Some(_)) => "keyDown",
        _ => "rawKeyDown",
    };
    let mut params = json!({
        "type": kind,
        "key": held.key,
        "code": held.code,
        "windowsVirtualKeyCode": held.vk,
        "nativeVirtualKeyCode": held.vk,
        "modifiers": modifiers,
    });
    if let Some(text) = text {
        params["text"] = json!(text);
        params["unmodifiedText"] = json!(text);
    }
    if repeat {
        params["autoRepeat"] = json!(true);
    }
    if let Some(command) = command {
        params["commands"] = json!([command]);
    }
    call("Input.dispatchKeyEvent", params)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(name: &str, down: bool) -> Input {
        Input::Key {
            name: name.into(),
            modifiers: Modifiers::default(),
            down,
        }
    }

    #[test]
    fn a_printable_key_inserts_no_text_of_its_own() {
        let mut state = InputState::default();
        let calls = state.translate(key("a", true), Instant::now());
        assert_eq!(calls[0].params["type"], "rawKeyDown");
        assert!(calls[0].params.get("text").is_none());
        let text = state.translate(Input::Text("a".into()), Instant::now());
        assert_eq!(text[0].method, "Input.insertText");
    }

    #[test]
    fn a_call_prints_its_method_but_never_the_typed_text() {
        let mut state = InputState::default();
        let now = Instant::now();
        let mut calls = state.translate(Input::Text("hunter2".into()), now);
        calls.extend(state.translate(Input::Preedit("hunter2".into()), now));
        calls.extend(state.translate(Input::Paste("hunter2".into()), now));
        for call in calls {
            let printed = format!("{call:?}");
            assert!(!printed.contains("hunter2"), "{printed}");
            assert!(printed.contains(call.method), "{printed}");
        }
    }

    #[test]
    fn enter_carries_its_text_so_forms_submit() {
        let mut state = InputState::default();
        let calls = state.translate(key("Enter", true), Instant::now());
        assert_eq!(calls[0].params["type"], "keyDown");
        assert_eq!(calls[0].params["text"], "\r");
    }

    #[test]
    fn focus_lost_releases_every_held_key_and_button_once() {
        let mut state = InputState::default();
        let now = Instant::now();
        state.translate(key("a", true), now);
        state.translate(key("Shift", true), now);
        state.translate(
            Input::Button {
                x: 5.0,
                y: 6.0,
                button: Button::Left,
                down: true,
                modifiers: Modifiers::default(),
            },
            now,
        );
        state.translate(Input::Preedit("^".into()), now);
        let calls = state.translate(Input::FocusLost, now);
        let kinds: Vec<_> = calls
            .iter()
            .filter_map(|c| c.params["type"].as_str())
            .collect();
        assert_eq!(kinds.iter().filter(|k| **k == "keyUp").count(), 2);
        assert_eq!(kinds.iter().filter(|k| **k == "mouseReleased").count(), 1);
        assert_eq!(calls[0].method, "Input.imeSetComposition");
        assert!(state.translate(Input::FocusLost, now).is_empty());
    }

    #[test]
    fn a_held_key_repeats_and_two_quick_clicks_are_a_double_click() {
        let mut state = InputState::default();
        let now = Instant::now();
        state.translate(key("ArrowDown", true), now);
        let again = state.translate(key("ArrowDown", true), now);
        assert_eq!(again[0].params["autoRepeat"], true);
        let press = |state: &mut InputState, at| {
            state.translate(
                Input::Button {
                    x: 1.0,
                    y: 1.0,
                    button: Button::Left,
                    down: true,
                    modifiers: Modifiers::default(),
                },
                at,
            )
        };
        assert_eq!(press(&mut state, now)[0].params["clickCount"], 1);
        assert_eq!(
            press(&mut state, now + Duration::from_millis(200))[0].params["clickCount"],
            2
        );
        assert_eq!(
            press(&mut state, now + Duration::from_secs(2))[0].params["clickCount"],
            1
        );
    }

    #[test]
    fn pointer_events_carry_their_own_modifiers() {
        let mut state = InputState::default();
        let now = Instant::now();
        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        let press = state.translate(
            Input::Button {
                x: 1.0,
                y: 1.0,
                button: Button::Left,
                down: true,
                modifiers: shift,
            },
            now,
        );
        assert_eq!(press[0].params["modifiers"], 8);
        let wheel = state.translate(
            Input::Scroll {
                x: 1.0,
                y: 1.0,
                dx: 0.0,
                dy: 5.0,
                modifiers: shift,
            },
            now,
        );
        assert_eq!(wheel[0].params["modifiers"], 8);
        let both = Modifiers {
            ctrl: true,
            ..shift
        };
        let moved = state.translate(
            Input::Move {
                x: 2.0,
                y: 2.0,
                modifiers: both,
            },
            now,
        );
        assert_eq!(moved[0].params["modifiers"], 8 | 2);
        let moved = state.translate(
            Input::Move {
                x: 3.0,
                y: 3.0,
                modifiers: Modifiers::default(),
            },
            now,
        );
        assert_eq!(moved[0].params["modifiers"], 0);
    }

    #[test]
    fn ctrl_a_is_select_all_and_ctrl_v_is_left_to_the_host() {
        let mut state = InputState::default();
        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::default()
        };
        let all = state.translate(
            Input::Key {
                name: "a".into(),
                modifiers: ctrl,
                down: true,
            },
            Instant::now(),
        );
        assert_eq!(all[0].params["commands"][0], "selectAll");
        let paste = state.translate(
            Input::Key {
                name: "v".into(),
                modifiers: ctrl,
                down: true,
            },
            Instant::now(),
        );
        assert!(paste[0].params.get("commands").is_none());
    }
}
