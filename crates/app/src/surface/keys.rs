//! Turns what the keyboard and the input method do into what a surface is sent, without any GPUI
//! type: the page feeds it and forwards what comes out.

use ::surface::{Input, Modifiers};

/// One key press as the window reports it.
pub struct Press<'a> {
    /// GPUI's name for the key: `"a"`, `"enter"`, `"left"`, `"f5"`.
    pub key: &'a str,
    /// What the key types with the current modifiers and layout.
    pub key_char: Option<&'a str>,
    pub modifiers: Modifiers,
    /// Ctrl on Linux and Windows, Cmd on macOS: the key the desktop's shortcuts use.
    pub main: bool,
}

/// Keys, held keys and the text being composed; what the surface believes of the keyboard.
#[derive(Default)]
pub struct Keyboard {
    /// The text being composed (dead key, input method).
    marked: Option<String>,
    /// Keys the surface believes are down: GPUI's name and the DOM name that was sent.
    held: Vec<(String, String)>,
}

impl Keyboard {
    pub fn marked(&self) -> Option<&str> {
        self.marked.as_deref()
    }

    pub fn is_composing(&self) -> bool {
        self.marked.is_some()
    }

    /// A modifier tapped alone is not a key for the surface.
    pub fn is_modifier(key: &str) -> bool {
        matches!(
            key,
            "shift" | "control" | "alt" | "platform" | "function" | "capslock"
        )
    }

    /// What a taken key press sends to a web page. The clipboard is read only for a paste key,
    /// and the text goes as [`Input::Paste`] without a key of its own.
    pub fn key_down(
        &mut self,
        press: &Press<'_>,
        clipboard: impl FnOnce() -> Option<String>,
    ) -> Vec<Input> {
        if is_paste(press) {
            return clipboard().map(Input::Paste).into_iter().collect();
        }
        self.press(press)
    }

    /// Whether this key is down already: another press of it is the keyboard's repeat.
    pub fn holds(&self, key: &str) -> bool {
        self.held.iter().any(|(held, _)| held == key)
    }

    /// The key and the text of a press, a paste key's like any other: what a desktop program gets.
    pub fn press(&mut self, press: &Press<'_>) -> Vec<Input> {
        let mut out = Vec::new();
        // While composing, a key is a part of the composition, not a key of its own.
        if !self.is_composing()
            && let Some(name) = dom_key(press)
        {
            if !self.holds(press.key) {
                self.held.push((press.key.to_owned(), name.clone()));
            }
            out.push(Input::Key {
                name,
                modifiers: press.modifiers,
                down: true,
            });
        }
        // Only Shift may be held while text is typed, the rule GPUI's own windows use. The key
        // carries no text, so the text is sent here once.
        let typed = press
            .key_char
            .filter(|_| !(press.modifiers.ctrl || press.modifiers.alt || press.modifiers.meta));
        if let Some(text) = typed {
            out.extend(self.commit(text));
        }
        out
    }

    pub fn key_up(&mut self, key: &str, modifiers: Modifiers) -> Vec<Input> {
        let Some(index) = self.held.iter().position(|(held, _)| held == key) else {
            // Shift let go before the key: `!` went down and `1` comes up.
            return self.release_keys(modifiers);
        };
        let (_, name) = self.held.remove(index);
        vec![Input::Key {
            name,
            modifiers,
            down: false,
        }]
    }

    fn release_keys(&mut self, modifiers: Modifiers) -> Vec<Input> {
        std::mem::take(&mut self.held)
            .into_iter()
            .map(|(_, name)| Input::Key {
                name,
                modifiers,
                down: false,
            })
            .collect()
    }

    /// Committed text. It ends a composition.
    pub fn commit(&mut self, text: &str) -> Vec<Input> {
        let composing = self.marked.take().is_some();
        if !text.is_empty() {
            vec![Input::Text(text.to_owned())]
        } else if composing {
            vec![Input::Preedit(String::new())]
        } else {
            Vec::new()
        }
    }

    /// The input method's uncommitted text; empty ends the composition.
    pub fn preedit(&mut self, text: &str) -> Vec<Input> {
        let marked = (!text.is_empty()).then(|| text.to_owned());
        if self.marked == marked {
            return Vec::new();
        }
        self.marked = marked;
        vec![Input::Preedit(text.to_owned())]
    }

    /// The composed text stays as it is.
    pub fn unmark(&mut self) -> Vec<Input> {
        match self.marked.clone() {
            Some(text) => self.commit(&text),
            None => Vec::new(),
        }
    }

    /// Forgets everything held; the surface releases its side on [`Input::FocusLost`].
    pub fn reset(&mut self) {
        self.marked = None;
        self.held.clear();
    }
}

/// Ctrl+V, Shift+Insert: the keys of a paste, also the ones from before Ctrl+V. Ctrl+Shift+V,
/// which pastes without formatting, is one too.
pub fn is_paste(press: &Press<'_>) -> bool {
    let modifiers = &press.modifiers;
    if modifiers.alt {
        return false;
    }
    match press.key {
        "v" => press.main,
        "insert" => modifiers.shift && !press.main,
        _ => false,
    }
}

/// The DOM `key` value of a key press; `None` for a key the web page has no name for.
fn dom_key(press: &Press<'_>) -> Option<String> {
    let named = match press.key {
        "enter" => "Enter",
        "escape" => "Escape",
        "backspace" => "Backspace",
        "tab" => "Tab",
        "delete" => "Delete",
        "insert" => "Insert",
        "left" => "ArrowLeft",
        "right" => "ArrowRight",
        "up" => "ArrowUp",
        "down" => "ArrowDown",
        "home" => "Home",
        "end" => "End",
        "pageup" => "PageUp",
        "pagedown" => "PageDown",
        "space" => " ",
        other => {
            if let Some(number) = other.strip_prefix('f')
                && number.parse::<u8>().is_ok_and(|n| (1..=24).contains(&n))
            {
                return Some(format!("F{number}"));
            }
            // A letter, digit or symbol: the character itself, as typed.
            let typed = press.key_char.filter(|text| text.chars().count() == 1);
            return typed
                .or_else(|| Some(other).filter(|key| key.chars().count() == 1))
                .map(str::to_owned);
        }
    };
    Some(named.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press<'a>(key: &'a str, key_char: Option<&'a str>) -> Press<'a> {
        Press {
            key,
            key_char,
            modifiers: Modifiers::default(),
            main: false,
        }
    }

    fn ctrl<'a>(key: &'a str) -> Press<'a> {
        Press {
            key,
            key_char: None,
            modifiers: Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
            main: true,
        }
    }

    fn no_clipboard() -> Option<String> {
        panic!("the clipboard must not be read")
    }

    #[test]
    fn a_typed_character_is_sent_once() {
        let mut keyboard = Keyboard::default();
        let sent = keyboard.key_down(&press("a", Some("a")), no_clipboard);
        let text: Vec<_> = sent
            .iter()
            .filter(|input| matches!(input, Input::Text(_)))
            .collect();
        assert_eq!(text, [&Input::Text("a".into())]);
        // The key itself carries no text.
        assert!(sent.iter().any(|input| matches!(
            input,
            Input::Key { name, down: true, .. } if name == "a"
        )));
        assert_eq!(sent.len(), 2);
    }

    #[test]
    fn a_dead_key_sends_preedit_then_text() {
        let mut keyboard = Keyboard::default();
        assert_eq!(keyboard.preedit("^"), [Input::Preedit("^".into())]);
        // The same composition again says nothing new.
        assert_eq!(keyboard.preedit("^"), []);
        // A key pressed while composing is a part of the composition.
        assert_eq!(keyboard.key_down(&press("e", None), no_clipboard), []);
        assert_eq!(keyboard.commit("ê"), [Input::Text("ê".into())]);
        assert!(!keyboard.is_composing());
        // Cancelling a composition ends it without text.
        keyboard.preedit("´");
        assert_eq!(keyboard.commit(""), [Input::Preedit(String::new())]);
    }

    #[test]
    fn paste_is_read_only_on_the_paste_key() {
        let mut keyboard = Keyboard::default();
        keyboard.key_down(&press("a", Some("a")), no_clipboard);
        keyboard.key_down(&ctrl("c"), no_clipboard);
        keyboard.key_down(&press("enter", None), no_clipboard);
        let mut reads = 0;
        let sent = keyboard.key_down(&ctrl("v"), || {
            reads += 1;
            Some("pasted".into())
        });
        assert_eq!(reads, 1);
        // Paste replaces the key: no `v` key goes down.
        assert_eq!(sent, [Input::Paste("pasted".into())]);
        let mut shift_insert = press("insert", None);
        shift_insert.modifiers.shift = true;
        assert_eq!(
            keyboard.key_down(&shift_insert, || Some("again".into())),
            [Input::Paste("again".into())]
        );
        // Nothing on the clipboard: nothing is sent.
        assert_eq!(keyboard.key_down(&ctrl("v"), || None), []);
    }

    #[test]
    fn a_shortcut_key_inserts_no_text_and_release_matches_the_press() {
        let mut keyboard = Keyboard::default();
        let sent = keyboard.key_down(&ctrl("a"), no_clipboard);
        assert!(matches!(
            &sent[..],
            [Input::Key { name, modifiers, down: true }] if name == "a" && modifiers.ctrl
        ));
        let up = keyboard.key_up("a", Modifiers::default());
        assert!(matches!(&up[..], [Input::Key { name, down: false, .. }] if name == "a"));
        // Named keys use the DOM names.
        let sent = keyboard.key_down(&press("left", None), no_clipboard);
        assert!(matches!(&sent[..], [Input::Key { name, .. }] if name == "ArrowLeft"));
    }

    #[test]
    fn shift_released_early_releases_what_is_held() {
        let mut keyboard = Keyboard::default();
        let mut bang = press("!", Some("!"));
        bang.modifiers.shift = true;
        keyboard.key_down(&bang, no_clipboard);
        let up = keyboard.key_up("1", Modifiers::default());
        assert!(matches!(&up[..], [Input::Key { name, down: false, .. }] if name == "!"));
        assert_eq!(keyboard.key_up("1", Modifiers::default()), []);
    }

    #[test]
    fn the_paste_keys_are_these() {
        let with = |key: &'static str, shift, ctrl, alt| Press {
            key,
            key_char: None,
            modifiers: Modifiers {
                shift,
                ctrl,
                alt,
                meta: false,
            },
            main: ctrl,
        };
        for press in [
            with("v", false, true, false),
            with("v", true, true, false),
            with("insert", true, false, false),
        ] {
            assert!(is_paste(&press), "{}", press.key);
        }
        for press in [
            with("v", false, false, false),
            with("v", false, true, true),
            with("insert", false, false, false),
            with("insert", false, true, false),
        ] {
            assert!(!is_paste(&press), "{}", press.key);
        }
    }
}
