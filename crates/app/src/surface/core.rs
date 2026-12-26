//! What the page decides, without GPUI: when input reaches the surface, what a copy does to the
//! clipboard, what a native list needs. The page only draws this and feeds it the window's events.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ::surface::{Button, Clip, Cursor, Ended, Event, Frame, Input, Modifiers, Size};
use app_base::clip::ClipDigest;
use app_base::secret_clipboard::{ClearTimer, Protection, SECRET_CLIPBOARD_TTL, text_digest};
use tokio::sync::mpsc::Receiver;

use super::keys::{Keyboard, Press, is_paste};
use super::{Cover, Kind, Source};

/// The height of the line an input method's window must not cover, around the last click.
const CLICKED_LINE: f32 = 20.;

/// What starting the surface gives: the part that takes input and the events it sends back.
pub type Started = (Box<dyn Source>, Receiver<Event>);

/// What the page does outside itself. The clipboard, threads and windows are behind it so that a
/// test never touches the desktop.
pub trait Host {
    /// Copies with the password-manager hint; never falls back to an unmarked copy.
    fn copy_secret(&mut self, text: &str) -> Protection;
    /// The ordinary clipboard, for a copy that could not be marked.
    fn write_plain(&mut self, text: &str);
    /// Clears a marked copy once the time is up, if it is unchanged, on a thread of its own that
    /// outlives the page.
    fn clear_marked_later(&mut self, timer: ClearTimer);
    /// Clears an unmarked copy the next time the window has focus after the time is up.
    fn clear_plain_when_focused(&mut self, clear: PlainClear);
    fn open_url(&mut self, url: &str);
    /// The ordinary clipboard, for an ordinary copy in all its forms.
    fn write_clip(&mut self, clip: Clip);
}

/// The desktop's clipboard, looked at only when it is needed.
pub trait Clipboard {
    /// It is marked as a secret. Found out without reading it: its owner may give it only once.
    fn is_marked_secret(&self) -> bool;
    /// `None` when nobody answered.
    fn read(&mut self) -> Option<Clip>;
    /// `clip` is a secret Teams itself copied and has not cleared yet.
    fn is_own_secret(&self, clip: &Clip) -> bool;
}

/// Clears an unmarked copy: not before the time is up, and only while the window has focus,
/// because reading the clipboard of another program needs it.
pub struct PlainClear {
    timer: ClearTimer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Ask again later.
    Wait,
    Done,
}

impl PlainClear {
    pub fn new(text: &str) -> PlainClear {
        PlainClear {
            timer: ClearTimer::new(text_digest(text)),
        }
    }

    pub fn timer(&self) -> &ClearTimer {
        &self.timer
    }

    /// `read` gives the clipboard's text; `clear` empties it. Only text that is still the copied
    /// one is cleared.
    pub fn step(
        &self,
        now: Instant,
        window_focused: bool,
        read: impl FnOnce() -> Option<String>,
        clear: impl FnOnce(),
    ) -> Step {
        if !window_focused || !self.timer.due(now) {
            return Step::Wait;
        }
        if self.timer.should_clear(read().as_deref()) {
            clear();
        }
        Step::Done
    }
}

/// What the page says besides the picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notice {
    /// A copy could not be marked secret and was put on the clipboard as it is.
    UnmarkedCopy,
    SaveFailed,
}

/// The timer of the newest copied secret: a newer copy replaces the clipboard, so an older
/// one has nothing left to clear. One of these and one thread serve every copy.
#[derive(Default)]
pub struct NewestTimer {
    pending: Option<(ClearTimer, Instant)>,
}

impl NewestTimer {
    pub fn offer(&mut self, timer: ClearTimer, now: Instant) {
        self.pending = Some((timer, now + SECRET_CLIPBOARD_TTL));
    }

    /// How long until the timer is due; `None` without one.
    pub fn wait(&self, now: Instant) -> Option<Duration> {
        let (_, deadline) = self.pending.as_ref()?;
        Some(deadline.saturating_duration_since(now))
    }

    pub fn take_due(&mut self, now: Instant) -> Option<ClearTimer> {
        let due = self
            .pending
            .as_ref()
            .is_some_and(|(_, deadline)| *deadline <= now);
        if due {
            self.pending.take().map(|(timer, _)| timer)
        } else {
            None
        }
    }
}

/// What a surface event needs from a window.
#[derive(Debug, PartialEq, Eq)]
pub enum Ui {
    PickFiles {
        id: u64,
        multiple: bool,
    },
    SaveFile {
        name: String,
        temp: PathBuf,
    },
    /// The surface asks to be looked at.
    Attention,
}

/// What a desktop program is given of the desktop's clipboard, and when.
///
/// A copy the program made stays with it, and goes out to the desktop too. So what the desktop
/// holds is handed over only when it is something else than that copy, and newer. Only digests
/// are kept, no content.
#[derive(Default)]
struct HandOver {
    /// What the program was given since it has the keyboard; it forgets it with the keyboard.
    given: Option<ClipDigest>,
    /// The program's newest copy, until something newer replaces it.
    copied: Option<ClipDigest>,
    /// What the desktop may still show although it is older than that copy, which takes a moment
    /// to arrive there.
    older: Vec<ClipDigest>,
    /// What the desktop held when it was last looked at.
    seen: Option<ClipDigest>,
    /// The program that owns the clipboard did not answer the last time.
    silent: bool,
}

impl HandOver {
    /// Looks at the desktop's clipboard and gives what the program does not have yet. A secret is
    /// given only when a paste `asked` for it.
    fn look(&mut self, mut clipboard: impl Clipboard, asked: bool) -> Option<Clip> {
        if !asked && clipboard.is_marked_secret() {
            return None;
        }
        let clip = clipboard.read();
        self.silent = clip.is_none();
        let clip = clip?;
        if !asked && clipboard.is_own_secret(&clip) {
            return None;
        }
        let held = ClipDigest::of(&clip);
        self.seen = Some(held.clone());
        if let Some(copied) = &self.copied {
            // The program's own copy, perhaps with less in it; or nothing at all, which is no
            // reason to take the copy away.
            if held.is_part_of(copied) {
                self.older.clear();
                return None;
            }
            if self.older.iter().any(|older| held.is_part_of(older)) {
                return None;
            }
            self.copied = None;
            self.older.clear();
        }
        // An empty clipboard is worth telling only to a program that was given something.
        let known = match &self.given {
            Some(given) => *given == held,
            None => held.is_empty(),
        };
        if known {
            return None;
        }
        self.given = Some(held);
        Some(clip)
    }

    /// The program copied `clip`; it goes to the desktop now.
    fn copied(&mut self, clip: &Clip) {
        let earlier = self.copied.replace(ClipDigest::of(clip));
        self.older
            .extend(self.seen.clone().into_iter().chain(earlier));
        self.given = None;
        // The clipboard's owner is this app now.
        self.silent = false;
    }

    /// The program lost the keyboard. By the time it has it again its copy has long arrived, so
    /// what the desktop holds then was copied after it.
    fn keyboard_lost(&mut self) {
        self.given = None;
        self.older.clear();
    }
}

/// A native list the surface wants drawn.
#[derive(Clone, Debug, PartialEq)]
pub struct List {
    pub id: u64,
    pub options: Vec<String>,
    pub highlighted: usize,
    pub rect: [f32; 4],
}

pub struct Core {
    kind: Kind,
    start: Box<dyn Fn() -> Result<Started, String>>,
    source: Option<Box<dyn Source>>,
    error: Option<String>,
    generation: u64,
    size: Option<Size>,
    shown: bool,
    /// The page's window is on screen, not minimised. Always so for a web page.
    window_visible: bool,
    cover: Option<Cover>,
    anyway: bool,
    /// What the running surface was last told of [`Core::in_sight`]; it starts in sight.
    told_in_sight: bool,
    /// The surface has the keyboard, and a program was told so.
    focused: bool,
    keyboard: Keyboard,
    /// The modifier keys a program was last told of.
    modifiers: Modifiers,
    hand_over: HandOver,
    /// The right button went down before the program had the keyboard: a paste from its menu may
    /// follow, and what it needs goes over with the keyboard.
    menu_opens: bool,
    buttons: Vec<Button>,
    pointer_inside: bool,
    cursor: Cursor,
    ime_area: Option<[f32; 4]>,
    /// The newest picture the page has not taken yet.
    frame: Option<Frame>,
    list: Option<List>,
    notice: Option<Notice>,
    said_unmarked: bool,
}

impl Core {
    pub fn new(kind: Kind, start: impl Fn() -> Result<Started, String> + 'static) -> Core {
        Core {
            kind,
            start: Box::new(start),
            source: None,
            error: None,
            generation: 0,
            size: None,
            shown: true,
            window_visible: true,
            cover: None,
            anyway: false,
            told_in_sight: true,
            focused: false,
            keyboard: Keyboard::default(),
            modifiers: Modifiers::default(),
            hand_over: HandOver::default(),
            menu_opens: false,
            buttons: Vec::new(),
            pointer_inside: false,
            cursor: Cursor::Default,
            ime_area: None,
            frame: None,
            list: None,
            notice: None,
            said_unmarked: false,
        }
    }

    // ---- life of the surface -------------------------------------------------------------

    /// Starts the surface unless it runs, failed or ended; each of those waits for [`retry`].
    pub fn start_if_idle(&mut self) -> Option<(u64, Receiver<Event>)> {
        if self.source.is_some() || self.error.is_some() {
            return None;
        }
        match (self.start)() {
            Ok((mut source, events)) => {
                if let Some(size) = self.size {
                    source.resize(size);
                }
                self.source = Some(source);
                self.told_in_sight = true;
                self.sync_in_sight();
                self.generation += 1;
                Some((self.generation, events))
            }
            Err(reason) => {
                self.error = Some(reason);
                None
            }
        }
    }

    pub fn retry(&mut self) -> Option<(u64, Receiver<Event>)> {
        if self.source.is_some() {
            return None;
        }
        self.error = None;
        self.start_if_idle()
    }

    /// Why the surface is not there, if it is not.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn is_running(&self) -> bool {
        self.source.is_some()
    }

    /// Stops using the surface; dropping it ends it.
    pub fn stop(&mut self) {
        self.reset_state();
        self.source = None;
    }

    fn reset_state(&mut self) {
        self.keyboard.reset();
        self.modifiers = Modifiers::default();
        self.hand_over = HandOver::default();
        self.menu_opens = false;
        self.buttons.clear();
        self.pointer_inside = false;
        self.focused = false;
        self.cursor = Cursor::Default;
        self.ime_area = None;
        self.frame = None;
        self.list = None;
    }

    fn gone(&mut self, reason: String) {
        self.stop();
        self.error = Some(reason);
    }

    /// The events of a surface ended without a word.
    pub fn on_closed(&mut self, generation: u64, reason: String) {
        if generation == self.generation && self.source.is_some() {
            self.gone(reason);
        }
    }

    pub fn resize(&mut self, size: Size) {
        if self.size == Some(size) {
            return;
        }
        self.size = Some(size);
        if let Some(source) = &mut self.source {
            source.resize(size);
        }
    }

    pub fn set_shown(&mut self, shown: bool) {
        if self.shown == shown {
            return;
        }
        if !shown {
            // Let go while the page still takes input.
            self.let_go();
            self.pointer_gone();
        }
        self.shown = shown;
        self.sync_in_sight();
    }

    pub fn is_shown(&self) -> bool {
        self.shown
    }

    /// A minimised window takes a program out of sight as another tab does. Not a web page: out
    /// of sight it loses its picture, and the user coming back would find it empty.
    /// True when that changed something.
    pub fn set_window_visible(&mut self, visible: bool) -> bool {
        if self.window_visible == visible || self.kind == Kind::Web {
            return false;
        }
        if !visible {
            self.let_go();
            self.pointer_gone();
        }
        self.window_visible = visible;
        self.sync_in_sight();
        true
    }

    pub fn set_covered(&mut self, cover: Option<Cover>) {
        if self.cover == cover {
            return;
        }
        self.cover = cover;
        self.anyway = false;
        if self.picture_hidden() {
            // Whatever is held is let go before nothing more is sent.
            self.let_go();
            self.pointer_gone();
            self.list_dismiss();
        }
        self.sync_in_sight();
    }

    pub fn show_anyway(&mut self) {
        if self.cover.is_some() {
            self.anyway = true;
            self.sync_in_sight();
        }
    }

    /// The picture is not drawn and nothing reaches the surface.
    pub fn picture_hidden(&self) -> bool {
        self.cover.is_some() && !self.anyway
    }

    /// The page is on screen and its picture is drawn: only then does the surface draw pictures.
    pub fn in_sight(&self) -> bool {
        self.shown && self.window_visible && !self.picture_hidden()
    }

    /// Tells the surface when it goes out of sight or comes back, so a tab nobody sees costs
    /// no pictures; its session goes on.
    fn sync_in_sight(&mut self) {
        let in_sight = self.in_sight();
        // A picture from before must not be shown when the page is back: the vault may have
        // locked meanwhile. The restarted screencast sends the current one.
        if !in_sight && self.kind == Kind::Web {
            self.frame = None;
        }
        if !in_sight {
            self.menu_opens = false;
        }
        if let Some(source) = &mut self.source
            && in_sight != self.told_in_sight
        {
            self.told_in_sight = in_sight;
            source.set_visible(in_sight);
        }
    }

    /// Whether the last picture is still worth showing. A web page's goes when the page is out of
    /// sight; a program's stays, so that the page is not empty until the next one.
    pub fn keeps_picture(&self) -> bool {
        self.is_running() && (self.kind == Kind::Program || self.in_sight())
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    pub fn cover(&self) -> Option<Cover> {
        self.cover
    }

    fn active(&self) -> bool {
        self.source.is_some() && self.in_sight()
    }

    fn send(&mut self, input: Input) {
        if self.active()
            && let Some(source) = &mut self.source
        {
            source.send(input);
        }
    }

    fn send_all(&mut self, inputs: Vec<Input>) {
        for input in inputs {
            self.send(input);
        }
    }

    // ---- what the surface shows ------------------------------------------------------------

    /// The newest picture, once; older ones that nobody took are gone.
    pub fn take_frame(&mut self) -> Option<Frame> {
        self.frame.take()
    }

    pub fn cursor(&self) -> Cursor {
        self.cursor
    }

    pub fn ime_area(&self) -> Option<[f32; 4]> {
        self.ime_area
    }

    pub fn list(&self) -> Option<&List> {
        self.list.as_ref()
    }

    pub fn notice(&self) -> Option<Notice> {
        self.notice
    }

    pub fn dismiss_notice(&mut self) {
        self.notice = None;
    }

    pub fn marked(&self) -> Option<&str> {
        self.keyboard.marked()
    }

    // ---- input -------------------------------------------------------------------------------

    /// Whether the page has the window's keyboard. A surface that is not there or not in sight
    /// cannot have it; it gets it with the next layout once it can. `clipboard` is read only for
    /// a program that gets the keyboard now, and not when it is a secret.
    pub fn set_focused(&mut self, focused: bool, clipboard: impl Clipboard) {
        let focused = focused && self.active();
        if self.focused == focused {
            return;
        }
        if !focused {
            self.let_go();
            return;
        }
        self.focused = true;
        if self.kind == Kind::Program {
            self.send(Input::Focused);
            let asked = std::mem::take(&mut self.menu_opens);
            self.hand_over_unless_silent(clipboard, asked);
        }
    }

    /// Before the press of the right button that opens a program's menu, from which the user may
    /// paste: the program gets the clipboard as it is now, a secret too. `focused`: the page has
    /// the window's keyboard, perhaps only since this press.
    pub fn before_right_press(&mut self, focused: bool, clipboard: impl Clipboard) {
        if self.kind != Kind::Program || !self.active() || self.list.is_some() {
            return;
        }
        if focused && !self.focused {
            self.focused = true;
            self.send(Input::Focused);
        }
        if self.focused {
            self.hand_over_unless_silent(clipboard, true);
        } else {
            self.menu_opens = true;
        }
    }

    /// An owner that did not answer is not waited for at every click into the page.
    fn hand_over_unless_silent(&mut self, clipboard: impl Clipboard, asked: bool) {
        if !self.hand_over.silent {
            self.hand_over_clipboard(clipboard, asked);
        }
    }

    /// Takes the keyboard from the surface.
    pub fn let_go(&mut self) {
        if !std::mem::take(&mut self.focused) {
            return;
        }
        self.keyboard.reset();
        self.modifiers = Modifiers::default();
        self.hand_over.keyboard_lost();
        self.buttons.clear();
        // Sent directly: this is what lets the surface release what it holds.
        if let Some(source) = &mut self.source {
            source.send(Input::FocusLost);
        }
    }

    fn hand_over_clipboard(&mut self, clipboard: impl Clipboard, asked: bool) {
        if let Some(clip) = self.hand_over.look(clipboard, asked) {
            self.send(Input::Clipboard(clip));
        }
    }

    /// Takes a key press for the surface; false leaves it to Teams. `teams_owns` says the key is a
    /// Teams shortcut. `clipboard` is read only for a paste key; it gives `None` when nobody
    /// answered.
    pub fn key_down(
        &mut self,
        press: &Press<'_>,
        teams_owns: bool,
        mut clipboard: impl Clipboard,
    ) -> bool {
        if !self.active() || !self.focused || teams_owns || Keyboard::is_modifier(press.key) {
            return false;
        }
        if self.list.is_some() {
            self.list_key(press.key);
            return true;
        }
        let inputs = match self.kind {
            Kind::Web => self
                .keyboard
                .key_down(press, || clipboard.read().and_then(|clip| clip.text)),
            Kind::Program => {
                // Once for a press, not for each repeat of a held key.
                if is_paste(press) && !self.keyboard.holds(press.key) {
                    self.hand_over_clipboard(clipboard, true);
                }
                self.keyboard.press(press)
            }
        };
        self.send_all(inputs);
        true
    }

    /// The modifier keys held now. A web page gets them with its keys and clicks; a program also
    /// alone.
    pub fn modifiers_changed(&mut self, modifiers: Modifiers) {
        if self.kind == Kind::Program && self.focused && self.modifiers != modifiers {
            self.modifiers = modifiers;
            self.send(Input::Modifiers(modifiers));
        }
    }

    pub fn key_up(&mut self, key: &str, modifiers: Modifiers) {
        if !self.active() || !self.focused {
            return;
        }
        let inputs = self.keyboard.key_up(key, modifiers);
        self.send_all(inputs);
    }

    pub fn preedit(&mut self, text: &str) {
        if self.active() {
            let inputs = self.keyboard.preedit(text);
            self.send_all(inputs);
        }
    }

    pub fn commit(&mut self, text: &str) {
        if self.active() {
            let inputs = self.keyboard.commit(text);
            self.send_all(inputs);
        }
    }

    pub fn unmark(&mut self) {
        if self.active() {
            let inputs = self.keyboard.unmark();
            self.send_all(inputs);
        }
    }

    /// A button went down at a position inside the surface, in its CSS pixels. While a list is
    /// open the click only closes it. `modifiers` are the keys held with it, as for every pointer event.
    pub fn mouse_down(&mut self, x: f32, y: f32, button: Button, modifiers: Modifiers) {
        if !self.active() {
            return;
        }
        if self.list.is_some() {
            self.list_dismiss();
            return;
        }
        if !self.buttons.contains(&button) {
            self.buttons.push(button);
        }
        self.pointer_inside = true;
        self.menu_opens &= button == Button::Right;
        if self.kind == Kind::Program {
            // It never says where its caret is; it is most likely where the user clicked.
            self.ime_area = Some([x, y - CLICKED_LINE / 2., 1., CLICKED_LINE]);
        }
        self.send(Input::Button {
            x,
            y,
            button,
            down: true,
            modifiers,
        });
    }

    pub fn mouse_up(&mut self, x: f32, y: f32, button: Button, modifiers: Modifiers) {
        let Some(index) = self.buttons.iter().position(|down| *down == button) else {
            return;
        };
        self.buttons.remove(index);
        self.send(Input::Button {
            x,
            y,
            button,
            down: false,
            modifiers,
        });
    }

    /// `hovered`: the pointer is over the surface. A drag goes on outside it.
    pub fn mouse_move(&mut self, x: f32, y: f32, hovered: bool, modifiers: Modifiers) {
        if !self.active() {
            return;
        }
        if hovered || !self.buttons.is_empty() {
            self.pointer_inside = true;
            self.send(Input::Move { x, y, modifiers });
        } else {
            self.pointer_gone();
        }
    }

    pub fn pointer_gone(&mut self) {
        if std::mem::take(&mut self.pointer_inside) {
            self.send(Input::Leave);
        }
    }

    /// The window's wheel delta: positive `dy` moves the content down, which is the reverse of
    /// the web page's scroll.
    pub fn scroll(&mut self, x: f32, y: f32, dx: f32, dy: f32, modifiers: Modifiers) {
        if self.list.is_none() {
            self.send(Input::Scroll {
                x,
                y,
                dx: -dx,
                dy: -dy,
                modifiers,
            });
        }
    }

    /// Files dropped at a position inside the surface. Only a program takes them.
    pub fn files_dropped(&mut self, x: f32, y: f32, paths: Vec<PathBuf>) {
        if self.kind == Kind::Program {
            self.send(Input::Drop { x, y, paths });
        }
    }

    /// Whether the surface wants the input method: a web page only while a text caret is on it. A
    /// program never says, and accents typed with dead keys come this way too.
    pub fn accepts_text(&self) -> bool {
        self.active() && (self.kind == Kind::Program || self.ime_area.is_some())
    }

    /// The dialog's answer; one for a surface that has been replaced since is dropped.
    pub fn files_picked(&mut self, generation: u64, id: u64, paths: Vec<PathBuf>) {
        if generation != self.generation {
            return;
        }
        if let Some(source) = &mut self.source {
            source.files_picked(id, paths);
        }
    }

    // ---- native list -------------------------------------------------------------------------

    pub fn list_choose(&mut self, index: usize) {
        let Some(list) = self.list.take_if(|list| index < list.options.len()) else {
            return;
        };
        if let Some(source) = &mut self.source {
            source.selected(list.id, Some(index));
        }
    }

    /// Closes the list without a choice.
    pub fn list_dismiss(&mut self) {
        if let Some(list) = self.list.take()
            && let Some(source) = &mut self.source
        {
            source.selected(list.id, None);
        }
    }

    fn list_key(&mut self, key: &str) {
        let Some(list) = &mut self.list else {
            return;
        };
        match key {
            "down" => list.highlighted = (list.highlighted + 1).min(list.options.len() - 1),
            "up" => list.highlighted = list.highlighted.saturating_sub(1),
            "home" => list.highlighted = 0,
            "end" => list.highlighted = list.options.len() - 1,
            "enter" | "space" => {
                let index = list.highlighted;
                self.list_choose(index);
            }
            "escape" => self.list_dismiss(),
            _ => {}
        }
    }

    // ---- events from the surface --------------------------------------------------------------

    pub fn on_event(&mut self, generation: u64, event: Event, host: &mut dyn Host) -> Option<Ui> {
        // An event of a surface that was replaced or dropped says nothing about this one.
        if generation != self.generation || self.source.is_none() {
            // Its download is nobody's any more.
            if let Event::SaveFile { temp, .. } = &event {
                std::fs::remove_file(temp).ok();
            }
            return None;
        }
        match event {
            // A late picture of the stopped screencast is not kept.
            Event::Frame(frame) => {
                if self.keeps_picture() {
                    self.frame = Some(frame);
                }
            }
            Event::Cursor(cursor) => self.cursor = cursor,
            Event::Copy(secret) => self.copy(secret.into_inner(), host),
            Event::Copied(clip) => {
                if clip != Clip::default() {
                    self.hand_over.copied(&clip);
                    host.write_clip(clip);
                }
            }
            Event::Attention => return Some(Ui::Attention),
            Event::OpenUrl(url) => {
                if is_web_page(&url, self.kind) {
                    host.open_url(&url);
                }
            }
            Event::PickFiles { id, multiple } => return Some(Ui::PickFiles { id, multiple }),
            Event::SaveFile { name, temp, .. } => return Some(Ui::SaveFile { name, temp }),
            Event::ImeArea(area) => self.ime_area = area,
            Event::Gone(reason) => self.gone(ended_text(reason)),
            Event::Select {
                id,
                options,
                selected,
                rect,
            } => {
                // A list that is replaced was not chosen from.
                self.list_dismiss();
                if self.active() && !options.is_empty() {
                    self.list = Some(List {
                        id,
                        highlighted: selected.min(options.len() - 1),
                        options,
                        rect,
                    });
                } else if let Some(source) = &mut self.source {
                    source.selected(id, None);
                }
            }
        }
        None
    }

    fn copy(&mut self, text: String, host: &mut dyn Host) {
        match host.copy_secret(&text) {
            Protection::Marked => host.clear_marked_later(ClearTimer::new(text_digest(&text))),
            Protection::Unavailable => {
                // Marking is what keeps a password out of clipboard history; without it the copy
                // is still what the user asked for, so it goes out plainly, is cleared once the
                // window next has focus after the time is up, and the page says so once.
                host.write_plain(&text);
                host.clear_plain_when_focused(PlainClear::new(&text));
                if !std::mem::replace(&mut self.said_unmarked, true) {
                    self.notice = Some(Notice::UnmarkedCopy);
                }
            }
        }
    }

    pub fn save_failed(&mut self) {
        self.notice = Some(Notice::SaveFailed);
    }
}

/// What the page says when its surface ended, in the user's language.
fn ended_text(ended: Ended) -> String {
    let key = match ended {
        Ended::Said(text) => return text,
        Ended::Unreachable => "surface.gone_unreachable",
        Ended::Certificate => "surface.gone_certificate",
        Ended::LoadFailed => "surface.gone_load_failed",
        Ended::Crashed => "surface.gone_crashed",
        Ended::Closed => "surface.gone_closed",
        Ended::Stopped => "surface.gone_stopped",
    };
    crate::i18n::tr(key)
}

/// The vault's server may open `https` pages only; the link in a mail may also be `http`.
fn is_web_page(url: &str, kind: Kind) -> bool {
    app_base::open_link::openable_url(url).is_some_and(|url| {
        url.starts_with("https:") || (kind == Kind::Program && url.starts_with("http:"))
    })
}

/// Moves a finished download to the path the user chose; with no path it is deleted: it was made
/// for nobody else. A failed move keeps the download, the only good copy, and leaves an existing
/// file at the path as it was: a copy across file systems goes to a name beside the target first.
pub fn finish_save(temp: &Path, chosen: Option<&Path>) -> std::io::Result<()> {
    let Some(path) = chosen else {
        return match std::fs::remove_file(temp) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        };
    };
    if std::fs::rename(temp, path).is_ok() {
        return Ok(());
    }
    let mut beside = path.as_os_str().to_owned();
    beside.push(format!(".part-{}", std::process::id()));
    let beside = PathBuf::from(beside);
    let copied = std::fs::copy(temp, &beside).and_then(|_| std::fs::rename(&beside, path));
    if copied.is_err() {
        std::fs::remove_file(&beside).ok();
        return copied;
    }
    std::fs::remove_file(temp).ok();
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::time::Duration;

    use ::surface::{Ended, Event, Secret};
    use app_base::secret_clipboard::SECRET_CLIPBOARD_TTL;
    use tokio::sync::mpsc::Sender;

    use super::*;

    #[derive(Debug, Default)]
    struct Seen {
        inputs: Vec<Input>,
        sizes: Vec<Size>,
        picked: Vec<(u64, Vec<PathBuf>)>,
        selected: Vec<(u64, Option<usize>)>,
        starts: usize,
        visible: Vec<bool>,
    }

    struct Recording(Rc<RefCell<Seen>>);

    impl Source for Recording {
        fn resize(&mut self, size: Size) {
            self.0.borrow_mut().sizes.push(size);
        }
        fn send(&mut self, input: Input) {
            self.0.borrow_mut().inputs.push(input);
        }
        fn files_picked(&mut self, id: u64, paths: Vec<PathBuf>) {
            self.0.borrow_mut().picked.push((id, paths));
        }
        fn selected(&mut self, id: u64, index: Option<usize>) {
            self.0.borrow_mut().selected.push((id, index));
        }
        fn set_visible(&mut self, visible: bool) {
            self.0.borrow_mut().visible.push(visible);
        }
    }

    #[derive(Default)]
    struct FakeHost {
        protection: Option<Protection>,
        copied: Vec<String>,
        plain: Vec<String>,
        marked_timers: usize,
        plain_clears: Vec<PlainClear>,
        opened: Vec<String>,
        clips: Vec<Clip>,
    }

    impl Host for FakeHost {
        fn copy_secret(&mut self, text: &str) -> Protection {
            self.copied.push(text.to_owned());
            self.protection.unwrap_or(Protection::Marked)
        }
        fn write_plain(&mut self, text: &str) {
            self.plain.push(text.to_owned());
        }
        fn clear_marked_later(&mut self, _: ClearTimer) {
            self.marked_timers += 1;
        }
        fn clear_plain_when_focused(&mut self, clear: PlainClear) {
            self.plain_clears.push(clear);
        }
        fn open_url(&mut self, url: &str) {
            self.opened.push(url.to_owned());
        }
        fn write_clip(&mut self, clip: Clip) {
            self.clips.push(clip);
        }
    }

    struct Fixture {
        core: Core,
        seen: Rc<RefCell<Seen>>,
        generation: u64,
        _events: Sender<Event>,
    }

    fn fixture() -> Fixture {
        fixture_of(Kind::Web)
    }

    fn fixture_of(kind: Kind) -> Fixture {
        let seen = Rc::new(RefCell::new(Seen::default()));
        let keep: Rc<RefCell<Option<Sender<Event>>>> = Rc::default();
        let start_seen = seen.clone();
        let mut core = Core::new(kind, move || {
            start_seen.borrow_mut().starts += 1;
            let (sender, receiver) = tokio::sync::mpsc::channel(4);
            *keep.borrow_mut() = Some(sender);
            Ok((
                Box::new(Recording(start_seen.clone())) as Box<dyn Source>,
                receiver,
            ))
        });
        let size = Size {
            width: 800,
            height: 600,
            scale: 1.0,
        };
        core.resize(size);
        let (generation, receiver) = core.start_if_idle().expect("starts");
        drop(receiver);
        core.set_shown(true);
        core.set_focused(true, || Some(Clip::default()));
        seen.borrow_mut().inputs.clear();
        let (events, _) = tokio::sync::mpsc::channel(1);
        Fixture {
            core,
            seen,
            generation,
            _events: events,
        }
    }

    fn typed(key: &'static str) -> Press<'static> {
        Press {
            key,
            key_char: Some(key),
            modifiers: Modifiers::default(),
            main: false,
        }
    }

    fn text(text: &str) -> Clip {
        Clip {
            text: Some(text.into()),
            ..Clip::default()
        }
    }

    fn ctrl(key: &'static str) -> Press<'static> {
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

    /// An ordinary clipboard.
    impl<F: FnMut() -> Option<Clip>> Clipboard for F {
        fn is_marked_secret(&self) -> bool {
            false
        }
        fn read(&mut self) -> Option<Clip> {
            self()
        }
        fn is_own_secret(&self, _: &Clip) -> bool {
            false
        }
    }

    /// One that holds a secret and counts how often it was read.
    #[derive(Clone, Default)]
    struct HoldsSecret {
        text: &'static str,
        marked: bool,
        own: bool,
        reads: Rc<std::cell::Cell<usize>>,
    }

    impl Clipboard for HoldsSecret {
        fn is_marked_secret(&self) -> bool {
            self.marked
        }
        fn read(&mut self) -> Option<Clip> {
            self.reads.set(self.reads.get() + 1);
            Some(text(self.text))
        }
        fn is_own_secret(&self, clip: &Clip) -> bool {
            self.own && *clip == text(self.text)
        }
    }

    fn marked_secret() -> HoldsSecret {
        HoldsSecret {
            text: "hunter2",
            marked: true,
            ..HoldsSecret::default()
        }
    }

    fn no_look() -> Option<Clip> {
        panic!("the clipboard must not be read")
    }

    impl Fixture {
        /// What was sent since the last call.
        fn sent(&mut self) -> Vec<Input> {
            std::mem::take(&mut self.seen.borrow_mut().inputs)
        }
        /// The clipboards handed over since the last call.
        fn handed_over(&mut self) -> Vec<Clip> {
            let clip = |input| match input {
                Input::Clipboard(clip) => Some(clip),
                _ => None,
            };
            self.sent().into_iter().filter_map(clip).collect()
        }
        /// The tab loses the keyboard and gets it again.
        fn leave_and_return(&mut self, desktop: impl Clipboard) {
            self.core.set_focused(false, no_look);
            self.core.set_focused(true, desktop);
        }
        /// Presses and releases a paste key while the desktop's clipboard holds `desktop`.
        fn paste(&mut self, desktop: impl Clipboard) {
            assert!(self.core.key_down(&ctrl("v"), false, desktop));
            self.core.key_up("v", Modifiers::default());
        }
        /// Presses and releases the right button in a page that has the window's keyboard, or not.
        fn right_click(&mut self, focused: bool, desktop: impl Clipboard) {
            let none = Modifiers::default();
            self.core.before_right_press(focused, desktop);
            self.core.mouse_down(1., 1., Button::Right, none);
            self.core.mouse_up(1., 1., Button::Right, none);
        }
        fn copies(&mut self, clip: Clip) {
            self.event(Event::Copied(clip), &mut FakeHost::default());
        }
        fn inputs(&self) -> Vec<Input> {
            self.seen.borrow().inputs.clone()
        }
        fn event(&mut self, event: Event, host: &mut FakeHost) -> Option<Ui> {
            self.core.on_event(self.generation, event, host)
        }
    }

    #[test]
    fn teams_shortcuts_stay_with_teams_and_the_rest_go_to_the_page() {
        let mut f = fixture();
        assert!(!f.core.key_down(&typed("1"), true, || None));
        assert_eq!(f.inputs(), []);
        // A modifier tapped alone is nobody's key.
        assert!(!f.core.key_down(&typed("shift"), false, || None));
        assert!(f.core.key_down(&typed("a"), false, || None));
        assert!(!f.inputs().is_empty());
    }

    #[test]
    fn losing_focus_sends_focus_lost() {
        let mut f = fixture();
        f.core.key_down(&typed("a"), false, || None);
        f.seen.borrow_mut().inputs.clear();
        f.core.set_focused(false, || None);
        assert_eq!(f.inputs(), [Input::FocusLost]);
        f.core.set_focused(false, || None);
        assert_eq!(f.inputs(), [Input::FocusLost], "once");
        // Hiding the page while it has focus loses it too.
        f.core.set_focused(true, || None);
        f.seen.borrow_mut().inputs.clear();
        f.core.set_shown(false);
        assert_eq!(f.inputs(), [Input::FocusLost]);
        // Nothing reaches a page that is not shown... keys are not its own any more.
        assert!(!f.core.key_down(&typed("a"), false, || None));
    }

    #[test]
    fn a_gone_surface_says_why_in_the_users_language() {
        let _locale = crate::i18n::locale_test_lock();
        for (ended, key) in [
            (Ended::Unreachable, "surface.gone_unreachable"),
            (Ended::Certificate, "surface.gone_certificate"),
            (Ended::LoadFailed, "surface.gone_load_failed"),
            (Ended::Crashed, "surface.gone_crashed"),
            (Ended::Closed, "surface.gone_closed"),
            (Ended::Stopped, "surface.gone_stopped"),
        ] {
            let mut f = fixture();
            f.event(Event::Gone(ended), &mut FakeHost::default());
            let text = crate::i18n::tr(key);
            assert_ne!(text, key, "{key} has no text");
            assert_eq!(f.core.error(), Some(text.as_str()));
        }
        // In German, German.
        app_base::ui_locale::apply_locale("de");
        let mut f = fixture();
        f.event(Event::Gone(Ended::Unreachable), &mut FakeHost::default());
        let german = f.core.error().map(str::to_owned);
        let in_german = crate::i18n::tr("surface.gone_unreachable");
        app_base::ui_locale::apply_locale("en");
        assert_eq!(german.as_deref(), Some(in_german.as_str()));
        assert_ne!(german, Some(crate::i18n::tr("surface.gone_unreachable")));
    }

    #[test]
    fn a_gone_source_shows_retry_and_restarts() {
        let mut f = fixture();
        let mut host = FakeHost::default();
        f.event(
            Event::Gone(Ended::Said("The browser ended.".into())),
            &mut host,
        );
        assert_eq!(f.core.error(), Some("The browser ended."));
        assert!(!f.core.is_running());
        assert_eq!(f.seen.borrow().starts, 1);
        // Input after the end goes nowhere, and nothing restarts by itself.
        assert!(!f.core.key_down(&typed("a"), false, || None));
        assert!(f.core.start_if_idle().is_none());
        assert_eq!(f.seen.borrow().starts, 1);
        // An event of the dead surface is not this one's.
        assert_eq!(f.event(Event::Cursor(Cursor::Pointer), &mut host), None);
        let (generation, _events) = f.core.retry().expect("restarts");
        assert_eq!(f.seen.borrow().starts, 2);
        assert_eq!(f.core.error(), None);
        assert!(generation > f.generation);
        // The new surface is told the size at once.
        assert_eq!(f.seen.borrow().sizes.len(), 2);
        // The old generation's late events are ignored.
        assert_eq!(
            f.core
                .on_event(f.generation, Event::Cursor(Cursor::Text), &mut host),
            None
        );
        assert_eq!(f.core.cursor(), Cursor::Default);
    }

    #[test]
    fn a_covered_page_sends_no_input() {
        let mut f = fixture();
        f.core.set_covered(Some(Cover::ScreenShare));
        // What is held is let go, then nothing.
        assert_eq!(f.inputs(), [Input::FocusLost]);
        f.core.set_focused(true, || None);
        let mut reads = 0;
        assert!(!f.core.key_down(&typed("a"), false, || {
            reads += 1;
            None
        }));
        let paste = Press {
            key: "v",
            key_char: None,
            modifiers: Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
            main: true,
        };
        assert!(!f.core.key_down(&paste, false, || {
            reads += 1;
            Some(text("secret"))
        }));
        f.core
            .mouse_down(1.0, 1.0, Button::Left, Modifiers::default());
        f.core.mouse_move(2.0, 2.0, true, Modifiers::default());
        f.core.scroll(1.0, 1.0, 0.0, 3.0, Modifiers::default());
        f.core.commit("x");
        assert_eq!(reads, 0);
        assert_eq!(f.inputs(), [Input::FocusLost]);
        assert!(f.core.picture_hidden());
        // "Show anyway" gives it back until the cover changes.
        f.core.show_anyway();
        assert!(!f.core.picture_hidden());
        f.core.set_focused(true, || None);
        assert!(f.core.key_down(&typed("a"), false, || None));
        f.core.set_covered(None);
        f.core.set_covered(Some(Cover::ScreenShare));
        assert!(f.core.picture_hidden());
    }

    #[test]
    fn a_copy_while_the_page_is_hidden_is_still_marked() {
        let mut f = fixture();
        let mut host = FakeHost::default();
        f.core.set_shown(false);
        f.event(Event::Copy(Secret::new("hunter2".into())), &mut host);
        assert_eq!(host.copied, ["hunter2"]);
        assert_eq!(host.marked_timers, 1);
        assert!(host.plain.is_empty());
        assert_eq!(f.core.notice(), None);
    }

    #[test]
    fn an_unmarked_copy_is_cleared_on_the_next_focus_and_said_once() {
        let mut f = fixture();
        let mut host = FakeHost {
            protection: Some(Protection::Unavailable),
            ..FakeHost::default()
        };
        f.event(Event::Copy(Secret::new("hunter2".into())), &mut host);
        assert_eq!(host.plain, ["hunter2"]);
        assert_eq!(host.marked_timers, 0);
        assert_eq!(f.core.notice(), Some(Notice::UnmarkedCopy));
        f.core.dismiss_notice();
        f.event(Event::Copy(Secret::new("second".into())), &mut host);
        assert_eq!(host.plain, ["hunter2", "second"]);
        assert_eq!(f.core.notice(), None, "said once");

        let clear = &host.plain_clears[0];
        let now = Instant::now();
        let later = now + SECRET_CLIPBOARD_TTL + Duration::from_secs(1);
        let held = || Some("hunter2".to_owned());
        let nothing = || panic!("must not clear");
        // Not due yet, and due without focus: wait, and do not even read the clipboard.
        assert_eq!(
            clear.step(now, true, || panic!("no read"), nothing),
            Step::Wait
        );
        assert_eq!(
            clear.step(later, false, || panic!("no read"), nothing),
            Step::Wait
        );
        let mut cleared = false;
        assert_eq!(clear.step(later, true, held, || cleared = true), Step::Done);
        assert!(cleared);
        // The user copied something else meanwhile: it stays.
        assert_eq!(
            clear.step(later, true, || Some("other".into()), nothing),
            Step::Done
        );
    }

    #[test]
    fn a_missing_browser_says_what_to_install() {
        let starts = Rc::new(RefCell::new(0));
        let counted = starts.clone();
        let mut core = Core::new(Kind::Web, move || {
            *counted.borrow_mut() += 1;
            Err("Warden needs Chromium or Google Chrome. Install one and try again.".into())
        });
        assert!(core.start_if_idle().is_none());
        assert_eq!(
            core.error(),
            Some("Warden needs Chromium or Google Chrome. Install one and try again.")
        );
        // Drawing again does not start it again; only the button does.
        assert!(core.start_if_idle().is_none());
        assert_eq!(*starts.borrow(), 1);
        assert!(core.retry().is_none());
        assert_eq!(*starts.borrow(), 2);
        assert!(core.error().is_some());
    }

    #[test]
    fn only_https_addresses_are_opened() {
        let mut f = fixture();
        let mut host = FakeHost::default();
        for url in [
            "http://vault.example/",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "mailto:a@b.c",
            "ms-word:ofe|u|https://x.example/a.docx",
        ] {
            f.event(Event::OpenUrl(url.into()), &mut host);
        }
        assert!(host.opened.is_empty());
        f.event(
            Event::OpenUrl("https://help.example/x?y=1".into()),
            &mut host,
        );
        assert_eq!(host.opened, ["https://help.example/x?y=1"]);
    }

    #[test]
    fn a_link_in_a_program_may_also_be_http_and_nothing_else() {
        let mut f = fixture_of(Kind::Program);
        let mut host = FakeHost::default();
        for url in [
            "http://news.example/a",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "mailto:a@b.c",
            "https://news.example/b",
        ] {
            f.event(Event::OpenUrl(url.into()), &mut host);
        }
        assert_eq!(
            host.opened,
            ["http://news.example/a", "https://news.example/b"]
        );
    }

    #[test]
    fn a_list_is_answered_once_and_a_dismissed_one_says_none() {
        let mut f = fixture();
        let mut host = FakeHost::default();
        let list = |id| Event::Select {
            id,
            options: vec!["a".into(), "b".into(), "c".into()],
            selected: 1,
            rect: [0.0, 0.0, 50.0, 20.0],
        };
        f.event(list(1), &mut host);
        assert_eq!(f.core.list().map(|l| l.highlighted), Some(1));
        // A click on the picture closes it and is not sent on.
        f.core
            .mouse_down(5.0, 5.0, Button::Left, Modifiers::default());
        assert_eq!(f.seen.borrow().selected, [(1, None)]);
        assert_eq!(f.inputs(), []);
        // Keys choose.
        f.event(list(2), &mut host);
        assert!(f.core.key_down(&typed("down"), false, || None));
        assert!(f.core.key_down(&typed("enter"), false, || None));
        assert_eq!(f.seen.borrow().selected, [(1, None), (2, Some(2))]);
        // A second answer is not sent.
        f.core.list_choose(0);
        f.core.list_dismiss();
        assert_eq!(f.seen.borrow().selected.len(), 2);
        // A new list replaces an open one, which counts as dismissed.
        f.event(list(3), &mut host);
        f.event(list(4), &mut host);
        assert_eq!(f.seen.borrow().selected[2], (3, None));
        f.core.list_choose(7);
        assert!(
            f.core.list().is_some(),
            "an index outside the list is no choice"
        );
    }

    #[test]
    fn a_pointer_drag_goes_on_outside_the_page_and_a_wheel_moves_the_other_way() {
        let mut f = fixture();
        f.core.mouse_move(1.0, 1.0, true, Modifiers::default());
        f.core
            .mouse_down(1.0, 1.0, Button::Left, Modifiers::default());
        f.core.mouse_move(900.0, 1.0, false, Modifiers::default());
        f.core
            .mouse_up(900.0, 1.0, Button::Left, Modifiers::default());
        f.core.mouse_move(901.0, 1.0, false, Modifiers::default());
        f.core.scroll(3.0, 4.0, 1.0, 20.0, Modifiers::default());
        let inputs = f.inputs();
        assert!(matches!(inputs[2], Input::Move { x, .. } if x == 900.0));
        assert!(matches!(inputs[4], Input::Leave));
        assert!(matches!(
            inputs[5],
            Input::Scroll { dx, dy, .. } if dx == -1.0 && dy == -20.0
        ));
    }

    #[test]
    fn no_picture_is_kept_while_the_page_is_out_of_sight() {
        let mut f = fixture();
        let mut host = FakeHost::default();
        let frame = || {
            Event::Frame(Frame {
                width: 1,
                height: 1,
                scale: 1.0,
                bgra: vec![0; 4],
            })
        };
        for hide in [
            |core: &mut Core| core.set_shown(false),
            |core: &mut Core| core.set_covered(Some(Cover::ScreenShare)),
        ] {
            f.event(frame(), &mut host);
            hide(&mut f.core);
            assert!(f.core.take_frame().is_none(), "a picture from before");
            // A late picture of the old screencast: the vault may have locked since.
            f.event(frame(), &mut host);
            assert!(
                f.core.take_frame().is_none(),
                "a picture while out of sight"
            );
            f.core.set_shown(true);
            f.core.set_covered(None);
            assert!(f.core.take_frame().is_none());
            f.event(frame(), &mut host);
            assert!(
                f.core.take_frame().is_some(),
                "the restarted screencast's picture"
            );
        }
    }

    #[test]
    fn a_page_out_of_sight_stops_the_pictures_but_keeps_its_surface() {
        let mut f = fixture();
        let visible = |f: &Fixture| f.seen.borrow().visible.clone();
        f.core.set_shown(false);
        assert_eq!(visible(&f), [false]);
        assert!(f.core.is_running(), "a hidden tab keeps its session");
        f.core.set_shown(true);
        assert_eq!(visible(&f), [false, true]);
        f.core.set_covered(Some(Cover::ScreenShare));
        assert_eq!(visible(&f), [false, true, false]);
        f.core.show_anyway();
        assert_eq!(visible(&f), [false, true, false, true]);
        f.core.set_covered(None);
        assert_eq!(
            visible(&f),
            [false, true, false, true],
            "no change, nothing said"
        );
        // A surface started while covered is told at once; one started visible is not told.
        f.core.set_covered(Some(Cover::ScreenShare));
        f.core.stop();
        f.seen.borrow_mut().visible.clear();
        let _started = f.core.retry().expect("restarts");
        assert_eq!(visible(&f), [false]);
        f.core.set_covered(None);
        f.core.stop();
        f.seen.borrow_mut().visible.clear();
        let _started = f.core.retry().expect("restarts");
        assert_eq!(visible(&f), Vec::<bool>::new());
    }

    #[test]
    fn a_shift_click_and_a_shift_wheel_carry_shift() {
        let mut f = fixture();
        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        f.core.mouse_move(1.0, 1.0, true, shift);
        f.core.mouse_down(1.0, 1.0, Button::Left, shift);
        f.core.mouse_up(1.0, 1.0, Button::Left, shift);
        f.core.scroll(1.0, 1.0, 0.0, 3.0, shift);
        let inputs = f.inputs();
        assert_eq!(inputs.len(), 4);
        for input in inputs {
            let modifiers = match input {
                Input::Move { modifiers, .. } => modifiers,
                Input::Button { modifiers, .. } => modifiers,
                Input::Scroll { modifiers, .. } => modifiers,
                other => panic!("{other:?}"),
            };
            assert_eq!(modifiers, shift);
        }
    }

    #[test]
    fn a_download_is_moved_on_confirm_and_deleted_on_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join("download");
        std::fs::write(&temp, b"content").unwrap();
        let target = dir.path().join("kept.txt");
        finish_save(&temp, Some(&target)).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"content");
        assert!(!temp.exists());

        std::fs::write(&temp, b"content").unwrap();
        finish_save(&temp, None).unwrap();
        assert!(!temp.exists());

        std::fs::write(&temp, b"content").unwrap();
        let missing = dir.path().join("no-such-folder").join("x");
        assert!(finish_save(&temp, Some(&missing)).is_err());
        assert!(temp.exists(), "a failed move keeps the only good copy");
    }

    #[test]
    fn a_page_that_is_not_shown_takes_no_input() {
        let mut f = fixture();
        f.core.mouse_move(1.0, 1.0, true, Modifiers::default());
        f.seen.borrow_mut().inputs.clear();
        f.core.set_shown(false);
        // Hiding lets go of focus and pointer before nothing more is sent.
        assert_eq!(f.inputs(), [Input::FocusLost, Input::Leave]);
        f.seen.borrow_mut().inputs.clear();
        f.core.set_focused(true, || None);
        assert!(!f.core.key_down(&typed("a"), false, || None));
        f.core
            .mouse_down(1.0, 1.0, Button::Left, Modifiers::default());
        f.core.mouse_move(2.0, 2.0, true, Modifiers::default());
        f.core.commit("x");
        assert_eq!(f.inputs(), []);
    }

    #[test]
    fn a_stale_save_deletes_its_file_and_a_stale_file_answer_is_dropped() {
        let mut f = fixture();
        let mut host = FakeHost::default();
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join("old-download");
        std::fs::write(&temp, b"x").unwrap();
        let stale = f.generation;
        f.event(Event::Gone(Ended::Closed), &mut host);
        let ui = f.core.on_event(
            stale,
            Event::SaveFile {
                id: 1,
                name: "n".into(),
                temp: temp.clone(),
            },
            &mut host,
        );
        assert_eq!(ui, None);
        assert!(!temp.exists());
        let (generation, _events) = f.core.retry().expect("restarts");
        // The dialog of the first surface answers the second.
        f.core.files_picked(stale, 7, vec!["/a".into()]);
        assert!(f.seen.borrow().picked.is_empty());
        f.core.files_picked(generation, 7, vec!["/a".into()]);
        assert_eq!(f.seen.borrow().picked.len(), 1);
    }

    #[test]
    fn a_failed_copy_keeps_the_download_and_never_touches_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join("download");
        std::fs::write(&temp, b"new").unwrap();
        // A destination that cannot be written: its folder is missing.
        let missing = dir.path().join("none").join("x");
        assert!(finish_save(&temp, Some(&missing)).is_err());
        assert!(temp.exists(), "the only good copy stays");
        // An existing destination survives a failure to replace it.
        let kept = dir.path().join("kept");
        std::fs::write(&kept, b"old").unwrap();
        let gone = dir.path().join("gone");
        assert!(finish_save(&gone, Some(&kept)).is_err());
        assert_eq!(std::fs::read(&kept).unwrap(), b"old");
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            2,
            "no partial file is left"
        );
    }

    #[test]
    fn only_the_newest_copy_keeps_a_timer() {
        let mut slot = NewestTimer::default();
        let now = Instant::now();
        slot.offer(ClearTimer::new(text_digest("first")), now);
        slot.offer(
            ClearTimer::new(text_digest("second")),
            now + Duration::from_secs(5),
        );
        assert!(slot.take_due(now + Duration::from_secs(10)).is_none());
        assert_eq!(
            slot.wait(now + Duration::from_secs(10)),
            Some(SECRET_CLIPBOARD_TTL - Duration::from_secs(5))
        );
        let due = slot
            .take_due(now + Duration::from_secs(5) + SECRET_CLIPBOARD_TTL)
            .expect("due");
        assert!(due.should_clear(Some("second")));
        assert!(!due.should_clear(Some("first")));
        assert!(slot.wait(now).is_none());
    }

    // ---- a desktop program -----------------------------------------------------------------

    #[test]
    fn the_clipboard_goes_ahead_when_the_page_gets_the_keyboard() {
        let mut f = fixture_of(Kind::Program);
        f.core.set_focused(false, no_look);
        f.sent();
        f.core.set_focused(true, || Some(text("x")));
        assert_eq!(f.sent(), [Input::Focused, Input::Clipboard(text("x"))]);
        // Every layout says it again; it is news only once.
        f.core.set_focused(true, no_look);
        assert_eq!(f.sent(), []);
        // The program forgot it with the keyboard, so the same one goes again.
        f.leave_and_return(|| Some(text("x")));
        assert_eq!(
            f.sent(),
            [
                Input::FocusLost,
                Input::Focused,
                Input::Clipboard(text("x"))
            ]
        );
    }

    #[test]
    fn a_secret_waits_for_a_paste_and_is_not_read_before_it() {
        let mut f = fixture_of(Kind::Program);
        let secret = marked_secret();
        f.leave_and_return(secret.clone());
        assert_eq!(f.handed_over(), []);
        assert_eq!(secret.reads.get(), 0, "an owner may give it only once");
        f.paste(secret.clone());
        assert_eq!(f.handed_over(), [text("hunter2")]);
        // Away and back: from the menu this time.
        f.leave_and_return(secret.clone());
        assert_eq!(f.handed_over(), []);
        f.right_click(true, secret.clone());
        f.right_click(true, secret);
        assert_eq!(f.handed_over(), [text("hunter2")]);
        // Cleared meanwhile: the menu pastes nothing any more.
        f.right_click(true, || Some(Clip::default()));
        assert_eq!(f.handed_over(), [Clip::default()]);
        // What Teams copied without a mark is known once it is read.
        let own = HoldsSecret {
            text: "hunter2",
            own: true,
            ..HoldsSecret::default()
        };
        f.leave_and_return(own.clone());
        assert_eq!(f.handed_over(), []);
        f.paste(own);
        assert_eq!(f.handed_over(), [text("hunter2")]);
    }

    #[test]
    fn a_right_press_that_brings_the_keyboard_brings_the_clipboard_first() {
        let secret = marked_secret();
        let press = |down| Input::Button {
            x: 1.,
            y: 1.,
            button: Button::Right,
            down,
            modifiers: Modifiers::default(),
        };
        let given = [Input::Focused, Input::Clipboard(text("hunter2"))];
        let mut f = fixture_of(Kind::Program);
        f.core.set_focused(false, no_look);
        f.sent();
        f.right_click(true, secret.clone());
        f.core.set_focused(true, no_look);
        let sent = f.sent();
        assert_eq!(sent[..2], given);
        assert_eq!(sent[2..], [press(true), press(false)]);
        // The window comes to the front only after the press.
        f.core.set_focused(false, no_look);
        f.sent();
        f.right_click(false, no_look);
        assert_eq!(f.sent(), [press(true), press(false)]);
        f.core.set_focused(true, secret.clone());
        assert_eq!(f.sent(), given);
        // That was for this press only.
        f.leave_and_return(secret.clone());
        assert_eq!(f.handed_over(), []);
        f.core.set_focused(false, no_look);
        f.right_click(false, no_look);
        f.core
            .mouse_down(1., 1., Button::Left, Modifiers::default());
        f.core.set_focused(true, secret);
        assert_eq!(f.handed_over(), []);
    }

    #[test]
    fn a_right_press_does_not_wait_for_an_owner_that_said_nothing() {
        let mut f = fixture_of(Kind::Program);
        f.leave_and_return(|| None);
        f.right_click(true, no_look);
        assert_eq!(f.handed_over(), []);
        // A web page pastes with its keys only.
        let mut f = fixture_of(Kind::Web);
        f.right_click(true, no_look);
        assert_eq!(f.handed_over(), []);
    }

    #[test]
    fn a_program_that_starts_under_the_keyboard_is_told_so() {
        let fail = Rc::new(RefCell::new(true));
        let seen = Rc::new(RefCell::new(Seen::default()));
        let (start_fail, start_seen) = (fail.clone(), seen.clone());
        let mut core = Core::new(Kind::Program, move || {
            if *start_fail.borrow() {
                return Err("not there".into());
            }
            let (_, receiver) = tokio::sync::mpsc::channel(1);
            Ok((
                Box::new(Recording(start_seen.clone())) as Box<dyn Source>,
                receiver,
            ))
        });
        let told = [Input::Focused, Input::Clipboard(text("x"))];
        let clipboard = || Some(text("x"));
        // The page has the window's focus, and nothing runs yet.
        assert!(core.start_if_idle().is_none());
        core.set_focused(true, no_look);
        *fail.borrow_mut() = false;
        let _events = core.retry().expect("starts");
        core.set_focused(true, clipboard);
        assert_eq!(seen.borrow().inputs, told);
        // Another start of it.
        core.stop();
        seen.borrow_mut().inputs.clear();
        let _events = core.retry().expect("starts");
        core.set_focused(true, clipboard);
        assert_eq!(seen.borrow().inputs, told);
        // Back from out of sight; a layout meanwhile gives it nothing.
        type Change = fn(&mut Core);
        let ways: [(Change, Change); 2] = [
            (|core| core.set_shown(false), |core| core.set_shown(true)),
            (
                |core| core.set_covered(Some(Cover::ScreenShare)),
                |core| core.show_anyway(),
            ),
        ];
        for (hide, back) in ways {
            hide(&mut core);
            core.set_focused(true, no_look);
            seen.borrow_mut().inputs.clear();
            back(&mut core);
            core.set_focused(true, clipboard);
            assert_eq!(seen.borrow().inputs, told);
        }
    }

    #[test]
    fn a_paste_key_refreshes_the_clipboard_and_then_goes_as_a_key() {
        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        let ctrl_only = ctrl("v").modifiers;
        let ctrl_shift = Modifiers {
            shift: true,
            ..ctrl_only
        };
        for (key, modifiers, main, name) in [
            ("v", ctrl_only, true, "v"),
            ("v", ctrl_shift, true, "v"),
            ("insert", shift, false, "Insert"),
        ] {
            let mut f = fixture_of(Kind::Program);
            let press = Press {
                key,
                key_char: None,
                modifiers,
                main,
            };
            assert!(f.core.key_down(&press, false, || Some(text("x"))));
            let down = Input::Key {
                name: name.into(),
                modifiers,
                down: true,
            };
            assert_eq!(f.sent(), [Input::Clipboard(text("x")), down.clone()]);
            // Held, it repeats, but the clipboard is looked at once for each press.
            assert!(f.core.key_down(&press, false, no_look));
            assert_eq!(f.sent(), [down]);
        }
        // No other key looks at it.
        let mut f = fixture_of(Kind::Program);
        assert!(f.core.key_down(&typed("a"), false, no_look));
        assert!(f.core.key_down(&ctrl("c"), false, no_look));
    }

    #[test]
    fn what_was_handed_over_before_is_not_sent_again() {
        let mut f = fixture_of(Kind::Program);
        f.leave_and_return(|| Some(text("x")));
        assert_eq!(f.handed_over(), [text("x")]);
        f.paste(|| Some(text("x")));
        assert_eq!(f.handed_over(), []);
        f.paste(|| Some(text("y")));
        assert_eq!(f.handed_over(), [text("y")]);
        // A password manager cleared it: what was handed over goes too.
        f.paste(|| Some(Clip::default()));
        assert_eq!(f.handed_over(), [Clip::default()]);
        f.paste(|| Some(Clip::default()));
        assert_eq!(f.handed_over(), []);
        // The program has nothing of an earlier stay that an empty clipboard could replace.
        f.leave_and_return(|| Some(Clip::default()));
        assert_eq!(f.handed_over(), []);
    }

    #[test]
    fn a_copy_of_the_program_is_not_replaced_by_what_the_desktop_held_before_it() {
        let mut f = fixture_of(Kind::Program);
        let copied = Clip {
            text: Some("mine\r\n".into()),
            html: Some("<b>mine</b>".into()),
            png: None,
        };
        f.leave_and_return(|| Some(text("before")));
        f.sent();
        f.copies(copied.clone());
        // Not there yet: the desktop still shows what it had, or an older copy of the program.
        f.paste(|| Some(text("before")));
        f.copies(text("second"));
        f.paste(|| Some(copied.clone()));
        f.paste(|| Some(text("before")));
        assert_eq!(f.handed_over(), []);
        // The copy comes back, with less in it, now and after a while elsewhere.
        f.copies(copied);
        f.paste(|| Some(text("mine\n")));
        f.leave_and_return(|| Some(text("mine\n")));
        // Emptied meanwhile: the program still has its copy.
        f.leave_and_return(|| Some(Clip::default()));
        assert_eq!(f.handed_over(), []);
        // A copy made without the keyboard, which the desktop may have refused.
        f.leave_and_return(|| Some(text("elsewhere")));
        f.sent();
        f.core.set_focused(false, no_look);
        f.copies(text("late"));
        f.core.set_focused(true, || Some(text("elsewhere")));
        assert_eq!(f.handed_over(), []);
    }

    #[test]
    fn a_new_copy_elsewhere_replaces_it() {
        let mut f = fixture_of(Kind::Program);
        f.leave_and_return(|| Some(text("before")));
        f.copies(text("mine"));
        f.sent();
        f.leave_and_return(|| Some(text("elsewhere")));
        assert_eq!(f.handed_over(), [text("elsewhere")]);
        // It is the desktop's from now on, like any other.
        f.leave_and_return(|| Some(text("elsewhere")));
        assert_eq!(f.handed_over(), [text("elsewhere")]);
        // The same text as before the program's copy, copied again: that is new too.
        f.copies(text("mine"));
        f.paste(|| Some(text("mine")));
        f.paste(|| Some(text("elsewhere")));
        assert_eq!(f.handed_over(), [text("elsewhere")]);
        f.copies(text("mine"));
        f.leave_and_return(|| Some(text("elsewhere")));
        assert_eq!(f.handed_over(), [text("elsewhere")]);
        // The same text with a form the program's copy did not have.
        f.copies(text("mine"));
        let rich = Clip {
            html: Some("<b>mine</b>".into()),
            ..text("mine")
        };
        f.paste(|| Some(rich.clone()));
        assert_eq!(f.handed_over(), [rich]);
    }

    #[test]
    fn an_owner_that_does_not_answer_is_asked_again_only_on_a_paste_key() {
        let mut f = fixture_of(Kind::Program);
        f.leave_and_return(|| None);
        assert_eq!(f.sent(), [Input::FocusLost, Input::Focused]);
        f.leave_and_return(no_look);
        assert_eq!(f.sent(), [Input::FocusLost, Input::Focused]);
        // Still silent: the key goes all the same.
        let mut looks = 0;
        f.paste(|| {
            looks += 1;
            None
        });
        assert_eq!(looks, 1);
        assert!(matches!(&f.sent()[..], [Input::Key { down: true, .. }, _]));
        f.leave_and_return(no_look);
        f.paste(|| Some(text("x")));
        assert_eq!(f.handed_over(), [text("x")]);
        // It answered, so it is asked with the keyboard again.
        f.leave_and_return(|| Some(text("y")));
        assert_eq!(f.handed_over(), [text("y")]);
        // After a copy of the program this app is the owner, not the silent one.
        f.leave_and_return(|| None);
        f.copies(text("mine"));
        f.sent();
        f.leave_and_return(|| Some(text("z")));
        assert_eq!(f.handed_over(), [text("z")]);
    }

    #[test]
    fn an_ordinary_copy_is_neither_marked_nor_cleared() {
        let mut f = fixture_of(Kind::Program);
        let mut host = FakeHost::default();
        let clip = Clip {
            text: Some("a".into()),
            html: Some("<b>a</b>".into()),
            png: Some(vec![1]),
        };
        f.event(Event::Copied(clip.clone()), &mut host);
        // An empty copy takes nothing away from the desktop.
        f.event(Event::Copied(Clip::default()), &mut host);
        assert_eq!(host.clips, [clip]);
        assert!(host.copied.is_empty() && host.plain.is_empty());
        assert_eq!(host.marked_timers, 0);
        assert!(host.plain_clears.is_empty());
        assert_eq!(f.core.notice(), None);
    }

    #[test]
    fn alt_alone_reaches_the_program() {
        let mut f = fixture_of(Kind::Program);
        let alt = Modifiers {
            alt: true,
            ..Modifiers::default()
        };
        f.core.modifiers_changed(alt);
        f.core.modifiers_changed(alt);
        f.core.modifiers_changed(Modifiers::default());
        let tapped = [
            Input::Modifiers(alt),
            Input::Modifiers(Modifiers::default()),
        ];
        assert_eq!(f.sent(), tapped);
        // Alt+Tab: the program lets go of it with the keyboard, and hears nothing without it.
        f.core.modifiers_changed(alt);
        f.core.set_focused(false, no_look);
        f.sent();
        f.core.modifiers_changed(Modifiers::default());
        f.core.modifiers_changed(alt);
        assert_eq!(f.sent(), []);
        f.core.set_focused(true, || None);
        f.sent();
        f.core.modifiers_changed(alt);
        assert_eq!(f.sent(), tapped[..1]);
    }

    fn picture(value: u8) -> Frame {
        Frame {
            width: 1,
            height: 1,
            scale: 1.0,
            bgra: vec![value; 4],
        }
    }

    #[test]
    fn the_last_picture_stays_until_a_new_one_after_hiding() {
        let mut f = fixture_of(Kind::Program);
        let mut host = FakeHost::default();
        for hide in [
            |core: &mut Core| core.set_shown(false),
            |core: &mut Core| core.set_covered(Some(Cover::ScreenShare)),
        ] {
            f.event(Event::Frame(picture(1)), &mut host);
            assert_eq!(f.core.take_frame(), Some(picture(1)));
            hide(&mut f.core);
            assert!(f.core.keeps_picture());
            // The last one drawn arrives late: it is the newest there is.
            f.event(Event::Frame(picture(2)), &mut host);
            f.core.set_shown(true);
            f.core.set_covered(None);
            assert!(f.core.keeps_picture());
            assert_eq!(f.core.take_frame(), Some(picture(2)));
        }
        // Its end takes it away.
        f.event(Event::Gone(Ended::Stopped), &mut host);
        assert!(!f.core.keeps_picture());
    }

    #[test]
    fn files_dropped_on_the_page_arrive_at_the_pointer() {
        let mut f = fixture_of(Kind::Program);
        let paths = vec![PathBuf::from("/a.pdf"), PathBuf::from("/b.pdf")];
        let drop = Input::Drop {
            x: 3.0,
            y: 4.0,
            paths: paths.clone(),
        };
        f.core.files_dropped(3.0, 4.0, paths.clone());
        assert_eq!(f.sent(), [drop]);
        f.core.set_covered(Some(Cover::ScreenShare));
        f.sent();
        f.core.files_dropped(3.0, 4.0, paths);
        assert_eq!(f.sent(), []);
    }

    #[test]
    fn attention_is_passed_on_and_draws_nothing() {
        let mut f = fixture_of(Kind::Program);
        let mut host = FakeHost::default();
        // Also from a tab nobody sees: that is where it matters.
        f.core.set_shown(false);
        f.sent();
        assert_eq!(f.event(Event::Attention, &mut host), Some(Ui::Attention));
        assert!(f.core.take_frame().is_none());
        assert_eq!(f.sent(), []);
        assert_eq!(f.core.notice(), None);
    }

    #[test]
    fn a_program_takes_text_whenever_it_is_active() {
        let mut f = fixture_of(Kind::Program);
        assert!(f.core.accepts_text());
        f.core.commit("é");
        assert_eq!(f.sent(), [Input::Text("é".into())]);
        // The window of an input method belongs around the last click.
        assert_eq!(f.core.ime_area(), None);
        f.core
            .mouse_down(30.0, 40.0, Button::Left, Modifiers::default());
        let [x, y, _, height] = f.core.ime_area().expect("an area");
        assert_eq!(x, 30.0);
        assert!(y < 40.0 && y + height > 40.0, "{y} {height}");
        f.core.set_covered(Some(Cover::ScreenShare));
        assert!(!f.core.accepts_text());
    }

    #[test]
    fn the_web_page_behaves_as_before() {
        let mut f = fixture();
        let mut host = FakeHost::default();
        // Focus says nothing and reads nothing.
        f.leave_and_return(no_look);
        assert_eq!(f.sent(), [Input::FocusLost]);
        f.core.modifiers_changed(Modifiers {
            alt: true,
            ..Modifiers::default()
        });
        f.core.files_dropped(1.0, 1.0, vec!["/a".into()]);
        assert_eq!(f.sent(), []);
        // A paste is text without a key, each time it is asked for.
        for _ in 0..2 {
            assert!(f.core.key_down(&ctrl("v"), false, || Some(text("x"))));
            assert_eq!(f.sent(), [Input::Paste("x".into())]);
        }
        let picture_only = Clip {
            png: Some(vec![1]),
            ..Clip::default()
        };
        assert!(
            f.core
                .key_down(&ctrl("v"), false, || Some(picture_only.clone()))
        );
        assert_eq!(f.sent(), []);
        // Copies are marked and cleared.
        f.event(Event::Copy(Secret::new("hunter2".into())), &mut host);
        assert_eq!(host.copied, ["hunter2"]);
        assert_eq!(host.marked_timers, 1);
        assert!(host.clips.is_empty());
        // Text only where its caret is, not where the click was.
        f.core
            .mouse_down(30.0, 40.0, Button::Left, Modifiers::default());
        assert!(!f.core.accepts_text());
        // The picture goes with the page.
        f.event(Event::Frame(picture(1)), &mut host);
        assert!(f.core.keeps_picture());
        f.core.set_shown(false);
        assert!(!f.core.keeps_picture());
        assert_eq!(f.core.take_frame(), None);
    }
}
