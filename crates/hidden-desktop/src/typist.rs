//! Turns what the page sends about the keyboard into presses on a keyboard of our own.
//!
//! Teams only learns the name of a key and the text it typed, never a key code, so the hidden
//! desktop has a keymap made here: every character it may need has a key.
//!
//! Letters, digits and punctuation sit where a US keyboard has them, and a character is typed there
//! when the modifiers held now give it: programs find the key code they expect. Otherwise (`A` with
//! Caps Lock, `1` of a French keyboard, which needs Shift there, `é`) it is typed with a spare key
//! that gives this character whatever is held. The page has worked out layout, Caps Lock and
//! Compose already, so the keymap has neither other layouts nor a Caps Lock key.
//!
//! Characters nobody foresaw take a spare key when they come, and the program gets the new keymap.

use std::fmt::{self, Write};

use smithay::input::keyboard::Keysym;
use surface::{Input, Modifiers};

const ENTER: u32 = 28;
const TAB: u32 = 15;

/// The keys of a US keyboard that type: the first code of a row of keys, what they type and what
/// they type with Shift.
const PLAIN: [(u32, &str, &str); 5] = [
    (2, "1234567890-=", "!@#$%^&*()_+"),
    (16, "qwertyuiop[]", "QWERTYUIOP{}"),
    (30, "asdfghjkl;'`", "ASDFGHJKL:\"~"),
    (43, "\\zxcvbnm,./", "|ZXCVBNM<>?"),
    (57, " ", " "),
];

/// The keys that type nothing: DOM name, code and symbols, the second one with Shift.
const NAMED: [(&str, u32, &str); 38] = [
    ("Escape", 1, "Escape"),
    ("Backspace", 14, "BackSpace"),
    ("Tab", TAB, "Tab, ISO_Left_Tab"),
    ("Enter", ENTER, "Return"),
    ("Home", 102, "Home"),
    ("ArrowUp", 103, "Up"),
    ("PageUp", 104, "Prior"),
    ("ArrowLeft", 105, "Left"),
    ("ArrowRight", 106, "Right"),
    ("End", 107, "End"),
    ("ArrowDown", 108, "Down"),
    ("PageDown", 109, "Next"),
    ("Insert", 110, "Insert"),
    ("Delete", 111, "Delete"),
    ("F1", 59, "F1"),
    ("F2", 60, "F2"),
    ("F3", 61, "F3"),
    ("F4", 62, "F4"),
    ("F5", 63, "F5"),
    ("F6", 64, "F6"),
    ("F7", 65, "F7"),
    ("F8", 66, "F8"),
    ("F9", 67, "F9"),
    ("F10", 68, "F10"),
    ("F11", 87, "F11"),
    ("F12", 88, "F12"),
    ("F13", 183, "F13"),
    ("F14", 184, "F14"),
    ("F15", 185, "F15"),
    ("F16", 186, "F16"),
    ("F17", 187, "F17"),
    ("F18", 188, "F18"),
    ("F19", 189, "F19"),
    ("F20", 190, "F20"),
    ("F21", 191, "F21"),
    ("F22", 192, "F22"),
    ("F23", 193, "F23"),
    ("F24", 194, "F24"),
];

/// The modifier keys in the order they go down: which one it is, its code, its symbol and the
/// modifier of the keymap it stands for.
type Modifier = (
    fn(&mut Modifiers) -> &mut bool,
    u32,
    &'static str,
    &'static str,
);
const MODIFIERS: [Modifier; 4] = [
    (|held| &mut held.ctrl, 29, "Control_L", "Control"),
    (|held| &mut held.alt, 56, "Alt_L", "Mod1"),
    (|held| &mut held.meta, 125, "Super_L", "Mod4"),
    (|held| &mut held.shift, 42, "Shift_L", "Shift"),
];

/// What has a spare key from the start, beside everything a US keyboard types: the accents and
/// signs of western European languages. Most people never see a second keymap.
const FORESEEN: &str = "àâäçéèêëîïôöùûüÿœæÀÂÄÇÉÈÊËÎÏÔÖÙÛÜŸŒÆ«»€°’“”–—…ß¿¡ñÑ";

/// Codes no keyboard sends, or hardly any, so that no program takes one for another key: first the
/// unassigned ones and the buttons of mice and gamepads, then macro keys, then those of phones and
/// cameras. The keys of remote controls and for starting programs between them are left out. 708 is
/// the last code of common keymaps.
fn spare_codes() -> impl Iterator<Item = u32> {
    (249..=351).chain(608..=708).chain(480..=575)
}

/// The middle of a keymap, between the codes and the keys: a key has one or two levels, and the
/// modifiers do what they do on every keyboard. Written out, because the program may have no xkb
/// data files to include.
const TYPES: &str = r#"};
xkb_types "typist" {
virtual_modifiers Alt,Super;
type "ONE_LEVEL" { modifiers = none; level_name[Level1] = "Any"; };
type "TWO_LEVEL" {
modifiers = Shift; map[Shift] = Level2;
level_name[Level1] = "Base"; level_name[Level2] = "Shift";
};
type "ALPHABETIC" {
modifiers = Shift+Lock; map[Shift] = Level2; map[Lock] = Level2;
level_name[Level1] = "Base"; level_name[Level2] = "Caps";
};
};
xkb_compatibility "typist" {
virtual_modifiers Alt,Super;
interpret Alt_L+AnyOf(all) {
virtualModifier = Alt; action = SetMods(modifiers=modMapMods,clearLocks);
};
interpret Super_L+AnyOf(all) {
virtualModifier = Super; action = SetMods(modifiers=modMapMods,clearLocks);
};
interpret Any+AnyOf(all) { action = SetMods(modifiers=modMapMods,clearLocks); };
};
xkb_symbols "typist" {
name[Group1] = "Rusty Teams";
"#;

/// One thing to do on the hidden desktop's keyboard. Keys are evdev codes.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Stroke {
    /// Replace the keymap (XKB text) before the next key. Keys that are down stay down.
    Keymap(String),
    Down(u32),
    Up(u32),
}

// Without the codes and the keymap: they are what was typed.
impl fmt::Debug for Stroke {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Stroke::Keymap(_) => "Keymap(..)",
            Stroke::Down(_) => "Down(..)",
            Stroke::Up(_) => "Up(..)",
        })
    }
}

/// A key that gives one character whatever is held.
struct Spare {
    code: u32,
    character: char,
    /// When it was needed last, by [`Typist::now`]; `None` for one of the first keymap, which is
    /// never given away.
    used: Option<u64>,
}

/// A key that is down, by the name the page will release it with.
struct Held {
    name: String,
    code: u32,
}

pub(crate) struct Typist {
    spares: Vec<Spare>,
    /// Counts the texts and shortcuts so far.
    now: u64,
    held: Vec<Held>,
    /// The modifier keys that are down.
    modifiers: Modifiers,
}

impl Typist {
    pub(crate) fn new() -> Typist {
        let spares = spare_codes()
            .zip(('!'..='~').chain(FORESEEN.chars()))
            .map(|(code, character)| Spare {
                code,
                character,
                used: None,
            })
            .collect();
        Typist {
            spares,
            now: 0,
            held: Vec::new(),
            modifiers: Modifiers::default(),
        }
    }

    /// The keymap to start with, and after a [`Stroke::Keymap`] that one.
    pub(crate) fn keymap(&self) -> String {
        // The codes of xkb are those of evdev plus 8. Every key is named after its evdev code.
        let mut codes =
            String::from("xkb_keymap {\nxkb_keycodes \"typist\" {\nminimum = 8;\nmaximum = 716;\n");
        let mut keys = String::from(TYPES);
        let mut key = |code: u32, symbols: fmt::Arguments<'_>| {
            // Writing to a string cannot fail.
            let _ = writeln!(codes, "<K{code}>={};", code + 8);
            let _ = writeln!(keys, "key <K{code}> {{[{symbols}]}};");
        };
        for (first, lower, upper) in PLAIN {
            for (code, (lower, upper)) in (first..).zip(lower.chars().zip(upper.chars())) {
                if let (Some(lower), Some(upper)) = (symbol(lower), symbol(upper)) {
                    key(code, format_args!("{lower}, {upper}"));
                }
            }
        }
        for (_, code, symbols) in NAMED {
            key(code, format_args!("{symbols}"));
        }
        for (_, code, symbol, _) in MODIFIERS {
            key(code, format_args!("{symbol}"));
        }
        for spare in &self.spares {
            if let Some(symbol) = symbol(spare.character) {
                key(spare.code, format_args!("{symbol}"));
            }
        }
        for (_, code, _, modifier) in MODIFIERS {
            let _ = writeln!(keys, "modifier_map {modifier} {{<K{code}>}};");
        }
        codes + &keys + "};\n};\n"
    }

    /// What a keyboard would do for this input. Input that says nothing of the keyboard gives
    /// only the modifier keys it carries.
    pub(crate) fn input(&mut self, input: &Input) -> Vec<Stroke> {
        let mut out = Vec::new();
        match input {
            Input::Move { modifiers, .. }
            | Input::Button { modifiers, .. }
            | Input::Scroll { modifiers, .. }
            | Input::Modifiers(modifiers) => self.hold(*modifiers, &mut out),
            Input::Key {
                name,
                modifiers,
                down: true,
            } => self.key_down(name, *modifiers, &mut out),
            Input::Key {
                name,
                modifiers,
                down: false,
            } => {
                self.release(|held| same_key(&held.name, name), &mut out);
                self.hold(self.with_shift(name, *modifiers), &mut out);
            }
            Input::Text(text) => self.text(text, &mut out),
            Input::FocusLost => {
                self.release(|_| true, &mut out);
                self.hold(Modifiers::default(), &mut out);
            }
            Input::Leave
            | Input::Preedit(_)
            | Input::Paste(_)
            | Input::Focused
            | Input::Clipboard(_)
            | Input::Drop { .. } => {}
        }
        out
    }

    fn key_down(&mut self, name: &str, modifiers: Modifiers, out: &mut Vec<Stroke>) {
        let character = single(name);
        let shortcut = modifiers.ctrl || modifiers.alt || modifiers.meta;
        if character.is_some() && !shortcut {
            // Its text comes on its own and types it.
            self.hold(self.with_shift(name, modifiers), out);
            return;
        }
        // Shift is taken as the page says it, also where it only served to reach a digit or a sign:
        // the shortcut is Ctrl+1, not Ctrl+Shift+1.
        let code = match character {
            Some(character) => {
                self.prepare(&[character], out);
                self.shortcut_code(character, modifiers.shift)
            }
            None => NAMED
                .iter()
                .find(|(named, ..)| *named == name)
                .map(|(_, code, _)| *code),
        };
        // Held: it repeats as a new press.
        self.release(
            |held| same_key(&held.name, name) || Some(held.code) == code,
            out,
        );
        self.hold(modifiers, out);
        if let Some(code) = code {
            out.push(Stroke::Down(code));
            self.held.push(Held {
                name: name.to_owned(),
                code,
            });
        }
    }

    /// Types every character with a press and a release of its own.
    fn text(&mut self, text: &str, out: &mut Vec<Stroke>) {
        let text = text.replace("\r\n", "\n");
        let characters: Vec<char> = text.chars().collect();
        let mut rest = &characters[..];
        while !rest.is_empty() {
            // At least one, or a character for which no key can be free would hold up the others.
            let ready = self.prepare(rest, out).max(1);
            for character in &rest[..ready] {
                self.character(*character, out);
            }
            rest = &rest[ready..];
        }
    }

    fn character(&mut self, character: char, out: &mut Vec<Stroke>) {
        // With Ctrl, Alt or Super it would be a shortcut. An input method can commit text while one
        // is held; the next input that carries it brings it back.
        let mut wanted = Modifiers {
            shift: self.modifiers.shift,
            ..Modifiers::default()
        };
        let code = match character {
            '\n' | '\r' | '\t' => {
                // Shift+Enter and Shift+Tab are something else.
                wanted.shift = false;
                Some(if character == '\t' { TAB } else { ENTER })
            }
            _ => plain(character, wanted.shift).or_else(|| self.spare(character)),
        };
        // A control character or one Unicode does not have: no key gives it.
        let Some(code) = code else {
            return;
        };
        self.release(|held| held.code == code, out);
        self.hold(wanted, out);
        out.extend([Stroke::Down(code), Stroke::Up(code)]);
    }

    /// The key of a shortcut: always the usual one for a letter or a digit, and for a sign when it
    /// gives the sign.
    fn shortcut_code(&self, character: char, shift: bool) -> Option<u32> {
        if character.is_ascii_alphanumeric() {
            plain(character, false).or_else(|| plain(character, true))
        } else {
            plain(character, shift).or_else(|| self.spare(character))
        }
    }

    fn spare(&self, character: char) -> Option<u32> {
        self.spares
            .iter()
            .find(|spare| spare.character == character)
            .map(|spare| spare.code)
    }

    /// Makes sure that the first characters have a key and says for how many. All of them, unless
    /// there are more new ones than keys to give away.
    fn prepare(&mut self, characters: &[char], out: &mut Vec<Stroke>) -> usize {
        self.now += 1;
        let mut changed = false;
        let mut ready = 0;
        for character in characters {
            // The US characters have a key for good.
            if !character.is_ascii() && symbol(*character).is_some() {
                let known = self
                    .spares
                    .iter_mut()
                    .find(|spare| spare.character == *character);
                if let Some(spare) = known {
                    spare.used = spare.used.map(|_| self.now);
                } else if self.add(*character) {
                    changed = true;
                } else {
                    break;
                }
            }
            ready += 1;
        }
        if changed {
            out.push(Stroke::Keymap(self.keymap()));
        }
        ready
    }

    /// Gives a character a free key, or else the one that was needed longest ago. Never one that is
    /// down or that this very text needs.
    fn add(&mut self, character: char) -> bool {
        let used = Some(self.now);
        // They are handed out in order and never taken back.
        if let Some(code) = spare_codes().nth(self.spares.len()) {
            self.spares.push(Spare {
                code,
                character,
                used,
            });
            return true;
        }
        let oldest = self
            .spares
            .iter_mut()
            .filter(|spare| spare.used.is_some() && spare.used != used)
            .filter(|spare| self.held.iter().all(|held| held.code != spare.code))
            .min_by_key(|spare| spare.used);
        let Some(oldest) = oldest else {
            return false;
        };
        oldest.character = character;
        oldest.used = used;
        true
    }

    /// Releases the keys that are down and match.
    fn release(&mut self, matches: impl Fn(&Held) -> bool, out: &mut Vec<Stroke>) {
        self.held.retain(|held| {
            let matches = matches(held);
            if matches {
                out.push(Stroke::Up(held.code));
            }
            !matches
        });
    }

    /// Presses and releases modifier keys until exactly these are held.
    fn hold(&mut self, mut wanted: Modifiers, out: &mut Vec<Stroke>) {
        for (which, code, ..) in MODIFIERS.iter().rev() {
            if *which(&mut self.modifiers) && !*which(&mut wanted) {
                out.push(Stroke::Up(*code));
            }
        }
        for (which, code, ..) in MODIFIERS {
            if *which(&mut wanted) && !*which(&mut self.modifiers) {
                out.push(Stroke::Down(code));
            }
        }
        self.modifiers = wanted;
    }

    /// The modifiers of a key that types. GPUI leaves Shift out for a character without upper and
    /// lower case, so there its absence says nothing: it stays as it is.
    fn with_shift(&self, name: &str, modifiers: Modifiers) -> Modifiers {
        let caseless = single(name)
            .is_some_and(|character| character.to_lowercase().eq(character.to_uppercase()));
        Modifiers {
            shift: modifiers.shift || caseless && self.modifiers.shift,
            ..modifiers
        }
    }
}

/// The character a key is named after; `None` for a named key.
fn single(name: &str) -> Option<char> {
    let mut characters = name.chars();
    characters.next().filter(|_| characters.next().is_none())
}

/// Whether two names mean the same key: `n` is `N` once Shift is held.
fn same_key(one: &str, other: &str) -> bool {
    one.eq_ignore_ascii_case(other)
}

/// The usual key that gives this character with or without Shift.
fn plain(character: char, shift: bool) -> Option<u32> {
    PLAIN.iter().find_map(|(first, lower, upper)| {
        let row = if shift { upper } else { lower };
        (*first..)
            .zip(row.chars())
            .find(|(_, typed)| *typed == character)
            .map(|(code, _)| code)
    })
}

/// The name of a character's symbol in a keymap: the old name when it has one, which every reader of
/// keymaps knows, else its code point. `None` for what no key can give.
fn symbol(character: char) -> Option<String> {
    if character.is_control() {
        return None;
    }
    let symbol = Keysym::from_char(character);
    if symbol == Keysym::NoSymbol {
        return None;
    }
    // From 0x0100_0000 on, a symbol is a code point.
    let name = symbol.name().filter(|_| symbol.raw() < 0x0100_0000);
    Some(match name {
        Some(name) => name.trim_start_matches("XK_").to_owned(),
        None => format!("U{:04X}", u32::from(character)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use surface::{Button, Clip, Modifiers};
    use xkbcommon::xkb;

    const NONE: Modifiers = Modifiers {
        shift: false,
        ctrl: false,
        alt: false,
        meta: false,
    };
    const SHIFT: Modifiers = Modifiers {
        shift: true,
        ..NONE
    };
    const CTRL: Modifiers = Modifiers { ctrl: true, ..NONE };
    const ALT: Modifiers = Modifiers { alt: true, ..NONE };

    /// The program behind the typist: it reads the strokes with a keyboard state of its own, as
    /// every Wayland program does, and fails the test when a key is pressed or released twice.
    struct Program {
        typist: Typist,
        context: xkb::Context,
        state: xkb::State,
        /// Codes, in the order they went down.
        down: Vec<u32>,
        /// The text of every key pressed without Ctrl, Alt or Super.
        typed: String,
        /// `+a@30` for a press and `-a@30` for a release: the symbol and the evdev code.
        log: Vec<String>,
        /// How often the keymap was replaced.
        keymaps: usize,
    }

    impl Program {
        fn new() -> Program {
            let typist = Typist::new();
            // Without the xkb data files: the keymap must be complete in itself.
            let context = xkb::Context::new(xkb::CONTEXT_NO_DEFAULT_INCLUDES);
            let state = read(&context, typist.keymap());
            Program {
                typist,
                context,
                state,
                down: Vec::new(),
                typed: String::new(),
                log: Vec::new(),
                keymaps: 0,
            }
        }

        /// Sends the input and gives back what the strokes were, as in `log`.
        fn send(&mut self, input: Input) -> Vec<String> {
            let before = self.log.len();
            for stroke in self.typist.input(&input) {
                match stroke {
                    Stroke::Keymap(keymap) => {
                        self.state = read(&self.context, keymap);
                        // What is held stays held, as the compositor tells it.
                        for code in &self.down {
                            self.state
                                .update_key(xkb_code(*code), xkb::KeyDirection::Down);
                        }
                        self.keymaps += 1;
                    }
                    Stroke::Down(code) => {
                        assert!(!self.down.contains(&code), "{code} is down already");
                        let blocked = ["Control", "Mod1", "Mod4"].iter().any(|name| {
                            self.state
                                .mod_name_is_active(name, xkb::STATE_MODS_EFFECTIVE)
                        });
                        if !blocked {
                            self.typed += &self.state.key_get_utf8(xkb_code(code));
                        }
                        self.log.push(self.stroke('+', code));
                        self.state
                            .update_key(xkb_code(code), xkb::KeyDirection::Down);
                        self.down.push(code);
                    }
                    Stroke::Up(code) => {
                        let index = self.down.iter().position(|down| *down == code);
                        self.down
                            .remove(index.unwrap_or_else(|| panic!("{code} is not down")));
                        self.log.push(self.stroke('-', code));
                        self.state.update_key(xkb_code(code), xkb::KeyDirection::Up);
                    }
                }
            }
            self.log[before..].to_vec()
        }

        fn stroke(&self, sign: char, code: u32) -> String {
            assert!(code <= 708, "{code} is no key code");
            let symbol = self.state.key_get_one_sym(xkb_code(code));
            format!("{sign}{}@{code}", xkb::keysym_get_name(symbol))
        }

        fn key(&mut self, name: &str, modifiers: Modifiers, down: bool) -> Vec<String> {
            self.send(Input::Key {
                name: name.into(),
                modifiers,
                down,
            })
        }

        fn text(&mut self, text: &str) -> Vec<String> {
            self.send(Input::Text(text.into()))
        }

        fn hold(&mut self, modifiers: Modifiers) -> Vec<String> {
            self.send(Input::Modifiers(modifiers))
        }
    }

    fn xkb_code(code: u32) -> xkb::Keycode {
        xkb::Keycode::new(code + 8)
    }

    fn read(context: &xkb::Context, keymap: String) -> xkb::State {
        let keymap = xkb::Keymap::new_from_string(
            context,
            keymap,
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        );
        xkb::State::new(&keymap.expect("a keymap libxkbcommon takes"))
    }

    #[test]
    fn letters_come_from_their_text_only_once() {
        let mut program = Program::new();
        assert!(program.key("a", NONE, true).is_empty());
        assert_eq!(program.text("a"), ["+a@30", "-a@30"]);
        // Held: it comes again and again, and up once.
        assert!(program.key("a", NONE, true).is_empty());
        assert_eq!(program.text("a"), ["+a@30", "-a@30"]);
        assert!(program.key("a", NONE, false).is_empty());
        // The next key goes down before the last one is up.
        program.key("b", NONE, true);
        program.text("b");
        program.key(" ", NONE, true);
        program.text(" ");
        program.key("b", NONE, false);
        program.key(" ", NONE, false);
        assert_eq!(program.typed, "aab ");
        assert_eq!(program.keymaps, 0);
    }

    #[test]
    fn a_capital_is_the_letter_key_with_shift() {
        let mut program = Program::new();
        assert_eq!(program.hold(SHIFT), ["+Shift_L@42"]);
        assert!(program.key("A", SHIFT, true).is_empty());
        assert_eq!(program.text("A"), ["+A@30", "-A@30"]);
        // For `!` the window does not say that Shift is held; it still is.
        assert!(program.key("!", NONE, true).is_empty());
        assert_eq!(program.text("!"), ["+exclam@2", "-exclam@2"]);
        assert!(program.key("!", NONE, false).is_empty());
        assert_eq!(program.hold(NONE), ["-Shift_L@42"]);
        assert_eq!(program.typed, "A!");
    }

    #[test]
    fn shortcuts_are_keys_with_modifiers() {
        let mut program = Program::new();
        assert_eq!(
            program.key("n", CTRL, true),
            ["+Control_L@29", "+n@49"],
            "Ctrl before the key"
        );
        assert_eq!(
            program.key("n", NONE, false),
            ["-n@49", "-Control_L@29"],
            "Ctrl after the key"
        );
        // Ctrl let go first, as the user did.
        program.key("z", CTRL, true);
        assert_eq!(program.key("z", CTRL, true), ["-z@44", "+z@44"]);
        assert_eq!(program.hold(NONE), ["-Control_L@29"]);
        assert_eq!(program.key("z", NONE, false), ["-z@44"]);
        // The code of a letter or digit is its own; the symbol says the rest.
        let both = Modifiers {
            shift: true,
            ..CTRL
        };
        assert_eq!(
            program.key("n", both, true),
            ["+Control_L@29", "+Shift_L@42", "+N@49"]
        );
        // Where digits need Shift, the window leaves it out: the shortcut is Ctrl+1.
        program.key("n", both, false);
        assert_eq!(program.key("1", CTRL, true), ["-Shift_L@42", "+1@2"]);
        program.key("1", CTRL, false);
        program.key("+", CTRL, true);
        assert!(program.log.last().unwrap().starts_with("+plus@"));
        assert_ne!(program.log.last().unwrap(), "+plus@13");
        program.key("+", CTRL, false);
        program.key("-", CTRL, true);
        assert_eq!(program.log.last().unwrap(), "+minus@12");
        program.key("-", NONE, false);
        assert!(program.down.is_empty());
        assert_eq!(program.typed, "");
        assert_eq!(program.keymaps, 0);
    }

    #[test]
    fn a_shortcut_with_an_unknown_character_adds_it_too() {
        let mut program = Program::new();
        let strokes = program.key("ж", CTRL, true);
        assert_eq!(strokes[0], "+Control_L@29");
        assert!(strokes[1].starts_with("+Cyrillic_zhe@"));
        assert_eq!(program.keymaps, 1);
        program.key("ж", NONE, false);
        assert!(program.down.is_empty());
    }

    #[test]
    fn named_keys_repeat_as_press_and_release() {
        let mut program = Program::new();
        assert_eq!(program.key("ArrowDown", NONE, true), ["+Down@108"]);
        for _ in 0..3 {
            assert_eq!(
                program.key("ArrowDown", NONE, true),
                ["-Down@108", "+Down@108"]
            );
        }
        assert_eq!(program.key("ArrowDown", NONE, false), ["-Down@108"]);
        assert!(program.key("ArrowDown", NONE, false).is_empty());
        // Shift+arrow selects.
        assert_eq!(
            program.key("ArrowRight", SHIFT, true),
            ["+Shift_L@42", "+Right@106"]
        );
        assert_eq!(
            program.key("ArrowRight", NONE, false),
            ["-Right@106", "-Shift_L@42"]
        );
    }

    #[test]
    fn every_named_key_has_its_own_code() {
        let mut program = Program::new();
        let names = [
            ("Enter", "Return@28"),
            ("Tab", "Tab@15"),
            ("Escape", "Escape@1"),
            ("Backspace", "BackSpace@14"),
            ("Delete", "Delete@111"),
            ("Insert", "Insert@110"),
            ("ArrowLeft", "Left@105"),
            ("ArrowRight", "Right@106"),
            ("ArrowUp", "Up@103"),
            ("ArrowDown", "Down@108"),
            ("Home", "Home@102"),
            ("End", "End@107"),
            ("PageUp", "Prior@104"),
            ("PageDown", "Next@109"),
            ("F1", "F1@59"),
            ("F10", "F10@68"),
            ("F11", "F11@87"),
            ("F12", "F12@88"),
            ("F13", "F13@183"),
            ("F24", "F24@194"),
        ];
        for (name, expected) in names {
            assert_eq!(program.key(name, NONE, true), [format!("+{expected}")]);
            assert_eq!(program.key(name, NONE, false), [format!("-{expected}")]);
        }
        for number in 1..=24 {
            assert_eq!(program.key(&format!("F{number}"), NONE, true).len(), 1);
        }
        assert_eq!(program.down.len(), 24, "no two share a code");
        // No such key.
        for name in ["", "F0", "F25", "F+1", "copy"] {
            assert!(program.key(name, NONE, true).is_empty());
        }
    }

    #[test]
    fn accented_letters_need_no_new_keymap() {
        let mut program = Program::new();
        let lower = "àâäçéèêëîïôöùûüÿœæ";
        let all = format!("{lower}{}«»€°’“”–—…ß¿¡ñ", lower.to_uppercase());
        for shift in [NONE, SHIFT] {
            program.hold(shift);
            program.typed.clear();
            program.text(&all);
            assert_eq!(program.typed, all);
        }
        assert_eq!(program.keymaps, 0);
    }

    #[test]
    fn an_unknown_character_adds_itself_to_the_keymap() {
        let mut program = Program::new();
        program.text("Ж");
        assert_eq!((program.typed.as_str(), program.keymaps), ("Ж", 1));
        program.text("Ж");
        assert_eq!((program.typed.as_str(), program.keymaps), ("ЖЖ", 1));
        // Several at once are one new keymap, characters outside the first plane too.
        program.typed.clear();
        program.text("жук 👩🏽‍💻 жук ❤️");
        assert_eq!(program.typed, "жук 👩🏽‍💻 жук ❤️");
        assert_eq!(program.keymaps, 2);
        assert!(program.down.is_empty());
    }

    #[test]
    fn a_character_typed_while_shift_is_held_is_that_character() {
        let mut program = Program::new();
        // French: `1` needs Shift, `&` and `é` do not, and Caps Lock turns letters around.
        program.hold(SHIFT);
        let ascii: String = (' '..='~').collect();
        program.text(&ascii);
        assert_eq!(program.typed, ascii);
        assert_eq!(program.hold(NONE), ["-Shift_L@42"], "held all the time");
        program.typed.clear();
        program.text(&ascii);
        assert_eq!(program.typed, ascii);
        assert_eq!(program.keymaps, 0);
    }

    #[test]
    fn a_plain_letter_keeps_its_normal_code_and_a_turned_one_does_not() {
        let mut program = Program::new();
        assert_eq!(program.text("q"), ["+q@16", "-q@16"]);
        // Caps Lock.
        assert_eq!(program.text("Q").len(), 2);
        assert!(!program.log.last().unwrap().ends_with("@16"));
        program.hold(SHIFT);
        assert_eq!(program.text("Q"), ["+Q@16", "-Q@16"]);
        assert_eq!(program.text("1").len(), 2);
        assert!(!program.log.last().unwrap().ends_with("@2"));
    }

    #[test]
    fn text_is_typed_without_ctrl_alt_and_super() {
        let mut program = Program::new();
        let all = Modifiers {
            shift: true,
            ctrl: true,
            alt: true,
            meta: true,
        };
        assert_eq!(program.hold(all).len(), 4);
        // An input method can commit while they are held; Ctrl+A would select everything.
        program.text("aé");
        assert_eq!(program.typed, "aé");
        assert_eq!(program.down, [42]);
        // They come back with the next input that carries them.
        assert_eq!(program.hold(all).len(), 3);
        // A key that only composes sends no text and must not lift them.
        assert!(program.text("").is_empty());
    }

    #[test]
    fn a_line_break_is_enter_and_a_tab_is_tab() {
        let mut program = Program::new();
        program.hold(SHIFT);
        program.text("a\r\nb\nc\rd\te\u{8}\u{7f}\0");
        let pressed: Vec<_> = program
            .log
            .iter()
            .filter(|stroke| stroke.starts_with('+'))
            .map(|stroke| stroke.split('@').next().unwrap())
            .collect();
        // Shift+Enter and Shift+Tab are something else.
        assert_eq!(
            pressed,
            [
                "+Shift_L", "+a", "+Return", "+b", "+Return", "+c", "+Return", "+d", "+Tab", "+e"
            ]
        );
    }

    #[test]
    fn modifiers_follow_whatever_carries_them() {
        let mut program = Program::new();
        let wheel = |modifiers| Input::Scroll {
            x: 1.,
            y: 1.,
            dx: 0.,
            dy: 30.,
            modifiers,
        };
        assert_eq!(program.send(wheel(CTRL)), ["+Control_L@29"]);
        assert!(program.send(wheel(CTRL)).is_empty());
        let click = Input::Button {
            x: 1.,
            y: 1.,
            button: Button::Left,
            down: true,
            modifiers: SHIFT,
        };
        assert_eq!(program.send(click), ["-Control_L@29", "+Shift_L@42"]);
        let moved = Input::Move {
            x: 1.,
            y: 1.,
            modifiers: NONE,
        };
        assert_eq!(program.send(moved), ["-Shift_L@42"]);
        // Alt alone opens a menu.
        assert_eq!(program.hold(ALT), ["+Alt_L@56"]);
        assert_eq!(program.hold(NONE), ["-Alt_L@56"]);
        let meta = Modifiers { meta: true, ..NONE };
        assert_eq!(program.hold(meta), ["+Super_L@125"]);
        let active = |name: &str| {
            program
                .state
                .mod_name_is_active(name, xkb::STATE_MODS_EFFECTIVE)
        };
        assert!(active("Mod4") && active("Super"));
    }

    #[test]
    fn losing_the_focus_releases_everything() {
        let mut program = Program::new();
        let all = Modifiers {
            shift: true,
            ctrl: true,
            alt: true,
            meta: true,
        };
        program.key("ArrowDown", all, true);
        program.key("s", all, true);
        let strokes = program.send(Input::FocusLost);
        assert_eq!(strokes.len(), 6);
        assert!(strokes[0].starts_with("-Down@") && strokes[1].starts_with("-S@"));
        assert!(program.down.is_empty());
        assert!(program.send(Input::FocusLost).is_empty());
        // What is let go afterwards is up already.
        assert!(program.key("s", NONE, false).is_empty());
        assert!(program.key("ArrowDown", NONE, false).is_empty());
    }

    #[test]
    fn a_key_held_as_a_shortcut_can_be_typed() {
        let mut program = Program::new();
        program.key("n", CTRL, true);
        // Ctrl is let go, the key is not: from now on it types.
        program.key("n", NONE, true);
        assert_eq!(program.text("n"), ["-n@49", "+n@49", "-n@49"]);
        assert!(program.key("n", NONE, false).is_empty());
        assert_eq!(program.typed, "n");
        // Shift changes the name of a held key, not the key.
        let alt_shift = Modifiers { shift: true, ..ALT };
        program.key("n", ALT, true);
        program.key("N", alt_shift, true);
        program.key("n", NONE, false);
        assert!(program.down.is_empty());
    }

    #[test]
    fn the_character_used_longest_ago_makes_room() {
        let mut program = Program::new();
        let characters: Vec<char> = ('\u{4e00}'..='\u{5200}').collect();
        // Held through all of it.
        program.key("一", CTRL, true);
        let held = program.down[1];
        program.text("二");
        for character in &characters[10..] {
            program.typed.clear();
            program.text(&format!("{character}二é"));
            assert_eq!(program.typed, format!("{character}二é"));
        }
        assert!(
            program.keymaps <= characters.len(),
            "`二` is in use and stays"
        );
        assert_eq!(program.down, [held], "a key that is down is not given away");
        program.key("一", NONE, false);
        assert!(program.down.is_empty());
        // More at once than there are keys.
        program.typed.clear();
        let text: String = characters.iter().collect();
        program.text(&text);
        assert_eq!(program.typed, text);
        program.typed.clear();
        let known: String = (' '..='~').chain("éœ€’".chars()).collect();
        let keymaps = program.keymaps;
        program.text(&known);
        assert_eq!(program.typed, known);
        assert_eq!(program.keymaps, keymaps, "the first keymap's stay");
    }

    #[test]
    fn the_keymap_types_what_was_asked() {
        let mut program = Program::new();
        // Everything with an old name of its own and much without.
        let characters: Vec<char> = ('\u{a0}'..'\u{3200}')
            .chain('\u{ac00}'..'\u{ac40}')
            .chain('\u{fe00}'..'\u{fe10}')
            .chain('\u{1f300}'..'\u{1f700}')
            .chain(['\u{e0067}', '\u{10fffd}'])
            .collect();
        for some in characters.chunks(100) {
            program.typed.clear();
            let text: String = some.iter().collect();
            program.text(&text);
            assert_eq!(program.typed, text);
        }
        // No key can type these.
        program.typed.clear();
        program.text("a\u{ffff}\u{85}b");
        assert_eq!(program.typed, "ab");
    }

    #[test]
    fn other_input_presses_nothing() {
        let mut program = Program::new();
        program.hold(SHIFT);
        for input in [
            Input::Focused,
            Input::Leave,
            Input::Paste("a".into()),
            Input::Preedit("a".into()),
            Input::Clipboard(Clip::default()),
            Input::Drop {
                x: 0.,
                y: 0.,
                paths: Vec::new(),
            },
        ] {
            assert!(program.send(input).is_empty());
        }
    }

    #[test]
    fn strokes_stay_out_of_debug_output() {
        let mut typist = Typist::new();
        let strokes = typist.input(&Input::Text("ж".into()));
        assert_eq!(
            format!("{strokes:?}"),
            "[Keymap(..), Down(..), Up(..)]",
            "a key code is what was typed"
        );
    }
}
