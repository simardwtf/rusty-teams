//! Turns what the page sends about the keyboard into presses on a keyboard of our own.
//!
//! Teams only learns the name of a key and the text it typed, never a key code, so the hidden
//! desktop has a keymap made here: every character it may need has a key.

use surface::Input;

/// One thing to do on the hidden desktop's keyboard. Keys are evdev codes.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Stroke {
    /// Replace the keymap (XKB text) before the next key.
    Keymap(String),
    Down(u32),
    Up(u32),
}

pub(crate) struct Typist {}

impl Typist {
    pub(crate) fn new() -> Typist {
        todo!("the typist")
    }

    /// The keymap to start with.
    pub(crate) fn keymap(&self) -> String {
        todo!("the typist")
    }

    /// What a keyboard would do for this input. Input that says nothing of the keyboard gives
    /// only the modifier keys it carries.
    pub(crate) fn input(&mut self, _input: &Input) -> Vec<Stroke> {
        todo!("the typist")
    }
}
