//! omp's settings: a nav of curated pages (models, providers, approval and
//! tools, context, retry, memory, MCP), the dotted-prefix tree of every key,
//! and the "Terminal UI (no effect here)" group. Every key renders by its
//! type; values are read and written through `omp config` only
//! ([`::omp::ConfigStore`]), never in `config.yml`.
//!
//! A credential is shown as a masked field that only writes. A key another
//! feature holds is shown but not written (`SettingsModel::set_locked_keys`).
//! omp reads most settings when a session starts, so every key says it may
//! need a restart, and "Restart live sessions" asks the workspace to reopen
//! the open ones (asking first when a turn runs).

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use ::omp::{ConfigError, ConfigStore, SetOutcome, SettingEntry, SettingType};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::*;
use serde_json::Value;
use state::omp::{EnumTable, Node, Page, SettingsModel, Widget};

use super::setting_widgets::{self as widgets, Act, RowFacts, RowStatus};
use super::workspace::{OmpWorkspace, Status};
use super::{
    SETTINGS_BACK_TAG, SETTINGS_CONTENT_TAG, SETTINGS_MCP_TAG, SETTINGS_NAV_TAG, SETTINGS_TAG,
};
use crate::i18n::{tr, tr_with};
use crate::runtime;
use crate::theme;
use app_ui_kit::settings_controls::{boxed, text_field};

const HEADER_HEIGHT: f32 = 52.;
const NAV_WIDTH: f32 = 240.;
/// Below this window height the nav list and its search box use less padding.
const COMPACT_BELOW: f32 = 600.;
/// Most rows drawn at once: a node or a search can match hundreds.
const MAX_ROWS: usize = 120;
const JSON_ROWS: (usize, usize) = (3, 10);
/// The approval mode the "ask first" button sets.
const ASKING_MODE: &str = ::omp::SAFE_APPROVAL_MODE;
const APPROVAL_MODE_KEY: &str = "tools.approvalMode";

pub enum OmpSettingsEvent {
    Close,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Nav {
    Page(Page),
    /// A dotted prefix of the generic tree.
    Tree(String),
    Terminal,
}

enum Load {
    Loading,
    Ready,
    Failed(String),
}

enum Restart {
    Idle,
    /// Turns are running: asking before they are stopped.
    Confirm(usize),
    Done(usize),
}

pub struct OmpSettingsPage {
    workspace: Entity<OmpWorkspace>,
    load: Load,
    model: SettingsModel,
    nav: Nav,
    expanded: HashSet<String>,
    search: Entity<InputState>,
    lines: HashMap<String, Entity<InputState>>,
    areas: HashMap<String, Entity<TextareaState>>,
    /// What each field was last filled with from the model, so a field is
    /// refilled only when the value changed under it, never under the cursor.
    filled: HashMap<String, String>,
    status: HashMap<String, RowStatus>,
    resetting: HashSet<String>,
    restart: Restart,
    nav_scroll: ScrollHandle,
    content_scroll: ScrollHandle,
    loading: bool,
    _subscriptions: Vec<Subscription>,
    /// One press-enter subscription per setting line.
    line_subs: HashMap<String, Subscription>,
}

impl EventEmitter<OmpSettingsEvent> for OmpSettingsPage {}

impl OmpSettingsPage {
    pub fn new(
        workspace: Entity<OmpWorkspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr("omp.settings.search")));
        let subscriptions = vec![
            cx.observe(&workspace, |this, _, cx| {
                this.take_locked_keys(cx);
                this.load_when_ready(cx);
                cx.notify();
            }),
            cx.subscribe(&search, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
        ];
        let mut page = OmpSettingsPage {
            workspace,
            load: Load::Loading,
            model: SettingsModel::build(Vec::new(), &EnumTable::bundled()),
            nav: Nav::Page(Page::Models),
            expanded: HashSet::new(),
            search,
            lines: HashMap::new(),
            areas: HashMap::new(),
            filled: HashMap::new(),
            status: HashMap::new(),
            resetting: HashSet::new(),
            restart: Restart::Idle,
            nav_scroll: ScrollHandle::new(),
            content_scroll: ScrollHandle::new(),
            loading: false,
            _subscriptions: subscriptions,
            line_subs: HashMap::new(),
        };
        page.take_locked_keys(cx);
        page.load_when_ready(cx);
        page
    }

    /// The keys another feature holds (see `OmpWorkspace::set_locked_settings`).
    fn take_locked_keys(&mut self, cx: &App) {
        let locked = self.workspace.read(cx).locked_settings().to_vec();
        self.model.set_locked_keys(locked);
    }

    fn demo(&self, cx: &App) -> bool {
        self.workspace.read(cx).is_demo()
    }

    fn store(&self, cx: &App) -> Option<Arc<ConfigStore>> {
        self.workspace.read(cx).config_store()
    }

    /// Reads the settings once omp is found (the workspace looks for it when
    /// the panel shows, which may come after this page).
    fn load_when_ready(&mut self, cx: &mut Context<Self>) {
        if self.loading || !matches!(self.load, Load::Loading) {
            return;
        }
        if self.demo(cx) {
            self.adopt(super::demo::settings(), None, cx);
            // A write that a project's config still overrides, so the page shows it.
            self.model.apply_set(
                "retry.maxRetries",
                &SetOutcome {
                    written: Some(serde_json::json!(5)),
                    overridden_by: Some("project".to_owned()),
                },
            );
            return;
        }
        match self.store(cx) {
            Some(store) => self.reload(store, cx),
            None => {
                let workspace = self.workspace.clone();
                cx.defer(move |cx| {
                    workspace.update(cx, |workspace, cx| workspace.ensure_started(cx))
                });
            }
        }
    }

    /// Lists every setting. omp moves a `config.yml` it cannot read aside, so
    /// after that error one more try reads the defaults; the page keeps the
    /// message as a banner.
    fn reload(&mut self, store: Arc<ConfigStore>, cx: &mut Context<Self>) {
        self.loading = true;
        self.load = Load::Loading;
        cx.notify();
        let listed = runtime::spawn(async move {
            match store.list_with_notes().await {
                Err(error) if error.is_invalid_config() => {
                    let message = error.to_string();
                    store
                        .list_with_notes()
                        .await
                        .map(|(entries, _)| (entries, vec![message]))
                }
                other => other,
            }
        });
        cx.spawn(async move |this, cx| {
            let listed = listed.await;
            this.update(cx, |this, cx| {
                this.loading = false;
                match listed {
                    Ok(Ok((entries, notes))) => {
                        let warning = notes.first().cloned();
                        this.adopt(entries, warning, cx);
                    }
                    Ok(Err(error)) => {
                        this.load = Load::Failed(error.to_string());
                        cx.notify();
                    }
                    Err(_) => {
                        this.load = Load::Failed(tr("omp.error.not_ready"));
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn adopt(
        &mut self,
        entries: Vec<SettingEntry>,
        warning: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let locked: Vec<String> = self.model.locked_keys().map(str::to_owned).collect();
        self.model = SettingsModel::build(entries, &EnumTable::bundled());
        self.model.set_locked_keys(locked);
        self.model.set_config_warning(warning);
        self.load = Load::Ready;
        self.filled.clear();
        self.status.clear();
        self.sync_unsafe_banner(cx);
        cx.notify();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        cx.emit(OmpSettingsEvent::Close);
    }

    /// The panel's red banners follow the effective approval mode and the
    /// allow rules (`tools.approval`, `bash.patterns`), after every load,
    /// write and reset.
    fn sync_unsafe_banner(&mut self, cx: &mut Context<Self>) {
        let mode = self.model.unsafe_mode().map(str::to_owned);
        let unasked = self.model.unasked_rules().map(str::to_owned);
        if self.demo(cx) {
            return;
        }
        self.workspace.update(cx, |workspace, cx| {
            workspace.set_unsafe_mode(mode, cx);
            workspace.set_unasked_rules(unasked, cx);
        });
    }

    fn set_status(&mut self, key: &str, status: RowStatus) {
        self.status.insert(key.to_owned(), status);
    }

    /// Writes `text` to `key` through `omp config set`. A locked key is refused
    /// before anything runs.
    fn write(&mut self, key: &str, text: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(why) = self.model.check_write(key, &text) {
            let message = if why == "locked" {
                tr("omp.settings.locked")
            } else {
                tr_with("omp.settings.bridge_refuses", &[("what", why.as_str())])
            };
            self.set_status(key, RowStatus::Failed(message));
            cx.notify();
            return;
        }
        self.set_status(key, RowStatus::Saving);
        cx.notify();
        if self.demo(cx) {
            let outcome = SetOutcome {
                written: demo_value(self.model.entry(key), &text),
                overridden_by: None,
            };
            self.written(key, Ok(outcome), window, cx);
            return;
        }
        let Some(store) = self.store(cx) else {
            self.set_status(key, RowStatus::Failed(tr("omp.error.not_ready")));
            cx.notify();
            return;
        };
        let owned = key.to_owned();
        let done = runtime::spawn(async move { store.set(&owned, &text).await });
        let key = key.to_owned();
        cx.spawn_in(window, async move |this, cx| {
            let result = done.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(result) => this.written(&key, result, window, cx),
                Err(_) => {
                    this.set_status(&key, RowStatus::Failed(tr("omp.error.not_ready")));
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn written(
        &mut self,
        key: &str,
        result: Result<SetOutcome, ConfigError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(outcome) => {
                self.model.apply_set(key, &outcome);
                self.set_status(key, RowStatus::Saved);
                // A credential's field empties: the value is not kept.
                if let Some(line) = self
                    .lines
                    .get(key)
                    .filter(|_| self.model.widget_for(key) == Widget::Secret)
                {
                    line.update(cx, |input, cx| input.set_value("", window, cx));
                }
                self.sync_unsafe_banner(cx);
            }
            Err(error) => {
                if error.is_invalid_config() {
                    self.model.set_config_warning(Some(error.to_string()));
                }
                self.set_status(key, RowStatus::Failed(error.to_string()));
            }
        }
        cx.notify();
    }

    fn reset(&mut self, key: &str, cx: &mut Context<Self>) {
        if !self.model.can_write(key) || self.resetting.contains(key) {
            return;
        }
        if self.demo(cx) {
            if let Some(entry) = self.model.entry(key).cloned() {
                self.model.apply_reset(SettingEntry {
                    value: None,
                    redacted: false,
                    ..entry
                });
            }
            self.set_status(key, RowStatus::Saved);
            cx.notify();
            return;
        }
        let Some(store) = self.store(cx) else {
            return;
        };
        self.resetting.insert(key.to_owned());
        self.set_status(key, RowStatus::Saving);
        cx.notify();
        let owned = key.to_owned();
        let done = runtime::spawn(async move { store.reset(&owned).await });
        let key = key.to_owned();
        cx.spawn(async move |this, cx| {
            let result = done.await;
            this.update(cx, |this, cx| match result {
                Ok(result) => this.reset_done(&key, result, cx),
                Err(_) => {
                    this.resetting.remove(&key);
                    this.set_status(&key, RowStatus::Failed(tr("omp.error.not_ready")));
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn reset_done(
        &mut self,
        key: &str,
        result: Result<SettingEntry, ConfigError>,
        cx: &mut Context<Self>,
    ) {
        self.resetting.remove(key);
        match result {
            Ok(entry) => {
                self.model.apply_reset(entry);
                self.set_status(key, RowStatus::Saved);
                self.sync_unsafe_banner(cx);
            }
            Err(error) => self.set_status(key, RowStatus::Failed(error.to_string())),
        }
        cx.notify();
    }

    fn apply_line(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(line) = self.lines.get(key) else {
            return;
        };
        let text = line.read(cx).value().to_string();
        // An empty credential field writes nothing: Reset removes a value.
        if self.model.widget_for(key) == Widget::Secret && text.is_empty() {
            return;
        }
        self.write(key, text, window, cx);
    }

    fn apply_area(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(area) = self.areas.get(key) else {
            return;
        };
        let text = area.read(cx).value().to_string();
        if serde_json::from_str::<Value>(&text).is_err() {
            self.set_status(key, RowStatus::Failed(tr("omp.settings.json_invalid")));
            cx.notify();
            return;
        }
        self.write(key, text, window, cx);
    }

    fn restart_clicked(&mut self, cx: &mut Context<Self>) {
        let turns = self.workspace.read(cx).running_turns();
        if turns > 0 {
            self.restart = Restart::Confirm(turns);
            cx.notify();
        } else {
            self.restart_now(false, cx);
        }
    }

    fn restart_now(&mut self, include_busy: bool, cx: &mut Context<Self>) {
        let restarted = self.workspace.update(cx, |workspace, cx| {
            workspace.restart_live_sessions(include_busy, cx)
        });
        self.model.sessions_restarted();
        self.restart = Restart::Done(restarted);
        cx.notify();
    }

    fn line_for(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(line) = self.lines.get(key) {
            return line.clone();
        }
        let secret = self.model.widget_for(key) == Widget::Secret;
        let configured = self.model.entry(key).is_some_and(|entry| entry.redacted);
        let placeholder = match (secret, configured) {
            (true, true) => tr("omp.settings.secret_set"),
            (true, false) => tr("omp.settings.secret_unset"),
            (false, _) => tr("omp.settings.unset"),
        };
        let text = self.model.editor_text(key);
        let line = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(placeholder)
                .masked(secret)
                .default_value(text.clone())
        });
        self.filled.insert(key.to_owned(), text);
        let owned = key.to_owned();
        let subscription = cx.subscribe_in(
            &line,
            window,
            move |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.apply_line(&owned, window, cx);
                }
            },
        );
        self.line_subs.insert(key.to_owned(), subscription);
        self.lines.insert(key.to_owned(), line.clone());
        line
    }

    fn area_for(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<TextareaState> {
        if let Some(area) = self.areas.get(key) {
            return area.clone();
        }
        let text = self.model.editor_text(key);
        let area = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(JSON_ROWS.0, JSON_ROWS.1)
                .default_value(text.clone())
        });
        self.filled.insert(key.to_owned(), text);
        self.areas.insert(key.to_owned(), area.clone());
        area
    }

    /// Refills the fields of `key` when the model's value changed (a reset,
    /// a value omp normalised), not while the user types.
    fn refill(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.model.editor_text(key);
        if self.filled.get(key) == Some(&text) {
            return;
        }
        self.filled.insert(key.to_owned(), text.clone());
        if let Some(line) = self.lines.get(key) {
            line.update(cx, |input, cx| input.set_value(text.clone(), window, cx));
        }
        if let Some(area) = self.areas.get(key) {
            area.update(cx, |input, cx| input.set_value(text, window, cx));
        }
    }

    fn act(
        &self,
        cx: &Context<Self>,
        run: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> Act {
        let page = cx.entity();
        Rc::new(move |window, cx| page.update(cx, |this, cx| run(this, window, cx)))
    }

    fn control(
        &mut self,
        entry: &SettingEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = entry.key.clone();
        let locked = !self.model.can_write(&key);
        let widget = self.model.widget_for(&key);
        if locked {
            let shown = match widget {
                Widget::Secret => String::new(),
                _ => self.model.editor_text(&key),
            };
            return widgets::read_only(if shown.is_empty() {
                tr("omp.settings.unset")
            } else {
                shown
            });
        }
        match widget {
            Widget::Switch => {
                let on = entry
                    .value
                    .as_ref()
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let owned = key.clone();
                let toggle = self.act(cx, move |this, window, cx| {
                    let next = !this
                        .model
                        .entry(&owned)
                        .and_then(|e| e.value.as_ref())
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    this.write(&owned, next.to_string(), window, cx);
                });
                widgets::switch(&key, on, false, toggle)
            }
            Widget::Enum(members) => {
                let current = entry.value.as_ref().and_then(Value::as_str);
                let page = cx.entity();
                let owned = key.clone();
                widgets::enum_menu(
                    &key,
                    current,
                    &members,
                    false,
                    Rc::new(move |member, window, cx| {
                        let member = member.to_owned();
                        let owned = owned.clone();
                        page.update(cx, |this, cx| this.write(&owned, member, window, cx))
                    }),
                )
            }
            Widget::Json => {
                self.refill(&key, window, cx);
                let area = self.area_for(&key, window, cx);
                let owned = key.clone();
                let apply = self.act(cx, move |this, window, cx| {
                    this.apply_area(&owned, window, cx)
                });
                widgets::field_with_button(
                    &key,
                    boxed(
                        Textarea::new(&area).appearance(false).bordered(false),
                        false,
                        cx,
                    ),
                    tr("omp.settings.apply"),
                    false,
                    apply,
                )
            }
            Widget::Number | Widget::Text | Widget::Secret => {
                self.refill(&key, window, cx);
                let line = self.line_for(&key, window, cx);
                let owned = key.clone();
                let apply = self.act(cx, move |this, window, cx| {
                    this.apply_line(&owned, window, cx)
                });
                let label = if widget == Widget::Secret {
                    tr("omp.settings.set")
                } else {
                    tr("omp.settings.apply")
                };
                widgets::field_with_button(
                    &key,
                    text_field(&line, widget != Widget::Secret, false, cx),
                    label,
                    false,
                    apply,
                )
            }
        }
    }

    fn setting_row(
        &mut self,
        entry: &SettingEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let control = self.control(entry, window, cx);
        let key = entry.key.clone();
        let owned = key.clone();
        let reset = self.act(cx, move |this, _, cx| this.reset(&owned, cx));
        let facts = RowFacts {
            key: &key,
            description: &entry.description,
            overridden_by: self.model.overridden_by(&key),
            locked: !self.model.can_write(&key),
            status: self.status.get(&key),
            resetting: self.resetting.contains(&key),
        };
        widgets::row(&facts, control, reset)
    }

    fn rows(
        &mut self,
        entries: Vec<SettingEntry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Div> {
        let more = entries.len().saturating_sub(MAX_ROWS);
        let mut rows: Vec<Div> = entries
            .iter()
            .take(MAX_ROWS)
            .map(|entry| self.setting_row(entry, window, cx))
            .collect();
        if more > 0 {
            rows.push(widgets::note(
                tr_with(
                    "omp.settings.more",
                    &[("count", MAX_ROWS.to_string().as_str())],
                ),
                theme::text_muted(),
            ));
        }
        rows
    }

    fn nav_column(&mut self, window: &Window, cx: &mut Context<Self>) -> Div {
        // A short window (a ringing call's strip takes its share) packs the list closer, so the
        // pages stay in view.
        let compact = f32::from(window.viewport_size().height) < COMPACT_BELOW;
        let item_padding = px(if compact { 2. } else { 5. });
        let mut list = v_flex().w_full().pb(px(12.)).gap(px(1.));
        for page in Page::ALL {
            let active = self.nav == Nav::Page(page);
            let select = self.act(cx, move |this, _, cx| {
                this.nav = Nav::Page(page);
                this.content_scroll.set_offset(point(px(0.), px(0.)));
                cx.notify();
            });
            let item = widgets::nav_item(
                SharedString::from(format!("omp-settings-page-{}", page.id())),
                tr(&format!("omp.settings.page.{}", page.id())),
                0,
                None,
                active,
                select,
                None,
            );
            let item = item.py(item_padding);
            list = list.child(if page == Page::Mcp {
                item.debug_selector(|| SETTINGS_MCP_TAG.into())
            } else {
                item
            });
        }
        list = list.child(section_label(tr("omp.settings.nav.all")));
        let mut visible = Vec::new();
        flatten(self.model.tree(), 0, &self.expanded, &mut visible);
        for (depth, node) in visible {
            let path = node.path.clone();
            let active = self.nav == Nav::Tree(path.clone());
            let chevron = (!node.children.is_empty()).then(|| self.expanded.contains(&path));
            let select_path = path.clone();
            let select = self.act(cx, move |this, _, cx| {
                this.nav = Nav::Tree(select_path.clone());
                this.content_scroll.set_offset(point(px(0.), px(0.)));
                cx.notify();
            });
            let toggle_path = path.clone();
            let toggle = self.act(cx, move |this, _, cx| {
                if !this.expanded.remove(&toggle_path) {
                    this.expanded.insert(toggle_path.clone());
                }
                cx.notify();
            });
            list = list.child(
                widgets::nav_item(
                    SharedString::from(format!("omp-settings-node-{path}")),
                    format!("{} ({})", node.name, node.count()),
                    depth,
                    chevron,
                    active,
                    select,
                    Some(toggle),
                )
                .py(item_padding),
            );
        }
        let terminal = self.act(cx, |this, _, cx| {
            this.nav = Nav::Terminal;
            this.content_scroll.set_offset(point(px(0.), px(0.)));
            cx.notify();
        });
        list = list.child(section_label(String::new())).child(
            widgets::nav_item(
                SharedString::from("omp-settings-terminal"),
                tr("omp.settings.nav.terminal"),
                0,
                None,
                self.nav == Nav::Terminal,
                terminal,
                None,
            )
            .py(item_padding),
        );
        v_flex()
            .debug_selector(|| SETTINGS_NAV_TAG.into())
            .w(px(NAV_WIDTH))
            .h_full()
            .flex_none()
            .border_r_1()
            .border_color(theme::border())
            .child(
                div()
                    .flex_none()
                    .mx(px(12.))
                    .my(px(if compact { 3. } else { 8. }))
                    .px(px(10.))
                    .py(px(4.))
                    .rounded(px(8.))
                    .bg(theme::surface_raised())
                    .child(
                        Input::new(&self.search)
                            .appearance(false)
                            .bordered(false)
                            .prefix(crate::views::widgets::icon(
                                IconName::Search,
                                14.,
                                theme::text_muted(),
                            )),
                    ),
            )
            .child(
                div()
                    .id("omp-settings-nav")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .track_scroll(&self.nav_scroll)
                    .child(list),
            )
    }

    fn content_column(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let query = self.search.read(cx).value().to_string();
        let (title, note, entries): (String, Option<String>, Vec<SettingEntry>) =
            if !query.trim().is_empty() {
                let found: Vec<SettingEntry> =
                    self.model.search(&query).into_iter().cloned().collect();
                let empty = found.is_empty().then(|| tr("omp.settings.search_none"));
                (tr("omp.settings.search_results"), empty, found)
            } else {
                match self.nav.clone() {
                    Nav::Page(page) => (
                        tr(&format!("omp.settings.page.{}", page.id())),
                        None,
                        self.model.page_entries(page).into_iter().cloned().collect(),
                    ),
                    Nav::Tree(path) => {
                        let entries = self
                            .model
                            .entries_under(&path)
                            .into_iter()
                            .cloned()
                            .collect();
                        (path, None, entries)
                    }
                    Nav::Terminal => (
                        tr("omp.settings.nav.terminal"),
                        Some(tr("omp.settings.terminal_note")),
                        self.model.terminal_ui_keys().cloned().collect(),
                    ),
                }
            };
        let rows = self.rows(entries, window, cx);
        // The Teams bridge heads the MCP page.
        let bridge = (query.trim().is_empty() && self.nav == Nav::Page(Page::Mcp))
            .then(|| super::bridge_settings::card(&self.workspace, cx));
        v_flex()
            .debug_selector(|| SETTINGS_CONTENT_TAG.into())
            .flex_1()
            .min_w_0()
            .h_full()
            .child(
                div()
                    .flex_none()
                    .px(px(20.))
                    .pt(px(14.))
                    .pb(px(6.))
                    .truncate()
                    .text_size(px(15.))
                    .font_weight(FontWeight::BOLD)
                    .child(title),
            )
            .child(
                div()
                    .id("omp-settings-content")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .track_scroll(&self.content_scroll)
                    .child(
                        v_flex()
                            .w_full()
                            .px(px(20.))
                            .pb(px(20.))
                            .gap(px(8.))
                            .children(bridge)
                            .children(note.map(|note| widgets::note(note, theme::text_muted())))
                            .children(rows),
                    ),
            )
    }

    fn banners(&mut self, cx: &mut Context<Self>) -> Vec<Div> {
        let mut banners = Vec::new();
        if let Some(warning) = self.model.config_warning() {
            let retry = self.store(cx).map(|store| {
                let act = self.act(cx, move |this, _, cx| this.reload(store.clone(), cx));
                (tr("common.retry"), act)
            });
            banners.push(widgets::banner(
                "omp-settings-invalid-retry",
                theme::red_tint(),
                tr_with("omp.settings.banner.invalid", &[("error", warning)]),
                retry,
                false,
            ));
        }
        if let Some(setting) = self.model.unasked_rules() {
            banners.push(widgets::banner(
                "omp-settings-unasked-rules",
                theme::red(),
                tr_with("omp.settings.banner.unasked", &[("setting", setting)]),
                None,
                true,
            ));
        }
        if let Some(mode) = self.model.unsafe_mode() {
            let fix = self.model.can_write(APPROVAL_MODE_KEY).then(|| {
                let act = self.act(cx, |this, window, cx| {
                    this.write(APPROVAL_MODE_KEY, ASKING_MODE.to_owned(), window, cx)
                });
                (tr("omp.settings.banner.fix"), act)
            });
            banners.push(widgets::banner(
                "omp-settings-unsafe-fix",
                theme::red(),
                tr_with("omp.settings.banner.unsafe", &[("mode", mode)]),
                fix,
                true,
            ));
        }
        if self.model.needs_restart() || matches!(self.restart, Restart::Done(_)) {
            banners.push(self.restart_bar(cx));
        }
        banners
    }

    fn restart_bar(&mut self, cx: &mut Context<Self>) -> Div {
        let live = self.workspace.read(cx).live_sessions();
        let (text, buttons): (String, Vec<AnyElement>) = match &self.restart {
            Restart::Confirm(turns) => {
                let anyway = self.act(cx, |this, _, cx| this.restart_now(true, cx));
                let keep = self.act(cx, |this, _, cx| {
                    this.restart = Restart::Idle;
                    cx.notify();
                });
                (
                    tr_with(
                        "omp.settings.restart_confirm",
                        &[("count", turns.to_string().as_str())],
                    ),
                    vec![
                        Button::new("omp-settings-restart-anyway")
                            .small()
                            .label(tr("omp.settings.restart_anyway"))
                            .on_click(move |_, window, cx| anyway(window, cx))
                            .into_any_element(),
                        Button::new("omp-settings-restart-keep")
                            .small()
                            .ghost()
                            .label(tr("common.cancel"))
                            .on_click(move |_, window, cx| keep(window, cx))
                            .into_any_element(),
                    ],
                )
            }
            Restart::Done(count) => (
                tr_with(
                    "omp.settings.restart_done",
                    &[("count", count.to_string().as_str())],
                ),
                Vec::new(),
            ),
            Restart::Idle => {
                let restart = self.act(cx, |this, _, cx| this.restart_clicked(cx));
                (
                    if live == 0 {
                        tr("omp.settings.restart_none")
                    } else {
                        tr("omp.settings.restart_bar")
                    },
                    vec![
                        Button::new("omp-settings-restart")
                            .small()
                            .label(tr("omp.settings.restart_button"))
                            .disabled(live == 0)
                            .on_click(move |_, window, cx| restart(window, cx))
                            .into_any_element(),
                    ],
                )
            }
        };
        h_flex()
            .w_full()
            .flex_none()
            .px(px(16.))
            .py(px(8.))
            .gap(px(12.))
            .items_center()
            .bg(theme::surface_raised())
            .child(div().flex_1().min_w_0().text_size(px(13.)).child(text))
            .children(buttons)
    }
}

fn section_label(text: String) -> Div {
    div()
        .px(px(14.))
        .pt(px(12.))
        .pb(px(4.))
        .text_size(px(11.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::text_faint())
        .child(text)
}

/// The tree's visible nodes, depth first: a node's children show while it is open.
fn flatten<'a>(
    nodes: &'a [Node],
    depth: usize,
    open: &HashSet<String>,
    out: &mut Vec<(usize, &'a Node)>,
) {
    for node in nodes {
        out.push((depth, node));
        if open.contains(&node.path) {
            flatten(&node.children, depth + 1, open, out);
        }
    }
}

/// What the demo "writes": the value typed, read by the setting's type.
fn demo_value(entry: Option<&SettingEntry>, text: &str) -> Option<Value> {
    let text = text.trim();
    match entry?.ty {
        SettingType::Boolean => text.parse().ok().map(Value::Bool),
        SettingType::Number => serde_json::from_str(text).ok(),
        SettingType::String | SettingType::Enum => Some(Value::String(text.to_owned())),
        SettingType::Array | SettingType::Record => serde_json::from_str(text).ok(),
    }
}

impl Render for OmpSettingsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let back = cx.entity();
        let header = h_flex()
            .w_full()
            .h(px(HEADER_HEIGHT))
            .flex_none()
            .px(px(8.))
            .gap(px(8.))
            .items_center()
            .border_b_1()
            .border_color(theme::border())
            .child(
                div().debug_selector(|| SETTINGS_BACK_TAG.into()).child(
                    Button::new("omp-settings-back")
                        .ghost()
                        .small()
                        .icon(IconName::ArrowLeft)
                        .tooltip(tr("omp.settings.back"))
                        .on_click(move |_, _, cx| back.update(cx, |this, cx| this.close(cx))),
                ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(16.))
                    .font_weight(FontWeight::BOLD)
                    .child(tr("omp.settings.title")),
            );
        let ready = self.demo(cx) || self.workspace.read(cx).status == Status::Ready;
        let body = match &self.load {
            Load::Loading => centered(if ready || self.loading {
                tr("omp.settings.loading")
            } else {
                tr("omp.error.not_ready")
            }),
            Load::Failed(error) => {
                let retry = self.store(cx);
                centered(tr_with("omp.settings.failed", &[("error", error.as_str())])).children(
                    retry.map(|store| {
                        let act = self.act(cx, move |this, _, cx| this.reload(store.clone(), cx));
                        Button::new("omp-settings-retry")
                            .label(tr("common.retry"))
                            .on_click(move |_, window, cx| act(window, cx))
                    }),
                )
            }
            Load::Ready => {
                let banners = self.banners(cx);
                let nav = self.nav_column(window, cx);
                let content = self.content_column(window, cx);
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .children(banners)
                    .child(h_flex().flex_1().min_h_0().child(nav).child(content))
            }
        };
        v_flex()
            .debug_selector(|| SETTINGS_TAG.into())
            .flex_1()
            .w_full()
            .min_w_0()
            .h_full()
            .rounded(px(10.))
            .bg(theme::surface())
            .overflow_hidden()
            .child(header)
            .child(body)
    }
}

fn centered(text: String) -> Div {
    v_flex()
        .flex_1()
        .min_h_0()
        .items_center()
        .justify_center()
        .gap(px(12.))
        .px(px(24.))
        .text_center()
        .text_size(px(13.))
        .text_color(theme::text_muted())
        .child(text)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ::omp::{SetOutcome, SettingEntry, SettingType};
    use gpui_kit::{AppContext as _, TestAppContext};
    use serde_json::json;
    use store::Store;

    use super::OmpSettingsPage;
    use crate::app_state::{AppState, Mode};
    use crate::omp::workspace::{OmpWorkspace, SetupProblem, Status};

    fn record(key: &str) -> SettingEntry {
        SettingEntry {
            key: key.into(),
            value: None,
            ty: SettingType::Record,
            description: String::new(),
            redacted: false,
        }
    }

    /// The panel's allow-rule banner follows the rule the settings page just
    /// wrote or reset, not only the approval mode.
    #[gpui_kit::test]
    fn the_panel_banner_follows_a_written_and_a_reset_allow_rule(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::apply(cx);
        });
        let store = Arc::new(Store::open_in_memory().expect("in-memory store"));
        let (page, cx) = cx.add_window_view(|window, cx| {
            let app = cx.new(|_| AppState::new(store, Mode::default()));
            // omp was looked for and not found: the page starts nothing.
            let workspace = cx.new(|cx| {
                let mut workspace = OmpWorkspace::new(app, false, cx);
                workspace.status = Status::Setup(SetupProblem::NotFound);
                workspace
            });
            let mut page = OmpSettingsPage::new(workspace, window, cx);
            page.adopt(vec![record("tools.approval")], None, cx);
            page
        });
        let banner = |cx: &mut gpui_kit::VisualTestContext| {
            cx.update(|_, cx| page.read(cx).workspace.read(cx).unasked_rules.clone())
        };
        assert_eq!(banner(cx), None);

        cx.update(|window, cx| {
            page.update(cx, |page, cx| {
                let outcome = SetOutcome {
                    written: Some(json!({"bash": "allow"})),
                    overridden_by: None,
                };
                page.written("tools.approval", Ok(outcome), window, cx);
            });
        });
        assert_eq!(banner(cx).as_deref(), Some("tools.approval"));

        cx.update(|_, cx| {
            page.update(cx, |page, cx| {
                page.reset_done("tools.approval", Ok(record("tools.approval")), cx);
            });
        });
        assert_eq!(banner(cx), None);
    }
}
