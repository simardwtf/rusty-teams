//! The GPUI side of the surface page: draws the newest picture, takes the window's mouse, keys and
//! input method, and carries the surface's requests (files, downloads, copies) out to the desktop.

use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ::surface::{
    Button as SurfaceButton, Clip, Cursor, Event, Modifiers as SurfaceModifiers, Size,
};
use app_base::clip;
use app_base::secret_clipboard::{
    ClearOutcome, ClearTimer, Protection, clear_secret_if_unchanged, copy_secret, forget_copied,
    is_copied_secret, remember_copied,
};
use app_ui_kit::render::hooks::open_link;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use image::{Frame, RgbaImage};
use tokio::sync::mpsc::Receiver;

use super::core::{
    Clipboard, Core, Host, NewestTimer, Notice, PlainClear, Started, Step, Ui, finish_save,
};
use super::keys::Press;
use super::{Cover, Kind};
use crate::i18n::tr;
use crate::theme;
use crate::views::app_hooks::UserInputHandle;

/// The text and button that replace the picture while it is covered.
pub const COVERED_TAG: &str = "surface/covered";
const CORNER_RADIUS: f32 = 10.;
/// GPUI reports three lines for one notch of a wheel.
const SCROLL_LINE: f32 = 20.;
const LIST_MAX_HEIGHT: f32 = 300.;
const LIST_MIN_WIDTH: f32 = 160.;
const CLEAR_POLL: Duration = Duration::from_secs(1);

struct Shown {
    image: Arc<RenderImage>,
    width: u32,
    height: u32,
    /// The scale the surface drew it at.
    scale: f32,
}

/// What the page tells whoever shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfacePageEvent {
    /// The program behind the page asks to be looked at.
    Attention,
}

impl EventEmitter<SurfacePageEvent> for SurfacePage {}

pub struct SurfacePage {
    core: Core,
    focus: FocusHandle,
    image: Option<Shown>,
    /// The page's corner in the window.
    origin: Point<Pixels>,
    ime_moved: bool,
    /// Ends with the page, and so does the surface behind it.
    pump: Option<Task<()>>,
    _keys: Subscription,
    /// The window the page is drawn in, and what tells of its focus and its visibility.
    window: Option<(AnyWindowHandle, [Subscription; 2])>,
}

impl SurfacePage {
    /// `start` runs when the page is first laid out and again when the user asks to try again.
    pub fn new(
        kind: Kind,
        start: impl Fn() -> Result<Started, String> + 'static,
        cx: &mut Context<Self>,
    ) -> Self {
        // Before Teams' key bindings, which would otherwise take Ctrl+N, Ctrl+K and the like.
        let this = cx.weak_entity();
        let keys = cx.intercept_keystrokes(move |event, window, cx| {
            let taken = this.update(cx, |page, cx| page.key_down(event, window, cx));
            if taken.unwrap_or(false) {
                cx.stop_propagation();
            }
        });
        // The last picture goes with the page.
        cx.on_release(|page, cx| {
            if let Some(shown) = page.image.take() {
                cx.drop_image(shown.image, None);
            }
        })
        .detach();
        SurfacePage {
            core: Core::new(kind, start),
            focus: cx.focus_handle(),
            image: None,
            origin: Point::default(),
            ime_moved: false,
            pump: None,
            _keys: keys,
            window: None,
        }
    }

    /// Whether the page is on screen. A page that is not keeps its surface and its copies work,
    /// but it takes no input and draws no pictures.
    pub fn set_shown(&mut self, shown: bool, cx: &mut Context<Self>) {
        if self.core.is_shown() != shown {
            self.core.set_shown(shown);
            self.sync_image(cx);
            cx.notify();
        }
    }

    pub fn set_covered(&mut self, cover: Option<Cover>, cx: &mut Context<Self>) {
        if self.core.cover() != cover {
            self.core.set_covered(cover);
            self.sync_image(cx);
            cx.notify();
        }
    }

    #[cfg(test)]
    pub fn is_shown(&self) -> bool {
        self.core.is_shown()
    }

    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    fn begin(&mut self, started: Option<(u64, Receiver<Event>)>, cx: &mut Context<Self>) {
        if let Some((generation, events)) = started {
            self.pump = Some(Self::pump(generation, events, cx));
        }
    }

    /// Carries the surface's events into the page: the newest picture of a burst, and every
    /// other event in order.
    fn pump(generation: u64, mut events: Receiver<Event>, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                let Some(first) = events.recv().await else {
                    let reason = tr("surface.ended");
                    this.update(cx, |page, cx| {
                        page.core.on_closed(generation, reason);
                        page.after_event(cx);
                    })
                    .ok();
                    break;
                };
                let mut batch = vec![first];
                while let Ok(event) = events.try_recv() {
                    batch.push(event);
                }
                let last_frame = batch.iter().rposition(|e| matches!(e, Event::Frame(_)));
                let batch: Vec<Event> = batch
                    .into_iter()
                    .enumerate()
                    .filter(|(index, event)| {
                        !matches!(event, Event::Frame(_)) || Some(*index) == last_frame
                    })
                    .map(|(_, event)| event)
                    .collect();
                let gone = this
                    .update(cx, |page, cx| page.on_events(generation, batch, cx))
                    .is_err();
                if gone {
                    break;
                }
            }
        })
    }

    fn on_events(&mut self, generation: u64, events: Vec<Event>, cx: &mut Context<Self>) {
        let nothing_to_draw = events
            .iter()
            .all(|event| matches!(event, Event::Attention | Event::Copied(_)));
        for event in events {
            let ui = self
                .core
                .on_event(generation, event, &mut SystemHost { cx: &mut *cx });
            match ui {
                Some(Ui::PickFiles { id, multiple }) => {
                    self.pick_files(generation, id, multiple, cx)
                }
                Some(Ui::SaveFile { name, temp }) => self.save_file(&name, temp, cx),
                Some(Ui::Attention) => cx.emit(SurfacePageEvent::Attention),
                None => {}
            }
        }
        if !nothing_to_draw {
            self.after_event(cx);
        }
    }

    fn after_event(&mut self, cx: &mut Context<Self>) {
        self.ime_moved = true;
        self.sync_image(cx);
        cx.notify();
    }

    /// Takes the newest picture while the page is in sight, and drops what nothing shows: out of
    /// sight a web page's last picture goes too, so a stale one (the vault may have locked) never
    /// comes back.
    fn sync_image(&mut self, cx: &mut Context<Self>) {
        if self.core.in_sight()
            && let Some(frame) = self.core.take_frame()
        {
            let (width, height) = (frame.width, frame.height);
            let scale = if frame.scale > 0. { frame.scale } else { 1. };
            match RgbaImage::from_raw(width, height, frame.bgra) {
                Some(pixels) => {
                    let shown = Shown {
                        image: Arc::new(RenderImage::new(vec![Frame::new(pixels)])),
                        width,
                        height,
                        scale,
                    };
                    if let Some(previous) = self.image.replace(shown) {
                        drop_later(previous.image, cx);
                    }
                }
                None => log::warn!("a {width}x{height} surface picture of the wrong length"),
            }
        }
        if !self.core.keeps_picture()
            && let Some(previous) = self.image.take()
        {
            drop_later(previous.image, cx);
        }
    }

    fn pick_files(&mut self, generation: u64, id: u64, multiple: bool, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            let paths = match receiver.await {
                Ok(Ok(paths)) => paths.unwrap_or_default(),
                Ok(Err(error)) => {
                    log::warn!("the file prompt failed: {error}");
                    Vec::new()
                }
                Err(_) => Vec::new(),
            };
            this.update(cx, |page, _| page.core.files_picked(generation, id, paths))
                .ok();
        })
        .detach();
    }

    fn save_file(&mut self, name: &str, temp: PathBuf, cx: &mut Context<Self>) {
        // The name is the server's; only its last part is offered.
        let suggested = std::path::Path::new(name)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("download")
            .to_owned();
        let folder = directories::UserDirs::new()
            .and_then(|dirs| dirs.download_dir().map(std::path::Path::to_path_buf))
            .unwrap_or_else(std::env::temp_dir);
        let receiver = cx.prompt_for_new_path(&folder, Some(&suggested));
        cx.spawn(async move |this, cx| {
            let (chosen, asked) = match receiver.await {
                Ok(Ok(chosen)) => (chosen, true),
                Ok(Err(error)) => {
                    log::warn!("the save prompt failed: {error}");
                    (None, false)
                }
                Err(_) => (None, true),
            };
            // Moved to the chosen path, or deleted when nothing was chosen; a failed move keeps it.
            let moved = cx
                .background_executor()
                .spawn(async move { finish_save(&temp, chosen.as_deref()) })
                .await;
            if moved.is_err() || !asked {
                this.update(cx, |page, cx| {
                    page.core.save_failed();
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    /// Follows the window the page is drawn in. A minimised window draws nothing, so what happens
    /// to it does not wait for the next layout.
    fn follow_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let handle = window.window_handle();
        if self.window.as_ref().is_some_and(|(at, _)| *at == handle) {
            return;
        }
        let focus = cx.observe_window_activation(window, |page, window, _| {
            // The keyboard comes back with the next layout.
            if !window.is_window_active() {
                page.core.let_go();
            }
        });
        let visibility = cx.observe_window_visibility(window, |page, visibility, _, cx| {
            page.window_visible(visibility.is_visible(), cx);
        });
        self.window = Some((handle, [focus, visibility]));
        self.window_visible(window.visibility().is_visible(), cx);
    }

    fn window_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.core.set_window_visible(visible) {
            self.sync_image(cx);
            cx.notify();
        }
    }

    /// The page was laid out: starts the surface the first time and tells it size and focus.
    fn laid_out(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        self.follow_window(window, cx);
        let scale = window.scale_factor();
        let edge = |at: Pixels| (f32::from(at) * scale).round();
        let (left, top) = (edge(bounds.left()), edge(bounds.top()));
        let (width, height) = (
            (edge(bounds.right()) - left).max(0.) as u32,
            (edge(bounds.bottom()) - top).max(0.) as u32,
        );
        self.origin = point(px(left / scale), px(top / scale));
        if width == 0 || height == 0 || !self.core.is_shown() {
            return;
        }
        self.core.resize(Size {
            width,
            height,
            scale,
        });
        let started = self.core.start_if_idle();
        let started_now = started.is_some();
        self.begin(started, cx);
        if self.core.error().is_some() && started_now {
            cx.notify();
        }
        if self.core.error().is_some() {
            // The page finds this out while it is drawn.
            let this = cx.entity();
            cx.defer(move |cx| this.update(cx, |_, cx| cx.notify()));
        }
        let focused = self.focus.is_focused(window) && window.is_window_active();
        let kind = self.core.kind();
        self.core.set_focused(focused, Desktop { kind, cx });
    }

    /// Takes a key press for the surface. False leaves it to Teams.
    fn key_down(&mut self, event: &KeystrokeEvent, window: &Window, cx: &mut App) -> bool {
        if !self.focus.is_focused(window) {
            return false;
        }
        let keystroke = &event.keystroke;
        let teams = stays_with_teams(event, cx);
        let press = Press {
            key: &keystroke.key,
            key_char: keystroke.key_char.as_deref(),
            modifiers: modifiers(&keystroke.modifiers),
            main: keystroke.modifiers.secondary(),
        };
        let kind = self.core.kind();
        let taken = self.core.key_down(&press, teams, Desktop { kind, cx });
        if taken && let Some(input) = cx.try_global::<UserInputHandle>() {
            input.0.touch();
        }
        taken
    }

    fn position(&self, at: Point<Pixels>) -> (f32, f32) {
        let at = at - self.origin;
        (f32::from(at.x), f32::from(at.y))
    }

    /// Where the newest picture is drawn: over the CSS area it was drawn for, its pixel size over
    /// the surface's own scale. When the window's scale changed since, the picture is softer or
    /// sharper, but it covers the area the pointer positions refer to.
    fn picture_bounds(&self) -> Option<Bounds<Pixels>> {
        let shown = self.image.as_ref()?;
        Some(Bounds::new(
            self.origin,
            size(
                px(shown.width as f32 / shown.scale),
                px(shown.height as f32 / shown.scale),
            ),
        ))
    }

    /// The newest picture and where it is drawn.
    fn picture(&self) -> Option<(Arc<RenderImage>, Bounds<Pixels>)> {
        Some((self.image.as_ref()?.image.clone(), self.picture_bounds()?))
    }

    fn paint(this: &Entity<Self>, hitbox: &Hitbox, window: &mut Window, cx: &mut App) {
        let bounds = hitbox.bounds;
        let (image, origin, cursor, focus, ime_moved) = this.update(cx, |page, cx| {
            page.laid_out(bounds, window, cx);
            (
                page.picture(),
                page.origin,
                cursor_style(page.core.cursor()),
                page.focus.clone(),
                std::mem::take(&mut page.ime_moved),
            )
        });
        if let Some((image, picture)) = image {
            // At its own size, also while the surface still draws for the size before a resize.
            let area = Bounds::new(origin, bounds.size);
            let painted = window.paint_image(
                area,
                picture,
                Corners::all(px(CORNER_RADIUS)),
                image,
                0,
                false,
            );
            if let Err(error) = painted {
                log::warn!("the surface picture was not painted: {error}");
            }
        }
        window.set_cursor_style(cursor, hitbox);
        window.handle_input(&focus, ElementInputHandler::new(bounds, this.clone()), cx);
        if ime_moved {
            window.invalidate_character_coordinates();
        }
        Self::listen_to_mouse(this, hitbox, focus, window);
    }

    fn listen_to_mouse(
        this: &Entity<Self>,
        hitbox: &Hitbox,
        focus: FocusHandle,
        window: &mut Window,
    ) {
        window.on_mouse_event({
            let (this, hitbox) = (this.clone(), hitbox.clone());
            move |event: &MouseDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble && hitbox.is_hovered(window) {
                    window.focus(&focus, cx);
                    // The shell around the page takes the focus otherwise.
                    window.prevent_default();
                    this.update(cx, |page, cx| {
                        if let Some(button) = mouse_button(event.button) {
                            let (x, y) = page.position(event.position);
                            if button == SurfaceButton::Right {
                                let kind = page.core.kind();
                                let active = window.is_window_active();
                                page.core.before_right_press(active, Desktop { kind, cx });
                            }
                            page.core
                                .mouse_down(x, y, button, modifiers(&event.modifiers));
                            // A program's input method follows the click.
                            page.ime_moved |= page.core.kind() == Kind::Program;
                            cx.notify();
                        }
                    });
                }
            }
        });
        window.on_mouse_event({
            let this = this.clone();
            move |event: &MouseUpEvent, phase, _, cx| {
                if phase == DispatchPhase::Bubble {
                    this.update(cx, |page, _| {
                        if let Some(button) = mouse_button(event.button) {
                            let (x, y) = page.position(event.position);
                            page.core
                                .mouse_up(x, y, button, modifiers(&event.modifiers));
                        }
                    });
                }
            }
        });
        window.on_mouse_event({
            let (this, hitbox) = (this.clone(), hitbox.clone());
            move |event: &MouseMoveEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble {
                    let hovered = hitbox.is_hovered(window);
                    this.update(cx, |page, _| {
                        let (x, y) = page.position(event.position);
                        page.core
                            .mouse_move(x, y, hovered, modifiers(&event.modifiers));
                    });
                }
            }
        });
        window.on_mouse_event({
            let this = this.clone();
            move |_: &MouseExitEvent, phase, _, cx| {
                if phase == DispatchPhase::Bubble {
                    this.update(cx, |page, _| page.core.pointer_gone());
                }
            }
        });
        window.on_mouse_event({
            let (this, hitbox) = (this.clone(), hitbox.clone());
            move |event: &ScrollWheelEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble && hitbox.should_handle_scroll(window) {
                    this.update(cx, |page, _| {
                        let delta = event.delta.pixel_delta(px(SCROLL_LINE));
                        let (x, y) = page.position(event.position);
                        page.core.scroll(
                            x,
                            y,
                            f32::from(delta.x),
                            f32::from(delta.y),
                            modifiers(&event.modifiers),
                        );
                    });
                }
            }
        });
    }

    fn stopped_view(&self, reason: String, cx: &mut Context<Self>) -> Div {
        v_flex()
            .absolute()
            .inset_0()
            .items_center()
            .justify_center()
            .gap(px(12.))
            .child(div().text_size(px(16.)).child(tr("surface.stopped")))
            .child(
                div()
                    .px_4()
                    .text_size(px(13.))
                    .text_color(theme::text_muted())
                    .child(reason),
            )
            .child(
                Button::new("surface-retry")
                    .primary()
                    .label(tr("surface.retry"))
                    .on_click(cx.listener(|page, _, window, cx| {
                        let started = page.core.retry();
                        page.begin(started, cx);
                        window.focus(&page.focus, cx);
                        cx.notify();
                    })),
            )
    }

    fn covered_view(&self, cx: &mut Context<Self>) -> Div {
        v_flex()
            .debug_selector(|| COVERED_TAG.into())
            .absolute()
            .inset_0()
            .items_center()
            .justify_center()
            .gap(px(12.))
            .child(div().text_size(px(14.)).child(tr("surface.covered")))
            .child(
                Button::new("surface-show-anyway")
                    .label(tr("surface.show_anyway"))
                    .on_click(cx.listener(|page, _, window, cx| {
                        page.core.show_anyway();
                        window.focus(&page.focus, cx);
                        cx.notify();
                    })),
            )
    }

    fn list_view(&self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let list = self.core.list()?;
        let [x, y, width, height] = list.rect;
        let rows = list.options.iter().enumerate().map(|(index, label)| {
            div()
                .id(("surface-option", index))
                .px_3()
                .py_1()
                .text_size(px(13.))
                .cursor_pointer()
                .when(index == list.highlighted, |row| {
                    row.bg(theme::popup_hover())
                })
                .hover(|row| row.bg(theme::popup_hover()))
                .child(label.clone())
                .on_click(cx.listener(move |page, _, window, cx| {
                    page.core.list_choose(index);
                    window.focus(&page.focus, cx);
                    cx.notify();
                }))
        });
        Some(
            v_flex()
                .id("surface-list")
                .absolute()
                .left(px(x))
                .top(px(y + height))
                .min_w(px(width.max(LIST_MIN_WIDTH)))
                .max_h(px(LIST_MAX_HEIGHT))
                .overflow_y_scroll()
                .py_1()
                .rounded(px(6.))
                .shadow_md()
                .bg(theme::popup())
                .text_color(theme::text())
                // The page below is not under the pointer while the list is.
                .occlude()
                .children(rows),
        )
    }

    fn notice_view(&self, notice: Notice, cx: &mut Context<Self>) -> Div {
        let text = match notice {
            Notice::UnmarkedCopy => tr("surface.unmarked_copy"),
            Notice::SaveFailed => tr("surface.save_failed"),
        };
        h_flex()
            .absolute()
            .left_0()
            .right_0()
            .bottom_0()
            .m_2()
            .p_2()
            .gap_2()
            // Clicks on the bar are the bar's, not the page's below it.
            .occlude()
            .items_center()
            .rounded(px(6.))
            .bg(theme::surface_raised())
            .shadow_md()
            .text_size(px(12.))
            .child(div().flex_1().child(text))
            .child(
                Button::new("surface-notice-dismiss")
                    .label(tr("surface.dismiss"))
                    .on_click(cx.listener(|page, _, _, cx| {
                        page.core.dismiss_notice();
                        cx.notify();
                    })),
            )
    }
}

impl Focusable for SurfacePage {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for SurfacePage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let stopped = self
            .core
            .error()
            .map(str::to_owned)
            .map(|reason| self.stopped_view(reason, cx));
        let covered =
            (stopped.is_none() && self.core.picture_hidden()).then(|| self.covered_view(cx));
        let drawn = stopped.is_none() && !self.core.picture_hidden();
        let list = if drawn { self.list_view(cx) } else { None };
        let notice = self
            .core
            .notice()
            .map(|notice| self.notice_view(notice, cx));
        div()
            .id("surface-page")
            .key_context("SurfacePage")
            .track_focus(&self.focus)
            .on_key_up(cx.listener(|page, event: &KeyUpEvent, _, _| {
                page.core
                    .key_up(&event.keystroke.key, modifiers(&event.keystroke.modifiers));
            }))
            .on_modifiers_changed(cx.listener(|page, event: &ModifiersChangedEvent, _, _| {
                page.core.modifiers_changed(modifiers(&event.modifiers));
            }))
            .when(self.core.kind() == Kind::Program, |page| {
                page.on_drop(cx.listener(|page, dropped: &ExternalPaths, window, cx| {
                    let (x, y) = page.position(window.mouse_position());
                    page.core.files_dropped(x, y, dropped.paths().to_vec());
                    // The user goes on where the files went, as after a click.
                    window.focus(&page.focus, cx);
                    cx.notify();
                }))
            })
            .relative()
            .size_full()
            .rounded(px(CORNER_RADIUS))
            .bg(theme::surface())
            .when(drawn, |page| {
                page.child(
                    canvas(
                        |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
                        move |_, hitbox, window, cx| Self::paint(&this, &hitbox, window, cx),
                    )
                    .size_full(),
                )
            })
            .children(covered)
            .children(stopped)
            .children(list)
            .children(notice)
    }
}

/// Text the platform inserts without a key press of its own: input methods and dead keys.
impl EntityInputHandler for SurfacePage {
    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        None
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let end = self.core.marked().map_or(0, utf16_len);
        Some(UTF16Selection {
            range: end..end,
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.core.marked().map(|text| 0..utf16_len(text))
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.core.unmark();
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        self.core.commit(text);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        self.core.preedit(text);
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let [x, y, width, height] = self.core.ime_area()?;
        Some(Bounds::new(
            self.origin + point(px(x), px(y)),
            size(px(width), px(height)),
        ))
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }

    fn accepts_text_input(&self, _: &mut Window, _: &mut Context<Self>) -> bool {
        self.core.accepts_text()
    }
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn modifiers(modifiers: &Modifiers) -> SurfaceModifiers {
    SurfaceModifiers {
        shift: modifiers.shift,
        ctrl: modifiers.control,
        alt: modifiers.alt,
        meta: modifiers.platform,
    }
}

fn mouse_button(button: MouseButton) -> Option<SurfaceButton> {
    match button {
        MouseButton::Left => Some(SurfaceButton::Left),
        MouseButton::Right => Some(SurfaceButton::Right),
        MouseButton::Middle => Some(SurfaceButton::Middle),
        MouseButton::Navigate(_) => None,
    }
}

fn cursor_style(cursor: Cursor) -> CursorStyle {
    match cursor {
        // GPUI cannot hide the pointer over one element.
        Cursor::Default | Cursor::None => CursorStyle::Arrow,
        Cursor::Pointer => CursorStyle::PointingHand,
        Cursor::Text => CursorStyle::IBeam,
        Cursor::Crosshair => CursorStyle::Crosshair,
        Cursor::Grab => CursorStyle::OpenHand,
        Cursor::Grabbing => CursorStyle::ClosedHand,
        Cursor::ResizeColumn | Cursor::ResizeHorizontal => CursorStyle::ResizeLeftRight,
        Cursor::ResizeRow | Cursor::ResizeVertical => CursorStyle::ResizeUpDown,
        Cursor::ResizeNwse => CursorStyle::ResizeUpLeftDownRight,
        Cursor::ResizeNesw => CursorStyle::ResizeUpRightDownLeft,
        Cursor::NotAllowed => CursorStyle::OperationNotAllowed,
    }
}

/// The desktop's clipboard for this kind of surface.
struct Desktop<'a> {
    kind: Kind,
    cx: &'a mut App,
}

impl Clipboard for Desktop<'_> {
    fn is_marked_secret(&self) -> bool {
        clip::is_marked_secret(self.cx)
    }

    /// A paste into a web page is text, and reading more would only cost time.
    fn read(&mut self) -> Option<Clip> {
        match self.kind {
            Kind::Web => Some(Clip {
                text: self.cx.read_from_clipboard().and_then(|item| item.text()),
                ..Clip::default()
            }),
            Kind::Program => clip::read(self.cx),
        }
    }

    fn is_own_secret(&self, clip: &Clip) -> bool {
        clip.text.as_deref().is_some_and(is_copied_secret)
    }
}

/// Quit and the shortcuts that switch Teams' own pages, on whatever keys the layout has them.
fn stays_with_teams(event: &KeystrokeEvent, cx: &App) -> bool {
    if !event.keystroke.modifiers.modified() {
        return false;
    }
    let keymap = cx.key_bindings();
    let (bindings, _) = keymap
        .borrow()
        .bindings_for_input(std::slice::from_ref(&event.keystroke), &event.context_stack);
    bindings
        .first()
        .is_some_and(|binding| teams_owns_action(binding.action().name()))
}

/// The rail's items (`teams::Open…`, a new one included), OMP and quit. Chat search and the like
/// belong to the page that has the focus.
fn teams_owns_action(name: &str) -> bool {
    let rail = name.starts_with("teams::Open")
        && name != <crate::views::shortcuts::OpenChatFilter as Action>::name_for_type();
    // Quit is a menu action on macOS only.
    #[cfg(target_os = "macos")]
    let quit = name == <crate::app_menu::QuitApp as Action>::name_for_type();
    #[cfg(not(target_os = "macos"))]
    let quit = false;
    rail || quit || name == <crate::omp::OpenOmp as Action>::name_for_type()
}

/// Frees a picture once the current update is over: inside a window update the window is not
/// among the windows `drop_image` visits.
fn drop_later(image: Arc<RenderImage>, cx: &mut App) {
    cx.defer(move |cx| cx.drop_image(image, None));
}

/// The one thread that clears a copied secret. It keeps only the newest copy's timer, lives as
/// long as the app and does not depend on any page. Each clipboard read or clear runs on a
/// helper thread the worker does not wait for, so one that hangs cannot stop later clears.
fn marked_clear_worker() -> std::sync::mpsc::Sender<ClearTimer> {
    static WORKER: std::sync::Mutex<Option<std::sync::mpsc::Sender<ClearTimer>>> =
        std::sync::Mutex::new(None);
    let mut slot = WORKER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(sender) = slot.as_ref() {
        return sender.clone();
    }
    let (sender, offers) = std::sync::mpsc::channel::<ClearTimer>();
    let spawned = std::thread::Builder::new()
        .name("surface-clipboard-clear".into())
        .spawn(move || {
            let mut newest = NewestTimer::default();
            loop {
                let offer = match newest.wait(Instant::now()) {
                    None => offers.recv().map_err(|_| false),
                    Some(wait) => offers.recv_timeout(wait).map_err(|error| {
                        matches!(error, std::sync::mpsc::RecvTimeoutError::Timeout)
                    }),
                };
                match offer {
                    Ok(timer) => newest.offer(timer, Instant::now()),
                    Err(true) => {
                        if let Some(timer) = newest.take_due(Instant::now()) {
                            let helper = std::thread::Builder::new()
                                .name("surface-clipboard-clear-once".into())
                                .spawn(move || {
                                    if clear_secret_if_unchanged(&timer)
                                        == ClearOutcome::Unavailable
                                    {
                                        log::warn!(
                                            "a copied secret could not be cleared from the clipboard"
                                        );
                                    }
                                });
                            if let Err(error) = helper {
                                log::warn!("the clipboard clearing helper did not start: {error}");
                            }
                        }
                    }
                    Err(false) => break,
                }
            }
        });
    match spawned {
        Ok(_) => {
            // Only a worker that runs is kept; otherwise the next copy tries again.
            *slot = Some(sender.clone());
        }
        Err(error) => log::warn!("the clipboard clearing thread did not start: {error}"),
    }
    sender
}

/// The desktop behind the page.
struct SystemHost<'a> {
    cx: &'a mut App,
}

impl Host for SystemHost<'_> {
    fn copy_secret(&mut self, text: &str) -> Protection {
        // No test may reach the desktop's clipboard; GPUI's is a stand-in there.
        if self.cx.is_test() {
            return Protection::Unavailable;
        }
        copy_secret(text)
    }

    fn write_plain(&mut self, text: &str) {
        remember_copied(text);
        self.cx
            .write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
    }

    fn clear_marked_later(&mut self, timer: ClearTimer) {
        if marked_clear_worker().send(timer).is_err() {
            log::warn!("a copied secret will not be cleared: no clearing thread");
        }
    }

    fn clear_plain_when_focused(&mut self, clear: PlainClear) {
        // Tied to the app, not to the page.
        self.cx
            .spawn(async move |cx| {
                loop {
                    cx.background_executor().timer(CLEAR_POLL).await;
                    let step = cx.update(|cx| {
                        let focused = cx.active_window().is_some();
                        clear.step(
                            Instant::now(),
                            focused,
                            || cx.read_from_clipboard().and_then(|item| item.text()),
                            || cx.write_to_clipboard(ClipboardItem::new_string(String::new())),
                        )
                    });
                    if step == Step::Done {
                        forget_copied(clear.timer());
                        break;
                    }
                }
            })
            .detach();
    }

    fn open_url(&mut self, url: &str) {
        open_link(url, self.cx);
    }

    fn write_clip(&mut self, clip: Clip) {
        clip::write(clip, self.cx);
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ::surface::Event;
    use gpui_kit::{Action as _, TestAppContext};

    use super::{SurfacePage, teams_owns_action};
    use crate::surface::Kind;

    #[test]
    fn rail_shortcuts_quit_and_omp_stay_with_teams_but_chat_ones_do_not() {
        use crate::views::shortcuts::{
            FindInChat, OpenActivity, OpenAgents, OpenCalendar, OpenCallsTab, OpenChannelsTab,
            OpenChatFilter, OpenChatsTab, OpenMailCraft, OpenSaved,
        };
        let name = |name: &'static str| teams_owns_action(name);
        assert!(name(OpenActivity::name_for_type()));
        assert!(name(OpenChatsTab::name_for_type()));
        assert!(name(OpenChannelsTab::name_for_type()));
        assert!(name(OpenSaved::name_for_type()));
        assert!(name(OpenCalendar::name_for_type()));
        assert!(name(OpenCallsTab::name_for_type()));
        assert!(name(OpenAgents::name_for_type()));
        assert!(name(OpenMailCraft::name_for_type()));
        assert!(name(crate::omp::OpenOmp::name_for_type()));
        #[cfg(target_os = "macos")]
        assert!(name(crate::app_menu::QuitApp::name_for_type()));
        assert!(!name(OpenChatFilter::name_for_type()));
        assert!(!name(FindInChat::name_for_type()));
    }

    #[derive(Default)]
    struct Seen {
        starts: usize,
        sizes: Vec<::surface::Size>,
        inputs: Vec<::surface::Input>,
        visible: Vec<bool>,
        sender: Option<tokio::sync::mpsc::Sender<Event>>,
    }

    struct Recording(std::rc::Rc<std::cell::RefCell<Seen>>);

    impl crate::surface::Source for Recording {
        fn resize(&mut self, size: ::surface::Size) {
            self.0.borrow_mut().sizes.push(size);
        }
        fn send(&mut self, input: ::surface::Input) {
            self.0.borrow_mut().inputs.push(input);
        }
        fn files_picked(&mut self, _: u64, _: Vec<PathBuf>) {}
        fn selected(&mut self, _: u64, _: Option<usize>) {}
        fn set_visible(&mut self, visible: bool) {
            self.0.borrow_mut().visible.push(visible);
        }
    }

    #[gpui_kit::test]
    fn a_page_starts_when_drawn_shows_the_newest_picture_and_ends_with_a_retry(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Seen::default()));
        let shared = seen.clone();
        let (page, cx) = cx.add_window_view(|_, cx| {
            SurfacePage::new(
                Kind::Web,
                move || {
                    let (sender, receiver) = tokio::sync::mpsc::channel(8);
                    let mut seen = shared.borrow_mut();
                    seen.starts += 1;
                    seen.sender = Some(sender);
                    drop(seen);
                    Ok((
                        Box::new(Recording(shared.clone())) as Box<dyn crate::surface::Source>,
                        receiver,
                    ))
                },
                cx,
            )
        });
        cx.run_until_parked();
        assert_eq!(seen.borrow().starts, 1);
        assert!(
            !seen.borrow().sizes.is_empty(),
            "the surface is told its size"
        );

        let frame = |value: u8| {
            Event::Frame(::surface::Frame {
                width: 2,
                height: 2,
                scale: 1.,
                bgra: vec![value; 16],
            })
        };
        let sender = seen.borrow().sender.clone().unwrap();
        sender.try_send(frame(1)).unwrap();
        sender.try_send(frame(2)).unwrap();
        cx.run_until_parked();
        page.read_with(cx, |page, _| assert!(page.image.is_some()));

        sender
            .try_send(Event::Gone(::surface::Ended::Crashed))
            .unwrap();
        cx.run_until_parked();
        page.read_with(cx, |page, _| {
            assert_eq!(
                page.core.error(),
                Some(crate::i18n::tr("surface.gone_crashed").as_str())
            );
            assert!(page.image.is_none(), "the last picture is dropped");
        });
        page.update(cx, |page, cx| {
            let started = page.core.retry();
            page.begin(started, cx);
        });
        cx.run_until_parked();
        assert_eq!(seen.borrow().starts, 2);
    }

    #[gpui_kit::test]
    fn a_click_on_the_notice_never_reaches_the_page(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Seen::default()));
        let shared = seen.clone();
        let (page, cx) = cx.add_window_view(|_, cx| {
            SurfacePage::new(
                Kind::Web,
                move || {
                    let (sender, receiver) = tokio::sync::mpsc::channel(8);
                    shared.borrow_mut().sender = Some(sender);
                    Ok((
                        Box::new(Recording(shared.clone())) as Box<dyn crate::surface::Source>,
                        receiver,
                    ))
                },
                cx,
            )
        });
        cx.run_until_parked();
        page.update(cx, |page, cx| {
            page.core.save_failed();
            cx.notify();
        });
        cx.run_until_parked();
        let view = cx.update(|window, _| window.viewport_size());
        let on_notice = gpui_kit::point(view.width / 2., view.height - gpui_kit::px(24.));
        seen.borrow_mut().inputs.clear();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_mouse_move(on_notice, None, gpui_kit::Modifiers::none());
        cx.simulate_click(on_notice, gpui_kit::Modifiers::none());
        assert!(
            !seen
                .borrow()
                .inputs
                .iter()
                .any(|input| matches!(input, ::surface::Input::Button { .. })),
            "{:?}",
            seen.borrow().inputs
        );
        // The same click above the bar does reach it.
        seen.borrow_mut().inputs.clear();
        let above = gpui_kit::point(view.width / 2., view.height / 2.);
        cx.simulate_mouse_move(above, None, gpui_kit::Modifiers::none());
        cx.simulate_click(above, gpui_kit::Modifiers::none());
        assert!(
            seen.borrow()
                .inputs
                .iter()
                .any(|input| matches!(input, ::surface::Input::Button { .. })),
            "{:?} view {view:?}",
            seen.borrow().inputs
        );
    }

    /// A page in a test window whose surface records what it is sent.
    fn recorded_page(
        cx: &mut TestAppContext,
    ) -> (
        std::rc::Rc<std::cell::RefCell<Seen>>,
        gpui_kit::Entity<SurfacePage>,
        &mut gpui_kit::VisualTestContext,
    ) {
        recorded_page_of(Kind::Web, cx)
    }

    fn recorded_page_of(
        kind: Kind,
        cx: &mut TestAppContext,
    ) -> (
        std::rc::Rc<std::cell::RefCell<Seen>>,
        gpui_kit::Entity<SurfacePage>,
        &mut gpui_kit::VisualTestContext,
    ) {
        cx.update(gpui_kit::init);
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Seen::default()));
        let shared = seen.clone();
        let (page, cx) = cx.add_window_view(|_, cx| {
            SurfacePage::new(
                kind,
                move || {
                    let (sender, receiver) = tokio::sync::mpsc::channel(8);
                    shared.borrow_mut().sender = Some(sender);
                    Ok((
                        Box::new(Recording(shared.clone())) as Box<dyn crate::surface::Source>,
                        receiver,
                    ))
                },
                cx,
            )
        });
        cx.run_until_parked();
        (seen, page, cx)
    }

    #[gpui_kit::test]
    fn a_shift_click_reaches_the_surface_with_shift(cx: &mut TestAppContext) {
        let (seen, _page, cx) = recorded_page(cx);
        let view = cx.update(|window, _| window.viewport_size());
        let middle = gpui_kit::point(view.width / 2., view.height / 2.);
        seen.borrow_mut().inputs.clear();
        cx.simulate_mouse_move(middle, None, gpui_kit::Modifiers::shift());
        cx.simulate_click(middle, gpui_kit::Modifiers::shift());
        let inputs = seen.borrow().inputs.clone();
        let buttons: Vec<_> = inputs
            .iter()
            .filter_map(|input| match input {
                ::surface::Input::Button { modifiers, .. } => Some(*modifiers),
                _ => None,
            })
            .collect();
        assert_eq!(buttons.len(), 2, "{inputs:?}");
        assert!(
            buttons.iter().all(|modifiers| modifiers.shift),
            "{buttons:?}"
        );
    }

    #[gpui_kit::test]
    fn a_picture_keeps_its_css_size_when_the_window_scale_changes(cx: &mut TestAppContext) {
        let (seen, page, cx) = recorded_page(cx);
        let started = *seen.borrow().sizes.first().expect("a size");
        // A picture as the surface draws it: its CSS area at the scale it started with.
        let sender = seen.borrow().sender.clone().unwrap();
        let frame = |size: ::surface::Size| {
            Event::Frame(::surface::Frame {
                width: size.width,
                height: size.height,
                scale: size.scale,
                bgra: vec![0; size.width as usize * size.height as usize * 4],
            })
        };
        sender.try_send(frame(started)).unwrap();
        cx.run_until_parked();
        let css = |size: ::surface::Size| {
            (
                size.width as f32 / size.scale,
                size.height as f32 / size.scale,
            )
        };
        let drawn = |page: &SurfacePage| {
            let bounds = page.picture_bounds().expect("a picture");
            (f32::from(bounds.size.width), f32::from(bounds.size.height))
        };
        assert_eq!(page.read_with(cx, |page, _| drawn(page)), css(started));
        // The window moves to a screen of another scale; the surface keeps its own.
        cx.simulate_scale_factor_change(started.scale * 2.);
        cx.run_until_parked();
        let now = *seen.borrow().sizes.last().unwrap();
        assert_eq!(now.scale, started.scale * 2., "the surface is told");
        sender.try_send(frame(started)).unwrap();
        cx.run_until_parked();
        assert_eq!(page.read_with(cx, |page, _| drawn(page)), css(started));
        assert_eq!(css(now), css(started), "the same CSS area");
    }

    #[gpui_kit::test]
    fn a_page_out_of_sight_drops_its_picture_and_takes_no_late_one(cx: &mut TestAppContext) {
        let (seen, page, cx) = recorded_page(cx);
        let sender = seen.borrow().sender.clone().unwrap();
        let frame = || {
            Event::Frame(::surface::Frame {
                width: 2,
                height: 2,
                scale: 1.,
                bgra: vec![0; 16],
            })
        };
        let hides: [fn(&mut SurfacePage, &mut gpui_kit::Context<SurfacePage>); 2] = [
            |page, cx| page.set_shown(false, cx),
            |page, cx| page.set_covered(Some(crate::surface::Cover::ScreenShare), cx),
        ];
        for hide in hides {
            sender.try_send(frame()).unwrap();
            cx.run_until_parked();
            page.read_with(cx, |page, _| assert!(page.image.is_some()));
            page.update(cx, hide);
            cx.run_until_parked();
            page.read_with(cx, |page, _| {
                assert!(page.image.is_none(), "a stale picture")
            });
            // A late picture of the old screencast does not come back with the page.
            sender.try_send(frame()).unwrap();
            cx.run_until_parked();
            page.update(cx, |page, cx| {
                page.set_covered(None, cx);
                page.set_shown(true, cx);
            });
            cx.run_until_parked();
            page.read_with(cx, |page, _| {
                assert!(page.image.is_none(), "a late picture")
            });
        }
    }

    fn click_into(cx: &mut gpui_kit::VisualTestContext) {
        cx.update(|window, _| window.activate_window());
        let view = cx.update(|window, _| window.viewport_size());
        let middle = gpui_kit::point(view.width / 2., view.height / 2.);
        cx.simulate_click(middle, gpui_kit::Modifiers::none());
        cx.run_until_parked();
    }

    /// A minimised window is drawn no more, so the page cannot find out there.
    #[gpui_kit::test]
    fn a_minimised_window_takes_a_program_out_of_sight_like_another_tab(cx: &mut TestAppContext) {
        use ::surface::Input;
        use gpui_kit::WindowVisibility::{Hidden, Visible};
        let (seen, page, cx) = recorded_page_of(Kind::Program, cx);
        click_into(cx);
        let sent = || std::mem::take(&mut seen.borrow_mut().inputs);
        let told = || std::mem::take(&mut seen.borrow_mut().visible);
        assert!(sent().contains(&Input::Focused));
        cx.simulate_visibility_change(Hidden);
        assert_eq!(told(), [false]);
        assert!(sent().contains(&Input::FocusLost));
        cx.simulate_visibility_change(Visible);
        cx.run_until_parked();
        assert_eq!(told(), [true]);
        assert!(sent().contains(&Input::Focused), "the window has it still");
        // In another tab it stays out of sight, whatever the window does.
        page.update(cx, |page, cx| page.set_shown(false, cx));
        cx.simulate_visibility_change(Hidden);
        cx.simulate_visibility_change(Visible);
        cx.run_until_parked();
        assert_eq!(told(), [false]);
        // The window comes back in another tab, and only then the page.
        cx.simulate_visibility_change(Hidden);
        page.update(cx, |page, cx| page.set_shown(true, cx));
        assert!(told().is_empty());
        cx.simulate_visibility_change(Visible);
        assert_eq!(told(), [true]);
    }

    #[gpui_kit::test]
    fn a_window_that_is_not_in_front_takes_the_keyboard_at_once(cx: &mut TestAppContext) {
        use ::surface::Input;
        use gpui_kit::AppContext as _;
        let (seen, _page, cx) = recorded_page_of(Kind::Program, cx);
        click_into(cx);
        seen.borrow_mut().inputs.clear();
        let shared = seen.clone();
        let before_drawing = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let found = before_drawing.clone();
        let watch = cx.update(|window, cx| {
            cx.new(|cx| {
                cx.observe_window_activation(window, move |_, _, _| {
                    found.replace(shared.borrow().inputs.clone());
                })
            })
        });
        cx.deactivate_window();
        assert_eq!(*before_drawing.borrow(), [Input::FocusLost]);
        drop(watch);
    }

    /// Out of sight a web page loses its picture, which a user coming back would see.
    #[gpui_kit::test]
    fn a_minimised_window_changes_nothing_for_a_web_page(cx: &mut TestAppContext) {
        use gpui_kit::WindowVisibility::{Hidden, Visible};
        let (seen, page, cx) = recorded_page(cx);
        let frame = Event::Frame(::surface::Frame {
            width: 2,
            height: 2,
            scale: 1.,
            bgra: vec![0; 16],
        });
        let sender = seen.borrow().sender.clone().unwrap();
        sender.try_send(frame).unwrap();
        cx.run_until_parked();
        cx.simulate_visibility_change(Hidden);
        cx.simulate_visibility_change(Visible);
        assert!(seen.borrow().visible.is_empty());
        page.read_with(cx, |page, _| assert!(page.image.is_some()));
    }

    #[gpui_kit::test]
    fn a_program_gets_keyboard_clipboard_modifiers_and_keys_from_the_window(
        cx: &mut TestAppContext,
    ) {
        use ::surface::{Clip, Input, Modifiers};
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("x".into()));
        let (seen, _page, cx) = recorded_page_of(Kind::Program, cx);
        click_into(cx);
        let text = |text: &str| {
            Input::Clipboard(Clip {
                text: Some(text.into()),
                ..Clip::default()
            })
        };
        let sent = || std::mem::take(&mut seen.borrow_mut().inputs);
        let inputs = sent();
        assert!(
            inputs
                .windows(2)
                .any(|pair| pair == [Input::Focused, text("x")]),
            "{inputs:?}"
        );

        cx.simulate_modifiers_change(gpui_kit::Modifiers::alt());
        cx.simulate_modifiers_change(gpui_kit::Modifiers::none());
        let alt = Modifiers {
            alt: true,
            ..Modifiers::default()
        };
        assert_eq!(
            sent(),
            [
                Input::Modifiers(alt),
                Input::Modifiers(Modifiers::default())
            ]
        );

        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("y".into()));
        cx.simulate_keystrokes("ctrl-v");
        let inputs = sent();
        let at = inputs.iter().position(|input| *input == text("y"));
        let at = at.expect("the new clipboard");
        assert!(
            matches!(&inputs[at + 1], Input::Key { name, down: true, .. } if name == "v"),
            "{inputs:?}"
        );
    }

    /// The vault's page copies a password, and then the user goes to the program.
    #[gpui_kit::test]
    fn a_password_from_the_vault_goes_to_a_program_with_a_right_click_only(
        cx: &mut TestAppContext,
    ) {
        use ::surface::{Clip, Input, Secret};
        let password = "correct horse battery staple";
        let (vault, _vault_page, vault_window) = recorded_page(cx);
        let copy = Event::Copy(Secret::new(password.into()));
        let sender = vault.borrow().sender.clone().unwrap();
        sender.try_send(copy).unwrap();
        vault_window.run_until_parked();
        let held = vault_window.read_from_clipboard();
        assert_eq!(held.and_then(|item| item.text()).as_deref(), Some(password));

        let (seen, _page, cx) = recorded_page_of(Kind::Program, cx);
        click_into(cx);
        let handed_over = |inputs: &[Input]| {
            inputs
                .iter()
                .position(|input| matches!(input, Input::Clipboard(_)))
        };
        let inputs = std::mem::take(&mut seen.borrow_mut().inputs);
        assert!(inputs.contains(&Input::Focused));
        assert_eq!(handed_over(&inputs), None);

        let view = cx.update(|window, _| window.viewport_size());
        cx.simulate_mouse_down(
            gpui_kit::point(view.width / 2., view.height / 2.),
            gpui_kit::MouseButton::Right,
            gpui_kit::Modifiers::none(),
        );
        let inputs = std::mem::take(&mut seen.borrow_mut().inputs);
        let at = handed_over(&inputs).expect("the password, for the menu's paste");
        let clip = Clip {
            text: Some(password.into()),
            ..Clip::default()
        };
        assert!(inputs[at] == Input::Clipboard(clip));
        assert!(matches!(inputs[at + 1], Input::Button { down: true, .. }));
    }

    #[gpui_kit::test]
    fn a_copy_of_the_program_reaches_the_clipboard(cx: &mut TestAppContext) {
        let (seen, _page, cx) = recorded_page_of(Kind::Program, cx);
        let sender = seen.borrow().sender.clone().unwrap();
        let clip = ::surface::Clip {
            text: Some("mine".into()),
            ..::surface::Clip::default()
        };
        sender.try_send(Event::Copied(clip)).unwrap();
        cx.run_until_parked();
        let text = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(text.as_deref(), Some("mine"));
    }

    #[gpui_kit::test]
    fn dropped_files_reach_a_program_and_not_a_web_page(cx: &mut TestAppContext) {
        use gpui_kit::FileDropEvent;
        let path = PathBuf::from("/a.pdf");
        for kind in [Kind::Program, Kind::Web] {
            let (seen, _page, cx) = recorded_page_of(kind, cx);
            let position = gpui_kit::point(gpui_kit::px(30.), gpui_kit::px(40.));
            // The user typed before, and the mouse was over another window since.
            cx.simulate_keystrokes("a");
            cx.simulate_event(FileDropEvent::Entered {
                position,
                paths: gpui_kit::ExternalPaths([path.clone()].into_iter().collect()),
            });
            cx.simulate_event(FileDropEvent::Submit { position });
            cx.run_until_parked();
            let drops: Vec<_> = seen
                .borrow()
                .inputs
                .iter()
                .filter(|input| matches!(input, ::surface::Input::Drop { .. }))
                .cloned()
                .collect();
            let arrived = ::surface::Input::Drop {
                x: 30.,
                y: 40.,
                paths: vec![path.clone()],
            };
            let expected = if kind == Kind::Program {
                vec![arrived]
            } else {
                Vec::new()
            };
            assert!(drops == expected, "{kind:?}: {} drops", drops.len());
        }
    }

    #[gpui_kit::test]
    fn a_picture_is_drawn_at_its_own_scale(cx: &mut TestAppContext) {
        let (seen, page, cx) = recorded_page_of(Kind::Program, cx);
        let sender = seen.borrow().sender.clone().unwrap();
        sender
            .try_send(Event::Frame(::surface::Frame {
                width: 1600,
                height: 1000,
                scale: 2.,
                bgra: vec![0; 1600 * 1000 * 4],
            }))
            .unwrap();
        cx.run_until_parked();
        let area = page.read_with(cx, |page, _| page.picture_bounds().unwrap().size);
        assert_eq!(area, gpui_kit::size(gpui_kit::px(800.), gpui_kit::px(500.)));
    }

    #[gpui_kit::test]
    fn a_program_shows_its_last_picture_when_the_page_is_back(cx: &mut TestAppContext) {
        let (seen, page, cx) = recorded_page_of(Kind::Program, cx);
        let sender = seen.borrow().sender.clone().unwrap();
        let frame = |side: u32| {
            Event::Frame(::surface::Frame {
                width: side,
                height: side,
                scale: 1.,
                bgra: vec![0; (side * side * 4) as usize],
            })
        };
        let drawn = |page: &SurfacePage| page.image.as_ref().map(|shown| shown.width);
        sender.try_send(frame(2)).unwrap();
        cx.run_until_parked();
        page.update(cx, |page, cx| page.set_shown(false, cx));
        cx.run_until_parked();
        page.update(cx, |page, cx| page.set_shown(true, cx));
        assert_eq!(page.read_with(cx, |page, _| drawn(page)), Some(2));
        sender.try_send(frame(3)).unwrap();
        cx.run_until_parked();
        assert_eq!(page.read_with(cx, |page, _| drawn(page)), Some(3));
        sender
            .try_send(Event::Gone(::surface::Ended::Stopped))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(page.read_with(cx, |page, _| drawn(page)), None);
    }

    #[gpui_kit::test]
    fn attention_goes_to_whoever_shows_the_page_and_draws_nothing(cx: &mut TestAppContext) {
        let (seen, page, cx) = recorded_page_of(Kind::Program, cx);
        let sender = seen.borrow().sender.clone().unwrap();
        let asked = std::rc::Rc::new(std::cell::Cell::new(0));
        let drawn = std::rc::Rc::new(std::cell::Cell::new(0));
        let (count_asked, count_drawn) = (asked.clone(), drawn.clone());
        cx.update(|_, cx| {
            cx.subscribe(&page, move |_, _: &super::SurfacePageEvent, _| {
                count_asked.set(count_asked.get() + 1)
            })
            .detach();
            cx.observe(&page, move |_, _| count_drawn.set(count_drawn.get() + 1))
                .detach();
        });
        sender.try_send(Event::Attention).unwrap();
        cx.run_until_parked();
        assert_eq!((asked.get(), drawn.get()), (1, 0));
    }
}
