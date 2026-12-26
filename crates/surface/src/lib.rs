//! The types of an embedded surface: another program's picture shown inside a Teams tab.
//! Input goes in, frames and requests come out. No GPUI and no protocol code here, so the page
//! that shows a surface and the helper that drives one only share this vocabulary.
//!
//! Coordinates and rectangles are in logical pixels of the surface: the page's own CSS pixels,
//! with the origin at the top left. A [`Size`] counts physical pixels, so the logical area is
//! `width / scale` by `height / scale`, and a [`Frame`] is `width` by `height` physical pixels.
//!
//! Two kinds of program use it: a web page (the vault) and an ordinary desktop program. What only
//! one of them needs says so.

use std::fmt;
use std::path::PathBuf;

/// The size of the area the surface is shown in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Size {
    pub width: u32,
    pub height: u32,
    pub scale: f32,
}

/// One picture of the surface, 8 bits per channel, blue first, rows top to bottom.
#[derive(Clone, PartialEq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// The scale it was drawn at: it covers `width / scale` by `height / scale` logical pixels.
    pub scale: f32,
    pub bgra: Vec<u8>,
}

impl fmt::Debug for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Frame")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("scale", &self.scale)
            .finish_non_exhaustive()
    }
}

/// What a clipboard holds, in the forms a desktop program understands. A part that is `None` is
/// not offered.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Clip {
    pub text: Option<String>,
    pub html: Option<String>,
    /// A picture as a PNG file.
    pub png: Option<Vec<u8>>,
}

// Only which parts there are: the content must not reach a log.
impl fmt::Debug for Clip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Clip")
            .field("text", &self.text.is_some())
            .field("html", &self.html.is_some())
            .field("png", &self.png.is_some())
            .finish()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub meta: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Middle,
    Right,
}

/// What the user does to the surface.
#[derive(Clone, PartialEq)]
pub enum Input {
    /// The pointer moved over the surface. `modifiers` are the keys held meanwhile, as for
    /// buttons and the wheel: a Shift-click is one.
    Move {
        x: f32,
        y: f32,
        modifiers: Modifiers,
    },
    /// A pointer button went down or up at this position.
    Button {
        x: f32,
        y: f32,
        button: Button,
        down: bool,
        modifiers: Modifiers,
    },
    /// The pointer left the surface.
    Leave,
    /// A wheel or touchpad scroll; a positive `dy` scrolls the content down, a positive `dx`
    /// to the right.
    Scroll {
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
        modifiers: Modifiers,
    },
    /// A key went down (`down`, repeated while held) or up. `name` is the DOM key value:
    /// `"Enter"`, `"ArrowLeft"`, `"a"`, `"F5"`. Text typed with printable keys arrives as
    /// [`Input::Text`], not through the key, so a key never inserts text twice.
    Key {
        name: String,
        modifiers: Modifiers,
        down: bool,
    },
    /// Text the input method or the keyboard committed.
    Text(String),
    /// The input method's uncommitted text; empty ends the composition.
    Preedit(String),
    /// Text from the system clipboard, sent only when the user asked to paste. For a web page; a
    /// desktop program gets [`Input::Clipboard`] and the paste key itself.
    Paste(String),
    /// The surface has the keyboard.
    Focused,
    /// The surface lost focus: held keys and buttons are released.
    FocusLost,
    /// The modifier keys held now, sent when that changes without another key (Alt alone opens a
    /// menu). For a desktop program.
    Modifiers(Modifiers),
    /// The system clipboard's new content, before anything can be pasted from it. For a desktop
    /// program.
    Clipboard(Clip),
    /// Files were dropped on the surface at this position. For a desktop program.
    Drop { x: f32, y: f32, paths: Vec<PathBuf> },
}

// Typed text, pasted text and composed text must not reach a log through a `{:?}`.
impl fmt::Debug for Input {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Input::Move { .. } => f.write_str("Input::Move"),
            Input::Button { .. } => f.write_str("Input::Button"),
            Input::Leave => f.write_str("Input::Leave"),
            Input::Scroll { .. } => f.write_str("Input::Scroll"),
            Input::Key { .. } => f.write_str("Input::Key"),
            Input::Text(_) => f.write_str("Input::Text(..)"),
            Input::Preedit(_) => f.write_str("Input::Preedit(..)"),
            Input::Paste(_) => f.write_str("Input::Paste(..)"),
            Input::Focused => f.write_str("Input::Focused"),
            Input::FocusLost => f.write_str("Input::FocusLost"),
            Input::Modifiers(_) => f.write_str("Input::Modifiers"),
            Input::Clipboard(_) => f.write_str("Input::Clipboard(..)"),
            Input::Drop { .. } => f.write_str("Input::Drop"),
        }
    }
}

/// Text that must not be shown or logged: a copied password. No `Serialize`, and `Debug`
/// prints no content.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(text: String) -> Secret {
        Secret(text)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Cursor {
    #[default]
    Default,
    Pointer,
    Text,
    Crosshair,
    Grab,
    Grabbing,
    ResizeColumn,
    ResizeRow,
    /// The left or right edge of a window.
    ResizeHorizontal,
    /// The top or bottom edge of a window.
    ResizeVertical,
    /// The top left or bottom right corner of a window.
    ResizeNwse,
    /// The top right or bottom left corner of a window.
    ResizeNesw,
    NotAllowed,
    None,
}

/// Why a surface ended. The page says it in the user's language.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ended {
    /// A reason already in the user's language, for what the other reasons do not say: the program
    /// behind the surface did not start, or what its owner knows better than the page.
    Said(String),
    /// The server could not be reached.
    Unreachable,
    /// The server's certificate is not trusted.
    Certificate,
    /// The page could not be loaded.
    LoadFailed,
    Crashed,
    /// The page was closed.
    Closed,
    /// The program behind the surface stopped.
    Stopped,
}

/// What the surface asks of the page that shows it.
#[derive(Clone, PartialEq)]
pub enum Event {
    Frame(Frame),
    Cursor(Cursor),
    /// The surface copied text: the system clipboard should get it, marked secret.
    Copy(Secret),
    /// The surface copied something ordinary: the system clipboard should get it as it is.
    Copied(Clip),
    /// The surface asks to be looked at: another start of its program, a reminder.
    Attention,
    /// The surface wants this address opened outside it.
    OpenUrl(String),
    /// The surface wants files; answer with `files_picked(id, ..)`.
    PickFiles {
        id: u64,
        multiple: bool,
    },
    /// A download finished into `temp`; `name` is the file name the server suggested.
    SaveFile {
        id: u64,
        name: String,
        temp: PathBuf,
    },
    /// Where the text caret is, so the input method can place its window; `None` without one.
    ImeArea(Option<[f32; 4]>),
    /// The surface ended and cannot continue.
    Gone(Ended),
    /// A native list (a drop-down) wants drawing at `rect` (x, y, width, height); answer with
    /// `selected(id, ..)`.
    Select {
        id: u64,
        options: Vec<String>,
        selected: usize,
        rect: [f32; 4],
    },
}

impl fmt::Debug for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Event::Frame(frame) => f.debug_tuple("Frame").field(frame).finish(),
            Event::Cursor(cursor) => f.debug_tuple("Cursor").field(cursor).finish(),
            Event::Copy(_) => f.write_str("Copy(..)"),
            Event::Copied(_) => f.write_str("Copied(..)"),
            Event::Attention => f.write_str("Attention"),
            Event::OpenUrl(_) => f.write_str("OpenUrl(..)"),
            Event::PickFiles { id, multiple } => f
                .debug_struct("PickFiles")
                .field("id", id)
                .field("multiple", multiple)
                .finish(),
            Event::SaveFile { id, .. } => f.debug_struct("SaveFile").field("id", id).finish(),
            Event::ImeArea(area) => f.debug_tuple("ImeArea").field(area).finish(),
            Event::Gone(reason) => f.debug_tuple("Gone").field(reason).finish(),
            Event::Select { id, rect, .. } => f
                .debug_struct("Select")
                .field("id", id)
                .field("rect", rect)
                .finish_non_exhaustive(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_and_typed_text_stay_out_of_debug_output() {
        let secret = Secret::new("hunter2".into());
        assert!(!format!("{secret:?}").contains("hunter2"));
        assert!(!format!("{:?}", Event::Copy(secret)).contains("hunter2"));
        assert!(!format!("{:?}", Input::Text("hunter2".into())).contains("hunter2"));
        assert!(!format!("{:?}", Input::Paste("hunter2".into())).contains("hunter2"));
        let url = Event::OpenUrl("https://x.test/secret-path".into());
        assert!(!format!("{url:?}").contains("secret-path"));
        let clip = Clip {
            text: Some("hunter2".into()),
            html: Some("<b>hunter2</b>".into()),
            png: None,
        };
        assert_eq!(
            format!("{clip:?}"),
            "Clip { text: true, html: true, png: false }"
        );
        assert!(!format!("{:?}", Input::Clipboard(clip.clone())).contains("hunter2"));
        assert!(!format!("{:?}", Event::Copied(clip)).contains("hunter2"));
        let dropped = Input::Drop {
            x: 0.,
            y: 0.,
            paths: vec!["/home/x/hunter2.pdf".into()],
        };
        assert!(!format!("{dropped:?}").contains("hunter2"));
    }
}
