//! The omp panel: the session list on the left, the open session on the
//! right (header, banners, transcript, pending dialogs, composer). It takes
//! the place of the conversation island, as the Calls page does.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::component::{Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::approval_card::DialogKey;
use super::composer::{self, SendMode};
use super::dialog_fields::DialogFields;
use super::new_session_dialog::{DialogPurpose, NewSessionDialog, NewSessionDialogEvent};
use super::providers_page::{OmpProvidersEvent, OmpProvidersPage};
use super::settings_page::{OmpSettingsEvent, OmpSettingsPage};
use super::workspace::{
    OmpWorkspace, Phase, QuitPhase, Status, WorkspaceEvent, unasked_banner, unsafe_banner,
    workspace_or_install,
};
use super::{HEADER_TAG, PANEL_TAG, SESSION_TAG};
use crate::app_state::AppState;
use crate::i18n::tr;
use crate::render::blocks::Block;
use crate::theme;
use crate::views::widgets::icon;

const HEADER_HEIGHT: f32 = 52.;
const LIST_MIN_WIDTH: f32 = 200.;
const LIST_MAX_WIDTH: f32 = 280.;
const LIST_SHARE: f32 = 0.28;
const COMPOSER_MIN_ROWS: usize = 1;
const COMPOSER_MAX_ROWS: usize = 8;
/// The transcript follows new output while it is scrolled this close to its end.
const FOLLOW_SLACK: f32 = 24.;

/// Markdown of a transcript row, kept while its text stays the same.
pub(super) type MarkdownCache = HashMap<usize, (u64, Rc<Vec<Block>>)>;

pub struct OmpPanel {
    pub(super) workspace: Entity<OmpWorkspace>,
    pub(super) dialog_fields: HashMap<DialogKey, Entity<DialogFields>>,
    pub(super) search_input: Entity<InputState>,
    pub(super) composer_input: Entity<TextareaState>,
    pub(super) composer_error: Option<String>,
    pub(super) path_input: Entity<InputState>,
    /// The name field that takes the action bar's place while renaming.
    pub(super) rename_input: Entity<InputState>,
    pub(super) renaming: bool,
    /// The message box under the subagent being steered, and which one.
    pub(super) steer_input: Entity<InputState>,
    pub(super) steering: Option<String>,
    dialog: Option<Entity<NewSessionDialog>>,
    /// One subscription for the dialog slot. Replaced, not stacked, on each open.
    dialog_sub: Option<Subscription>,
    /// omp's settings, shown in place of the sessions while open.
    settings: Option<Entity<OmpSettingsPage>>,
    settings_sub: Option<Subscription>,
    /// omp's providers and models, shown the same way.
    providers: Option<Entity<OmpProvidersPage>>,
    providers_sub: Option<Subscription>,
    pub(super) transcript_scroll: ScrollHandle,
    pub(super) list_scroll: ScrollHandle,
    /// Open tool and thinking blocks: `tool:<call id>`, `thinking:<row>`.
    pub(super) expanded: HashSet<String>,
    pub(super) markdown: MarkdownCache,
    /// The session and the size of its transcript at the last render.
    shown: Option<(String, usize, usize)>,
    _subscriptions: Vec<Subscription>,
}

impl OmpPanel {
    pub fn new(app: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let workspace = workspace_or_install(&app, cx);
        let search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr("omp.list.search")));
        let composer_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(COMPOSER_MIN_ROWS, COMPOSER_MAX_ROWS)
                .submit_on_enter(true)
                .placeholder(tr("omp.composer.placeholder"))
        });
        let path_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr("omp.setup.path_placeholder")));
        let rename_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(tr("omp.actions.rename_placeholder"))
        });
        let steer_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(tr("omp.subagents.steer_placeholder"))
        });
        let configured = workspace.read(cx).binary_path(cx);
        if let Some(path) = configured {
            path_input.update(cx, |input, cx| {
                input.set_value(path.display().to_string(), window, cx)
            });
        }
        let subscriptions = vec![
            cx.observe_in(&workspace, window, |this, _, window, cx| {
                this.restore_unsent(window, cx);
                this.prune_dialog_fields(cx);
                cx.notify();
            }),
            cx.subscribe_in(
                &workspace,
                window,
                |this, _, event: &WorkspaceEvent, window, cx| match event {
                    WorkspaceEvent::PickModel { session_id, saved } => {
                        let purpose = DialogPurpose::Restore {
                            session_id: session_id.clone(),
                            saved: saved.clone(),
                        };
                        this.open_dialog(purpose, window, cx);
                    }
                },
            ),
            cx.subscribe(&search_input, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.subscribe_in(
                &composer_input,
                window,
                |this, _, event: &InputEvent, window, cx| match event {
                    InputEvent::PressEnter { shift: false, .. } => {
                        this.send(SendMode::Prompt, window, cx)
                    }
                    InputEvent::Change if this.composer_error.is_some() => {
                        this.composer_error = None;
                        cx.notify();
                    }
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &rename_input,
                window,
                |this, _, event: &InputEvent, window, cx| {
                    if let InputEvent::PressEnter { .. } = event {
                        this.commit_rename(window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &steer_input,
                window,
                |this, _, event: &InputEvent, window, cx| {
                    if let InputEvent::PressEnter { .. } = event {
                        this.send_steer(window, cx);
                    }
                },
            ),
        ];
        OmpPanel {
            workspace,
            dialog_fields: HashMap::new(),
            search_input,
            composer_input,
            composer_error: None,
            path_input,
            rename_input,
            renaming: false,
            steer_input,
            steering: None,
            dialog: None,
            dialog_sub: None,
            settings: None,
            settings_sub: None,
            providers: None,
            providers_sub: None,
            transcript_scroll: ScrollHandle::new(),
            list_scroll: ScrollHandle::new(),
            expanded: HashSet::new(),
            markdown: HashMap::new(),
            shown: None,
            _subscriptions: subscriptions,
        }
    }

    fn selected_id(&self, cx: &App) -> Option<String> {
        self.workspace.read(cx).selected.clone()
    }

    /// Sends the composer's text: a prompt, or while a turn runs a steer (the
    /// default) or a follow-up. Refused text stays in the box.
    pub(super) fn send(&mut self, mode: SendMode, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.selected_id(cx) else {
            return;
        };
        let text = self.composer_input.read(cx).value().to_string();
        if let Err(error) = composer::validate(&text) {
            self.composer_error = composer::error_text(error);
            cx.notify();
            return;
        }
        let busy = self
            .workspace
            .read(cx)
            .session(&id)
            .is_some_and(|session| session.busy());
        let mode = match mode {
            SendMode::Prompt if busy => SendMode::Steer,
            mode => mode,
        };
        self.composer_error = None;
        self.composer_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.workspace
            .update(cx, |workspace, cx| workspace.send(&id, text, mode, cx));
        self.transcript_scroll.scroll_to_bottom();
        cx.notify();
    }

    pub(super) fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.selected_id(cx) {
            self.workspace
                .update(cx, |workspace, cx| workspace.stop(&id, cx));
        }
    }

    /// Puts a message of the shown session that did not reach omp back into
    /// the composer, ahead of anything typed since.
    fn restore_unsent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.selected_id(cx) else {
            return;
        };
        if !self.workspace.read(cx).has_unsent(&id) {
            return;
        }
        let Some(text) = self
            .workspace
            .update(cx, |workspace, _| workspace.take_unsent(&id))
        else {
            return;
        };
        let typed = self.composer_input.read(cx).value().to_string();
        let value = if typed.trim().is_empty() {
            text
        } else {
            format!("{text}\n\n{typed}")
        };
        self.composer_input
            .update(cx, |input, cx| input.set_value(value, window, cx));
    }

    pub(super) fn open_dialog(
        &mut self,
        purpose: DialogPurpose,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let workspace = self.workspace.clone();
        let restoring = match &purpose {
            DialogPurpose::Restore { session_id, .. } => Some(session_id.clone()),
            DialogPurpose::New => None,
        };
        let dialog = cx.new(|cx| NewSessionDialog::new(workspace, purpose, window, cx));
        let subscription = cx.subscribe_in(
            &dialog,
            window,
            move |this, _, event: &NewSessionDialogEvent, window, cx| {
                this.dialog = None;
                // A message that waited for a model nobody picked comes back
                // (after a pick it was sent already: nothing waits).
                if let Some(id) = &restoring {
                    this.workspace
                        .update(cx, |workspace, cx| workspace.drop_pending(id, cx));
                }
                this.composer_input
                    .update(cx, |input, cx| input.focus(window, cx));
                match event {
                    NewSessionDialogEvent::Providers => this.open_providers(window, cx),
                    NewSessionDialogEvent::Settings => this.open_settings(window, cx),
                    NewSessionDialogEvent::Close => {}
                }
                cx.notify();
            },
        );
        self.dialog_sub = Some(subscription);
        self.dialog = Some(dialog);
        cx.notify();
    }

    pub(super) fn new_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_dialog(DialogPurpose::New, window, cx);
    }

    /// Opens omp's settings in place of the sessions: from the Settings
    /// button and from the red unsafe-approval-mode banner.
    pub(super) fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.is_some() {
            return;
        }
        let workspace = self.workspace.clone();
        let page = cx.new(|cx| OmpSettingsPage::new(workspace, window, cx));
        let subscription = cx.subscribe(&page, |this, _, event: &OmpSettingsEvent, cx| {
            match event {
                OmpSettingsEvent::Close => this.settings = None,
            }
            cx.notify();
        });
        self.settings_sub = Some(subscription);
        self.settings = Some(page);
        cx.notify();
    }

    /// Opens the providers and models page in place of the sessions.
    pub(super) fn open_providers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.providers.is_some() {
            return;
        }
        let workspace = self.workspace.clone();
        let page = cx.new(|cx| OmpProvidersPage::new(workspace, window, cx));
        let subscription = cx.subscribe(&page, |this, _, event: &OmpProvidersEvent, cx| {
            match event {
                OmpProvidersEvent::Close => this.providers = None,
            }
            cx.notify();
        });
        self.providers_sub = Some(subscription);
        self.providers = Some(page);
        cx.notify();
    }

    pub(super) fn toggle(&mut self, key: String, cx: &mut Context<Self>) {
        if !self.expanded.remove(&key) {
            self.expanded.insert(key);
        }
        cx.notify();
    }

    /// Keeps the end of a growing transcript in view, unless the user
    /// scrolled up to read; a newly shown session starts at its end.
    fn follow_output(&mut self, id: &str, rows: usize, tail: usize) {
        let changed_session = self.shown.as_ref().is_none_or(|(shown, ..)| shown != id);
        if changed_session {
            self.markdown.clear();
            self.expanded.clear();
            self.renaming = false;
            self.steering = None;
            self.transcript_scroll.scroll_to_bottom();
        } else if self
            .shown
            .as_ref()
            .is_some_and(|(_, old_rows, old_tail)| (*old_rows, *old_tail) != (rows, tail))
        {
            let offset = self.transcript_scroll.offset();
            let max = self.transcript_scroll.max_offset();
            if f32::from(max.y + offset.y) <= FOLLOW_SLACK {
                self.transcript_scroll.scroll_to_bottom();
            }
        }
        self.shown = Some((id.to_owned(), rows, tail));
    }

    fn header(&self, workspace: &OmpWorkspace, id: &str, panel: &Entity<OmpPanel>) -> Option<Div> {
        let session = workspace.session(id)?;
        let title = workspace
            .title(id)
            .map(str::to_owned)
            .unwrap_or_else(|| tr("omp.list.untitled"));
        let detail = match &session.model {
            Some(model) => format!("{model} · {}", session.cwd.display()),
            None => session.cwd.display().to_string(),
        };
        let closer = panel.clone();
        let close_id = id.to_owned();
        Some(
            h_flex()
                .debug_selector(|| HEADER_TAG.into())
                .w_full()
                .h(px(HEADER_HEIGHT))
                .flex_none()
                .px(px(16.))
                .gap(px(8.))
                .items_center()
                .border_b_1()
                .border_color(theme::border())
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .truncate()
                                .text_size(px(15.))
                                .font_weight(FontWeight::BOLD)
                                .child(title),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(px(12.))
                                .text_color(theme::text_muted())
                                .child(detail),
                        ),
                )
                .children(self.action_menu(workspace, id, panel))
                .child(
                    Button::new("omp-close-session")
                        .ghost()
                        .small()
                        .icon(IconName::X)
                        .tooltip(tr("omp.session.close"))
                        .disabled(session.closing())
                        .on_click(move |_, _, cx| {
                            closer.update(cx, |this, cx| {
                                this.workspace
                                    .update(cx, |workspace, cx| workspace.close(&close_id, cx))
                            })
                        }),
                ),
        )
    }

    /// The crash banner with Restart, or why opening failed.
    fn session_banner(
        &self,
        workspace: &OmpWorkspace,
        id: &str,
        panel: &Entity<OmpPanel>,
    ) -> Option<Div> {
        let session = workspace.session(id)?;
        let (text, detail, action) = match &session.phase {
            Phase::Ready => return None,
            Phase::Opening => (tr("omp.session.opening"), Vec::new(), None),
            Phase::Crashed { stderr } => (
                tr("omp.session.crashed"),
                stderr.clone(),
                Some(tr("omp.session.restart")),
            ),
            Phase::Failed(message) => (message.clone(), Vec::new(), Some(tr("common.retry"))),
        };
        let failed = action.is_some();
        let restarter = panel.clone();
        let restart_id = id.to_owned();
        Some(
            h_flex()
                .w_full()
                .flex_none()
                .mx(px(16.))
                .mt(px(8.))
                .px(px(12.))
                .py(px(8.))
                .gap(px(12.))
                .items_center()
                .rounded(px(8.))
                .bg(if failed {
                    theme::red_tint()
                } else {
                    theme::surface_raised()
                })
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap(px(2.))
                        .child(div().text_size(px(13.)).child(text))
                        .children(detail.into_iter().map(|line| {
                            div()
                                .truncate()
                                .font_family("monospace")
                                .text_size(px(11.))
                                .text_color(theme::text_muted())
                                .child(line)
                        })),
                )
                .when_some(action, |banner, action| {
                    banner.child(Button::new("omp-restart").small().label(action).on_click(
                        move |_, _, cx| {
                            restarter.update(cx, |this, cx| {
                                this.workspace
                                    .update(cx, |workspace, cx| workspace.restart(&restart_id, cx))
                            })
                        },
                    ))
                }),
        )
    }

    fn panel_banners(&self, workspace: &OmpWorkspace, panel: &Entity<OmpPanel>) -> Vec<AnyElement> {
        let mut banners = Vec::new();
        if workspace.quit == QuitPhase::Closing {
            banners.push(
                h_flex()
                    .w_full()
                    .flex_none()
                    .px(px(16.))
                    .py(px(8.))
                    .gap(px(8.))
                    .items_center()
                    .bg(theme::surface_raised())
                    .child(app_ui_kit::spinner::spinner(12.))
                    .child(div().text_size(px(13.)).child(tr("omp.quit.closing")))
                    .into_any_element(),
            );
        }
        if let Some(mode) = &workspace.unsafe_mode {
            let settings = panel.clone();
            banners.push(
                h_flex()
                    .w_full()
                    .flex_none()
                    .px(px(16.))
                    .py(px(10.))
                    .gap(px(12.))
                    .items_center()
                    .bg(theme::red())
                    .text_color(theme::white())
                    .child(icon(IconName::TriangleAlert, 16., theme::white()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(13.))
                            .child(unsafe_banner(mode)),
                    )
                    .child(
                        Button::new("omp-unsafe-settings")
                            .small()
                            .label(tr("common.settings"))
                            .on_click(move |_, window, cx| {
                                settings.update(cx, |this, cx| this.open_settings(window, cx))
                            }),
                    )
                    .into_any_element(),
            );
        }
        if let Some(setting) = &workspace.unasked_rules {
            let settings = panel.clone();
            banners.push(
                h_flex()
                    .w_full()
                    .flex_none()
                    .px(px(16.))
                    .py(px(10.))
                    .gap(px(12.))
                    .items_center()
                    .bg(theme::red())
                    .text_color(theme::white())
                    .child(icon(IconName::TriangleAlert, 16., theme::white()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(13.))
                            .child(unasked_banner(setting, workspace.bridge_model.switch_on())),
                    )
                    .child(
                        Button::new("omp-unasked-settings")
                            .small()
                            .label(tr("common.settings"))
                            .on_click(move |_, window, cx| {
                                settings.update(cx, |this, cx| this.open_settings(window, cx))
                            }),
                    )
                    .into_any_element(),
            );
        }
        if let Some(cause) = workspace.no_model {
            // A new profile is fixed on the providers page; enabledModels
            // that matches nothing is fixed in the settings.
            let enabled = cause == ::omp::NoModelCause::EnabledModels;
            let providers = panel.clone();
            banners.push(
                h_flex()
                    .w_full()
                    .flex_none()
                    .px(px(16.))
                    .py(px(8.))
                    .gap(px(12.))
                    .items_center()
                    .bg(theme::red_tint())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(13.))
                            .child(tr(if enabled {
                                "omp.banner.no_enabled_models"
                            } else {
                                "omp.banner.no_model"
                            })),
                    )
                    .child(
                        Button::new("omp-no-model-providers")
                            .small()
                            .label(tr(if enabled {
                                "common.settings"
                            } else {
                                "omp.providers.button"
                            }))
                            .on_click(move |_, window, cx| {
                                providers.update(cx, |this, cx| {
                                    if enabled {
                                        this.open_settings(window, cx)
                                    } else {
                                        this.open_providers(window, cx)
                                    }
                                })
                            }),
                    )
                    .into_any_element(),
            );
        }
        if let Some(notice) = &workspace.notice {
            let dismiss = panel.clone();
            banners.push(
                h_flex()
                    .w_full()
                    .flex_none()
                    .px(px(16.))
                    .py(px(8.))
                    .gap(px(8.))
                    .items_center()
                    .bg(theme::red_tint())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(13.))
                            .child(notice.clone()),
                    )
                    .child(
                        Button::new("omp-dismiss-notice")
                            .ghost()
                            .small()
                            .icon(IconName::X)
                            .on_click(move |_, _, cx| {
                                dismiss.update(cx, |this, cx| {
                                    this.workspace
                                        .update(cx, |workspace, cx| workspace.dismiss_notice(cx))
                                })
                            }),
                    )
                    .into_any_element(),
            );
        }
        banners
    }

    fn empty_state(&self, panel: &Entity<OmpPanel>) -> Div {
        let starter = panel.clone();
        v_flex()
            .flex_1()
            .min_h_0()
            .items_center()
            .justify_center()
            .gap(px(12.))
            .px(px(24.))
            .child(
                div()
                    .text_center()
                    .text_size(px(13.))
                    .text_color(theme::text_muted())
                    .child(tr("omp.session.empty")),
            )
            .child(
                Button::new("omp-empty-new")
                    .primary()
                    .label(tr("omp.list.new"))
                    .on_click(move |_, window, cx| {
                        starter.update(cx, |this, cx| this.new_session(window, cx))
                    }),
            )
    }
}

fn centered(text: String) -> Div {
    v_flex()
        .flex_1()
        .min_h_0()
        .items_center()
        .justify_center()
        .px(px(24.))
        .text_center()
        .text_size(px(13.))
        .text_color(theme::text_muted())
        .child(text)
}

fn list_width(window_width: f32) -> f32 {
    (window_width * LIST_SHARE).clamp(LIST_MIN_WIDTH, LIST_MAX_WIDTH)
}

impl Render for OmpPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.workspace.read(cx).status == Status::Idle {
            let workspace = self.workspace.clone();
            cx.defer(move |cx| workspace.update(cx, |workspace, cx| workspace.ensure_started(cx)));
        }
        if let Some(providers) = self.providers.clone() {
            return h_flex()
                .debug_selector(|| PANEL_TAG.into())
                .relative()
                .flex_1()
                .w_full()
                .min_w_0()
                .h_full()
                .child(providers)
                .into_any_element();
        }
        if let Some(settings) = self.settings.clone() {
            return h_flex()
                .debug_selector(|| PANEL_TAG.into())
                .relative()
                .flex_1()
                .w_full()
                .min_w_0()
                .h_full()
                .child(settings)
                .into_any_element();
        }
        let panel = cx.entity();
        self.prepare_dialog_fields(window, cx);
        let workspace_entity = self.workspace.clone();
        let workspace = workspace_entity.read(cx);
        let width = list_width(f32::from(window.viewport_size().width));
        let query = self.search_input.read(cx).value().to_string();
        let list = self.sessions_column(workspace, &query, width, &panel, cx);
        let mut column = v_flex()
            .debug_selector(|| SESSION_TAG.into())
            .flex_1()
            .min_w_0()
            .h_full()
            .children(self.panel_banners(workspace, &panel));
        column = match &workspace.status {
            Status::Setup(problem) => column.child(self.setup_card(problem, &panel)),
            Status::Idle | Status::Locating => column.child(centered(tr("omp.setup.locating"))),
            Status::Ready => match workspace.selected.clone() {
                Some(id) if workspace.session(&id).is_some() => {
                    let session = workspace.session(&id).expect("checked above");
                    let busy = session.busy();
                    let rows = session.transcript.rows();
                    let tail = match rows.last() {
                        Some(state::omp::Row::Assistant { text, thinking, .. }) => {
                            text.len() + thinking.as_ref().map_or(0, String::len)
                        }
                        Some(state::omp::Row::Tool { output, .. }) => {
                            output.as_ref().map_or(0, String::len)
                        }
                        _ => 0,
                    };
                    let row_count = rows.len();
                    self.follow_output(&id, row_count, tail);
                    column
                        .children(self.header(workspace, &id, &panel))
                        .children(self.rename_bar(&panel))
                        .children(self.session_banner(workspace, &id, &panel))
                        .child(self.transcript(workspace, &id, &panel, cx))
                        .children(self.subagents_panel(workspace, &id, &panel, cx))
                        .children(self.approvals(workspace, &id, &panel))
                        .child(self.composer(busy, &panel))
                }
                _ => column.child(self.empty_state(&panel)),
            },
        };
        h_flex()
            .debug_selector(|| PANEL_TAG.into())
            .relative()
            .flex_1()
            .w_full()
            .min_w_0()
            .h_full()
            .rounded(px(10.))
            .bg(theme::surface())
            .overflow_hidden()
            .child(list)
            .child(div().w(px(1.)).h_full().flex_none().bg(theme::border()))
            .child(column)
            .children(self.action_picker(workspace, &panel))
            .children(self.dialog.clone())
            .into_any_element()
    }
}
