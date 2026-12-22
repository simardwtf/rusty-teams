//! What the page decides, without GPUI: when input reaches the surface, what a copy does to the
//! clipboard, what a native list needs. The page only draws this and feeds it the window's events.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ::surface::{Button, Cursor, Ended, Event, Frame, Input, Modifiers, Size};
use app_base::secret_clipboard::{ClearTimer, Protection, SECRET_CLIPBOARD_TTL, text_digest};
use tokio::sync::mpsc::Receiver;

use super::keys::{Keyboard, Press};
use super::{Cover, Source};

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
    PickFiles { id: u64, multiple: bool },
    SaveFile { name: String, temp: PathBuf },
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
    start: Box<dyn Fn() -> Result<Started, String>>,
    source: Option<Box<dyn Source>>,
    error: Option<String>,
    generation: u64,
    size: Option<Size>,
    /// The scale the running surface draws at: that of the size it started with. A surface
    /// keeps it while it runs, whatever the window's scale does.
    frame_scale: Option<f32>,
    shown: bool,
    cover: Option<Cover>,
    anyway: bool,
    /// What the running surface was last told of [`Core::in_sight`]; it starts in sight.
    told_in_sight: bool,
    focused: bool,
    keyboard: Keyboard,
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
    pub fn new(start: impl Fn() -> Result<Started, String> + 'static) -> Core {
        Core {
            start: Box::new(start),
            source: None,
            error: None,
            generation: 0,
            size: None,
            frame_scale: None,
            shown: true,
            cover: None,
            anyway: false,
            told_in_sight: true,
            focused: false,
            keyboard: Keyboard::default(),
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
                self.frame_scale = self.size.map(|size| size.scale);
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
        self.frame_scale = None;
    }

    fn reset_state(&mut self) {
        self.keyboard.reset();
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
        // A surface that started before it had a size takes its scale from the first one.
        if self.source.is_some() && self.frame_scale.is_none() {
            self.frame_scale = Some(size.scale);
        }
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
            self.set_focused(false);
            self.pointer_gone();
        }
        self.shown = shown;
        self.sync_in_sight();
    }

    pub fn is_shown(&self) -> bool {
        self.shown
    }

    pub fn set_covered(&mut self, cover: Option<Cover>) {
        if self.cover == cover {
            return;
        }
        self.cover = cover;
        self.anyway = false;
        if self.picture_hidden() {
            // Whatever is held is let go before nothing more is sent.
            self.set_focused(false);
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
        self.shown && !self.picture_hidden()
    }

    /// Tells the surface when it goes out of sight or comes back, so a tab nobody sees costs
    /// no pictures; its session goes on.
    fn sync_in_sight(&mut self) {
        let in_sight = self.in_sight();
        // A picture from before must not be shown when the page is back: the vault may have
        // locked meanwhile. The restarted screencast sends the current one.
        if !in_sight {
            self.frame = None;
        }
        if let Some(source) = &mut self.source
            && in_sight != self.told_in_sight
        {
            self.told_in_sight = in_sight;
            source.set_visible(in_sight);
        }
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

    /// The scale the surface's pictures are drawn at: a picture covers its pixel size over this
    /// in the page's own pixels, its CSS area.
    pub fn frame_scale(&self) -> f32 {
        self.frame_scale.filter(|scale| *scale > 0.0).unwrap_or(1.0)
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

    pub fn set_focused(&mut self, focused: bool) {
        if self.focused == focused {
            return;
        }
        self.focused = focused;
        if !focused {
            self.keyboard.reset();
            self.buttons.clear();
            // Sent directly: this is what lets the surface release what it holds.
            if let Some(source) = &mut self.source {
                source.send(Input::FocusLost);
            }
        }
    }

    /// Takes a key press for the surface; false leaves it to Teams. `teams_owns` says the key is a
    /// Teams shortcut.
    pub fn key_down(
        &mut self,
        press: &Press<'_>,
        teams_owns: bool,
        clipboard: impl FnOnce() -> Option<String>,
    ) -> bool {
        if !self.active() || !self.focused || teams_owns || Keyboard::is_modifier(press.key) {
            return false;
        }
        if self.list.is_some() {
            self.list_key(press.key);
            return true;
        }
        let inputs = self.keyboard.key_down(press, clipboard);
        self.send_all(inputs);
        true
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

    /// Whether the surface wants the input method: only while a text caret is on it.
    pub fn accepts_text(&self) -> bool {
        self.active() && self.ime_area.is_some()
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
                if self.in_sight() {
                    self.frame = Some(frame);
                }
            }
            Event::Cursor(cursor) => self.cursor = cursor,
            Event::Copy(secret) => self.copy(secret.into_inner(), host),
            Event::OpenUrl(url) => {
                if is_https(&url) {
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
        Ended::NotStarted(text) => return text,
        Ended::Unreachable => "surface.gone_unreachable",
        Ended::Certificate => "surface.gone_certificate",
        Ended::LoadFailed => "surface.gone_load_failed",
        Ended::Crashed => "surface.gone_crashed",
        Ended::Closed => "surface.gone_closed",
        Ended::Stopped => "surface.gone_stopped",
    };
    crate::i18n::tr(key)
}

fn is_https(url: &str) -> bool {
    app_base::open_link::openable_url(url).is_some_and(|url| url.starts_with("https:"))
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
    }

    struct Fixture {
        core: Core,
        seen: Rc<RefCell<Seen>>,
        generation: u64,
        _events: Sender<Event>,
    }

    fn fixture() -> Fixture {
        let seen = Rc::new(RefCell::new(Seen::default()));
        let keep: Rc<RefCell<Option<Sender<Event>>>> = Rc::default();
        let start_seen = seen.clone();
        let mut core = Core::new(move || {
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
        core.set_focused(true);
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

    impl Fixture {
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
        f.core.set_focused(false);
        assert_eq!(f.inputs(), [Input::FocusLost]);
        f.core.set_focused(false);
        assert_eq!(f.inputs(), [Input::FocusLost], "once");
        // Hiding the page while it has focus loses it too.
        f.core.set_focused(true);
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
            Event::Gone(Ended::NotStarted("The browser ended.".into())),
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
        f.core.set_focused(true);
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
            Some("secret".into())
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
        f.core.set_focused(true);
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
        let mut core = Core::new(move || {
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
    fn pictures_keep_the_scale_the_surface_started_with_until_it_restarts() {
        let mut f = fixture();
        assert_eq!(f.core.frame_scale(), 1.0);
        // The window moves to a screen of scale 2; the browser keeps drawing at scale 1.
        f.core.resize(Size {
            width: 1600,
            height: 1200,
            scale: 2.0,
        });
        assert_eq!(f.core.frame_scale(), 1.0);
        f.core.stop();
        // A new start draws at the scale of its first size.
        let _started = f.core.retry().expect("restarts");
        assert_eq!(f.core.frame_scale(), 2.0);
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
        f.core.set_focused(true);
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
}
