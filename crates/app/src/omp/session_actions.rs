//! The action bar under a session's header (fork, branch, tree, compact,
//! hand off, export, rename) and the picker Branch and Tree choose an entry
//! in. Fork, branch and handoff may leave the child on a session file with
//! another id: that session is never kept in the child that made it. The old
//! child is closed and the new id is opened through the host like any other
//! session, so the host's checks (lease, working folder, the Teams bridge's
//! approval pin) apply to it.

use std::path::PathBuf;

use ::omp::{Event, RpcError};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use serde_json::{Value, json};
use state::omp::{Outcome, Picker, PickerRow, SessionAction, branch_rows, outcome, tree_rows};

use super::ACTIONS_TAG;
use super::panel::OmpPanel;
use super::workspace::{CLOSE_GRACE, OmpSession, OmpWorkspace};
use crate::i18n::{tr, tr_with};
use crate::runtime;
use crate::theme::{self, ElevatedSurface as _};

const CARD_WIDTH: f32 = 520.;
const CARD_MARGIN: f32 = 24.;
const LIST_MAX_HEIGHT: f32 = 360.;
const INDENT: f32 = 14.;
const BACKDROP_OPACITY: f32 = 0.45;
const BAR_ACTIONS: [SessionAction; 7] = [
    SessionAction::Fork,
    SessionAction::Branch,
    SessionAction::Tree,
    SessionAction::Compact,
    SessionAction::Handoff,
    SessionAction::Export,
    SessionAction::Rename,
];

/// What an action needs besides itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionArg {
    None,
    /// The entry Branch or Tree goes to.
    Entry(String),
    /// The new name of Rename.
    Name(String),
}

fn label(action: SessionAction) -> String {
    tr(match action {
        SessionAction::Fork => "omp.actions.fork",
        SessionAction::Branch => "omp.actions.branch",
        SessionAction::Tree => "omp.actions.tree",
        SessionAction::Compact => "omp.actions.compact",
        SessionAction::Handoff => "omp.actions.handoff",
        SessionAction::Export => "omp.actions.export",
        SessionAction::Rename => "omp.actions.rename",
    })
}

fn hint(action: SessionAction) -> String {
    tr(match action {
        SessionAction::Fork => "omp.actions.fork_hint",
        SessionAction::Branch => "omp.actions.branch_hint",
        SessionAction::Tree => "omp.actions.tree_hint",
        SessionAction::Compact => "omp.actions.compact_hint",
        SessionAction::Handoff => "omp.actions.handoff_hint",
        SessionAction::Export => "omp.actions.export_hint",
        SessionAction::Rename => "omp.actions.rename_hint",
    })
}

fn notice(session: &mut OmpSession, level: &str, text: String) {
    session.transcript.apply(&Event::Notice {
        level: level.to_owned(),
        message: text,
    });
}

/// Where Export writes: the user's downloads folder, never the project.
fn export_path(session_id: &str) -> PathBuf {
    export_path_in(&crate::downloads::downloads_directory(), session_id)
}

/// The first free `omp-session-<id12>.html`, then `-1`, `-2`, ... A file or
/// directory that is already there, including a dangling link, is left as it is.
fn export_path_in(dir: &std::path::Path, session_id: &str) -> PathBuf {
    let short: String = session_id
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(12)
        .collect();
    let named = |n: u32| {
        let suffix = if n == 0 {
            String::new()
        } else {
            format!("-{n}")
        };
        dir.join(format!("omp-session-{short}{suffix}.html"))
    };
    for n in 0..1000 {
        match named(n).symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return named(n),
            Err(_) => return named(0),
            Ok(_) => {}
        }
    }
    named(0)
}

impl OmpWorkspace {
    /// Adds a line to the session's transcript.
    pub(super) fn session_notice(
        &mut self,
        id: &str,
        level: &str,
        text: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(session) = self.session_mut(id) {
            notice(session, level, text);
            cx.notify();
        }
    }

    /// Runs `action` on session `id` if the session allows it now (spec
    /// 7.4: the actions that change the conversation wait for an idle
    /// session). Its outcome shows in the panel when omp answers.
    pub fn run_action(
        &mut self,
        id: &str,
        action: SessionAction,
        arg: ActionArg,
        cx: &mut Context<Self>,
    ) {
        let demo = self.is_demo();
        let Some(session) = self.session_mut(id) else {
            return;
        };
        if session.closing() || !session.actions.begin(action, session.busy()) {
            return;
        }
        let client = session.handle.as_ref().map(|handle| handle.client.clone());
        let (command, params) = match (action, &arg) {
            (SessionAction::Fork, _) => ("fork", json!({})),
            (SessionAction::Branch, ActionArg::Entry(entry)) => {
                ("branch", json!({ "entryId": entry }))
            }
            (SessionAction::Tree, ActionArg::Entry(entry)) => {
                ("navigate_tree", json!({ "entryId": entry }))
            }
            (SessionAction::Compact, _) => ("compact", json!({})),
            (SessionAction::Handoff, _) => ("handoff", json!({})),
            (SessionAction::Export, _) => (
                "export_html",
                json!({ "outputPath": export_path(id).display().to_string() }),
            ),
            (SessionAction::Rename, ActionArg::Name(name)) => {
                ("set_session_name", json!({ "name": name }))
            }
            _ => {
                session.actions.finish();
                return;
            }
        };
        if demo {
            self.demo_action(id, action, &arg, cx);
            return;
        }
        let Some(client) = client else {
            session.actions.finish();
            notice(session, "error", tr("omp.actions.not_live"));
            cx.notify();
            return;
        };
        // A new session file may follow: ask which id the child is on.
        let moves = matches!(
            action,
            SessionAction::Fork | SessionAction::Branch | SessionAction::Handoff
        );
        let work = runtime::spawn(async move {
            let reply = client.request(command, params).await;
            let state = match (&reply, moves) {
                (Ok(_), true) => client.request("get_state", Value::Null).await.ok(),
                _ => None,
            };
            (reply, state)
        });
        let id = id.to_owned();
        cx.spawn(async move |this, cx| {
            let Ok((reply, state)) = work.await else {
                return;
            };
            this.update(cx, |this, cx| {
                this.finished(&id, action, &arg, reply, state, cx);
                this.changed(cx);
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn finished(
        &mut self,
        id: &str,
        action: SessionAction,
        arg: &ActionArg,
        reply: Result<Value, RpcError>,
        state: Option<Value>,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.session_mut(id) else {
            return;
        };
        let data = match reply {
            Ok(data) => {
                session.actions.finish();
                data
            }
            Err(RpcError::Command { code, message }) => {
                session.actions.refused(code.as_deref());
                notice(
                    session,
                    "error",
                    tr_with("omp.error.omp", &[("error", message.as_str())]),
                );
                return;
            }
            Err(error) => {
                session.actions.finish();
                notice(
                    session,
                    "error",
                    tr_with("omp.error.omp", &[("error", error.to_string().as_str())]),
                );
                return;
            }
        };
        match outcome(action, id, &data, state.as_ref()) {
            Outcome::Cancelled => {}
            Outcome::Reload { composer } => self.reload_transcript(id, composer, None, cx),
            Outcome::Compacted { tokens_before } => {
                let text = match tokens_before {
                    Some(tokens) => tr_with(
                        "omp.actions.compacted",
                        &[("tokens", tokens.to_string().as_str())],
                    ),
                    None => tr("omp.actions.compacted_plain"),
                };
                self.reload_transcript(id, None, Some(text), cx);
            }
            Outcome::Switch {
                session_id,
                composer,
            } => self.switch_session(id, session_id, composer, cx),
            Outcome::Unknown => {
                // The child is on a session this panel cannot name: it is
                // closed, and the new file shows in the list on the next scan.
                self.notice = Some(tr("omp.actions.moved_unknown"));
                self.close(id, cx);
            }
            Outcome::Exported { path } => {
                notice(
                    session,
                    "info",
                    tr_with("omp.actions.exported", &[("path", path.as_str())]),
                );
            }
            Outcome::Renamed => {
                if let ActionArg::Name(name) = arg {
                    session.name = Some(name.clone());
                }
                self.rescan(cx);
            }
        }
    }

    /// Reads the transcript again (the conversation changed in place), puts
    /// `composer` back in the message box and shows `then` as a notice.
    fn reload_transcript(
        &mut self,
        id: &str,
        composer: Option<String>,
        then: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(client) = self
            .session(id)
            .and_then(|session| session.handle.as_ref().map(|handle| handle.client.clone()))
        else {
            return;
        };
        let work = runtime::spawn(async move { client.messages().await });
        let id = id.to_owned();
        cx.spawn(async move |this, cx| {
            let Ok(messages) = work.await else {
                return;
            };
            this.update(cx, |this, cx| {
                let Some(session) = this.session_mut(&id) else {
                    return;
                };
                match messages {
                    Ok(messages) => session.transcript.load_messages(&messages),
                    Err(error) => notice(
                        session,
                        "error",
                        tr_with(
                            "omp.error.transcript",
                            &[("error", error.to_string().as_str())],
                        ),
                    ),
                }
                if let Some(text) = then {
                    notice(session, "info", text);
                }
                if composer.is_some() {
                    session.unsent = composer;
                }
                this.changed(cx);
            })
            .ok();
        })
        .detach();
    }

    /// The child of `old` is on session `new` now. It is closed, then `new`
    /// is opened by the host like a session from the list.
    fn switch_session(
        &mut self,
        old: &str,
        new: String,
        composer: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.session_mut(old) else {
            return;
        };
        let cwd = session.cwd.clone();
        let handle = session.handle.clone();
        // Its end is not a crash, and it leaves the open list.
        session.closing = true;
        let closed = runtime::spawn(async move {
            if let Some(handle) = handle {
                handle.client.close_shared(CLOSE_GRACE).await;
            }
        });
        cx.spawn(async move |this, cx| {
            // The child holds the new file's lease until it is gone.
            let _ = closed.await;
            this.update(cx, |this, cx| {
                this.open(&new, cwd, cx);
                if let (Some(text), Some(session)) = (composer, this.session_mut(&new)) {
                    session.unsent = Some(text);
                }
                this.changed(cx);
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Opens the entry picker of Branch or Tree and reads its rows.
    pub fn open_picker(&mut self, id: &str, action: SessionAction, cx: &mut Context<Self>) {
        let demo = self.is_demo();
        let Some(session) = self.session_mut(id) else {
            return;
        };
        if !action.picks_entry() || !session.actions.enabled(action, session.busy()) {
            return;
        }
        session.actions.open_picker(action);
        if demo {
            session
                .actions
                .set_picker_rows(action, super::demo::picker_rows(action));
            cx.notify();
            return;
        }
        let Some(client) = session.handle.as_ref().map(|handle| handle.client.clone()) else {
            session
                .actions
                .fail_picker(action, tr("omp.actions.not_live"));
            cx.notify();
            return;
        };
        let work = runtime::spawn(async move {
            match action {
                SessionAction::Tree => client
                    .request("get_tree", Value::Null)
                    .await
                    .map(|tree| tree_rows(&tree)),
                _ => client
                    .request("get_branch_messages", Value::Null)
                    .await
                    .map(|answer| branch_rows(&answer["messages"])),
            }
        });
        let id = id.to_owned();
        cx.spawn(async move |this, cx| {
            let Ok(rows) = work.await else {
                return;
            };
            this.update(cx, |this, cx| {
                if let Some(session) = this.session_mut(&id) {
                    match rows {
                        Ok(rows) => session.actions.set_picker_rows(action, rows),
                        Err(error) => session.actions.fail_picker(action, error.to_string()),
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub fn close_picker(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(session) = self.session_mut(id) {
            session.actions.close_picker();
            cx.notify();
        }
    }

    /// Demo mode: nothing leaves the app. Fork and branch open another
    /// canned session, the rest only show their outcome.
    fn demo_action(
        &mut self,
        id: &str,
        action: SessionAction,
        arg: &ActionArg,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.session_mut(id) else {
            return;
        };
        session.actions.finish();
        match action {
            SessionAction::Fork | SessionAction::Branch | SessionAction::Handoff => {
                let cwd = session.cwd.clone();
                let new = uuid::Uuid::new_v4().to_string();
                self.sessions.push(super::demo::history_session(&new, cwd));
                self.selected = Some(new);
            }
            SessionAction::Tree => {
                notice(session, "info", tr("omp.actions.demo_tree"));
            }
            SessionAction::Compact => {
                notice(
                    session,
                    "info",
                    tr_with("omp.actions.compacted", &[("tokens", "84210")]),
                );
            }
            SessionAction::Export => {
                notice(
                    session,
                    "info",
                    tr_with(
                        "omp.actions.exported",
                        &[("path", "~/Downloads/omp-session.html")],
                    ),
                );
            }
            SessionAction::Rename => {
                if let ActionArg::Name(name) = arg {
                    session.name = Some(name.clone());
                }
            }
        }
        self.changed(cx);
    }
}

impl OmpPanel {
    /// The actions menu in the session header, in the place of a row of
    /// buttons: a row would take height from the transcript.
    pub(super) fn action_menu(
        &self,
        workspace: &OmpWorkspace,
        id: &str,
        panel: &Entity<OmpPanel>,
    ) -> Option<Div> {
        let session = workspace.session(id)?;
        let usable = session.live() && !session.closing() || workspace.is_demo();
        let busy = session.busy();
        let states: Vec<(SessionAction, bool)> = BAR_ACTIONS
            .into_iter()
            .map(|action| (action, usable && session.actions.enabled(action, busy)))
            .collect();
        let working = session.actions.running().is_some();
        let panel = panel.clone();
        Some(
            div().debug_selector(|| ACTIONS_TAG.into()).child(
                Button::new("omp-actions")
                    .ghost()
                    .small()
                    .icon(if working {
                        IconName::Clock
                    } else {
                        IconName::Ellipsis
                    })
                    .tooltip(tr("omp.actions.menu"))
                    .dropdown_menu(move |menu, _, _| {
                        states.iter().fold(menu, |menu, (action, enabled)| {
                            let action = *action;
                            let runner = panel.clone();
                            menu.item(
                                PopupMenuItem::new(label(action))
                                    .disabled(!enabled)
                                    .on_click(move |_, window, cx| {
                                        runner.update(cx, |this, cx| {
                                            this.start_action(action, window, cx)
                                        })
                                    }),
                            )
                        })
                    }),
            ),
        )
    }

    /// The name field Rename opens under the header.
    pub(super) fn rename_bar(&self, panel: &Entity<OmpPanel>) -> Option<Div> {
        if !self.renaming {
            return None;
        }
        let saver = panel.clone();
        let canceller = panel.clone();
        Some(
            h_flex()
                .w_full()
                .flex_none()
                .px(px(16.))
                .py(px(6.))
                .gap(px(4.))
                .items_center()
                .border_b_1()
                .border_color(theme::border())
                .child(
                    div()
                        .flex_1()
                        .min_w(px(160.))
                        .child(Input::new(&self.rename_input)),
                )
                .child(
                    Button::new("omp-rename-save")
                        .small()
                        .primary()
                        .label(tr("omp.actions.rename_save"))
                        .on_click(move |_, window, cx| {
                            saver.update(cx, |this, cx| this.commit_rename(window, cx))
                        }),
                )
                .child(
                    Button::new("omp-rename-cancel")
                        .small()
                        .ghost()
                        .label(tr("common.cancel"))
                        .on_click(move |_, _, cx| {
                            canceller.update(cx, |this, cx| {
                                this.renaming = false;
                                cx.notify();
                            })
                        }),
                ),
        )
    }

    /// A click on a menu item: entry actions open their picker, Rename the
    /// name field, the rest run.
    pub(super) fn start_action(
        &mut self,
        action: SessionAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.workspace.read(cx).selected.clone() else {
            return;
        };
        match action {
            SessionAction::Branch | SessionAction::Tree => self
                .workspace
                .update(cx, |workspace, cx| workspace.open_picker(&id, action, cx)),
            SessionAction::Rename => {
                let title = self
                    .workspace
                    .read(cx)
                    .title(&id)
                    .map(str::to_owned)
                    .unwrap_or_default();
                self.rename_input.update(cx, |input, cx| {
                    input.set_value(title, window, cx);
                    input.focus(window, cx);
                });
                self.renaming = true;
                cx.notify();
            }
            _ => self.workspace.update(cx, |workspace, cx| {
                workspace.run_action(&id, action, ActionArg::None, cx)
            }),
        }
    }

    pub(super) fn commit_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.rename_input.read(cx).value().trim().to_owned();
        let Some(id) = self.workspace.read(cx).selected.clone() else {
            return;
        };
        self.renaming = false;
        if !name.is_empty() {
            self.workspace.update(cx, |workspace, cx| {
                workspace.run_action(&id, SessionAction::Rename, ActionArg::Name(name), cx)
            });
        }
        self.composer_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// The entry picker of Branch or Tree, over the panel.
    pub(super) fn action_picker(
        &self,
        workspace: &OmpWorkspace,
        panel: &Entity<OmpPanel>,
    ) -> Option<Stateful<Div>> {
        let id = workspace.selected.as_deref()?;
        let picker = workspace.session(id)?.actions.picker()?;
        let (title, body) = match picker {
            Picker::Loading(action) => (
                title_of(*action),
                div()
                    .py(px(12.))
                    .text_size(px(13.))
                    .text_color(theme::text_muted())
                    .child(tr("omp.actions.picker_loading"))
                    .into_any_element(),
            ),
            Picker::Failed { action, error } => (
                title_of(*action),
                div()
                    .py(px(12.))
                    .text_size(px(13.))
                    .text_color(theme::red_soft())
                    .child(tr_with(
                        "omp.actions.picker_failed",
                        &[("error", error.as_str())],
                    ))
                    .into_any_element(),
            ),
            Picker::Ready { action, rows } if rows.is_empty() => (
                title_of(*action),
                div()
                    .py(px(12.))
                    .text_size(px(13.))
                    .text_color(theme::text_muted())
                    .child(tr("omp.actions.picker_none"))
                    .into_any_element(),
            ),
            Picker::Ready { action, rows } => (
                title_of(*action),
                v_flex()
                    .id("omp-picker-list")
                    .max_h(px(LIST_MAX_HEIGHT))
                    .overflow_y_scrollbar()
                    .children(
                        rows.iter()
                            .enumerate()
                            .map(|(at, row)| picker_row(at, row, *action, id, panel)),
                    )
                    .into_any_element(),
            ),
        };
        let closer = panel.clone();
        let backdrop = panel.clone();
        let close_id = id.to_owned();
        let backdrop_id = id.to_owned();
        Some(
            div()
                .id("omp-picker-layer")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .id("omp-picker-backdrop")
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                        .bg(black().opacity(BACKDROP_OPACITY))
                        .occlude()
                        .on_click(move |_, _, cx| {
                            let id = backdrop_id.clone();
                            backdrop.update(cx, |this, cx| {
                                this.workspace
                                    .update(cx, |workspace, cx| workspace.close_picker(&id, cx))
                            })
                        }),
                )
                .child(
                    v_flex()
                        .id("omp-picker-card")
                        .w(px(CARD_WIDTH))
                        .max_w(relative(1.))
                        .max_h(relative(1.))
                        .m(px(CARD_MARGIN))
                        .p(px(16.))
                        .gap(px(8.))
                        .rounded(px(10.))
                        .dialog_surface()
                        .text_color(theme::text())
                        .occlude()
                        .child(
                            div()
                                .text_size(px(15.))
                                .font_weight(FontWeight::BOLD)
                                .child(title),
                        )
                        .child(body)
                        .child(
                            h_flex().w_full().justify_end().child(
                                Button::new("omp-picker-close")
                                    .label(tr("common.close"))
                                    .on_click(move |_, _, cx| {
                                        let id = close_id.clone();
                                        closer.update(cx, |this, cx| {
                                            this.workspace.update(cx, |workspace, cx| {
                                                workspace.close_picker(&id, cx)
                                            })
                                        })
                                    }),
                            ),
                        ),
                ),
        )
    }
}

fn title_of(action: SessionAction) -> String {
    tr(match action {
        SessionAction::Tree => "omp.actions.picker_tree",
        _ => "omp.actions.picker_branch",
    })
}

fn picker_row(
    at: usize,
    row: &PickerRow,
    action: SessionAction,
    session_id: &str,
    panel: &Entity<OmpPanel>,
) -> impl IntoElement {
    let chooser = panel.clone();
    let session_id = session_id.to_owned();
    let entry = row.entry_id.clone();
    h_flex()
        .id(SharedString::from(format!("omp-picker-row-{at}")))
        .w_full()
        .gap(px(8.))
        .pl(px(row.depth as f32 * INDENT + 6.))
        .pr(px(6.))
        .py(px(5.))
        .rounded(px(6.))
        .items_center()
        .cursor_pointer()
        .hover(|row| row.bg(theme::row_hover()))
        .text_size(px(13.))
        .child(div().flex_1().min_w_0().truncate().child(row.label.clone()))
        .when(row.current, |line| {
            line.child(
                div()
                    .flex_none()
                    .text_size(px(11.))
                    .text_color(theme::text_muted())
                    .child(tr("omp.actions.picker_current")),
            )
        })
        .on_click(move |_, _, cx| {
            let (id, entry) = (session_id.clone(), entry.clone());
            chooser.update(cx, |this, cx| {
                this.workspace.update(cx, |workspace, cx| {
                    workspace.close_picker(&id, cx);
                    workspace.run_action(&id, action, ActionArg::Entry(entry), cx)
                })
            })
        })
}

#[cfg(test)]
mod export_tests {
    use super::export_path_in;

    #[test]
    fn export_skips_existing_files_without_changing_them() {
        let dir = tempfile::tempdir().unwrap();
        let id = "01234567-89abcdef";
        let base = dir.path().join("omp-session-0123456789ab.html");
        assert_eq!(export_path_in(dir.path(), id), base);
        std::fs::write(&base, "previous export").unwrap();
        let first = dir.path().join("omp-session-0123456789ab-1.html");
        assert_eq!(export_path_in(dir.path(), id), first);
        std::fs::create_dir(&first).unwrap();
        assert_eq!(
            export_path_in(dir.path(), id),
            dir.path().join("omp-session-0123456789ab-2.html")
        );
        assert_eq!(std::fs::read_to_string(base).unwrap(), "previous export");
    }
}
