//! The session's subagents above the composer: one row each with its state,
//! its task and the tool it runs, a tail of its own transcript, Steer (a
//! message to it as its user) and Stop. omp sends their frames once the
//! panel subscribes with `set_subagent_subscription`; the model that builds
//! the rows is `state::omp::SubagentModel`.

use std::sync::Arc;

use ::omp::{Event, RpcClient};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use serde_json::{Value, json};
use state::omp::{SubagentRow, SubagentStatus, TailLine};

use super::SUBAGENTS_TAG;
use super::composer;
use super::panel::OmpPanel;
use super::workspace::OmpWorkspace;
use crate::i18n::{tr, tr_with};
use crate::runtime;
use crate::theme;
use crate::views::widgets::icon;

/// Which subagent frames omp forwards: its lifecycle, its progress and its
/// own session events (the tail shows what it says and runs).
const SUBSCRIPTION_LEVEL: &str = "events";
const LIST_MAX_HEIGHT: f32 = 200.;
const TAIL_MAX_HEIGHT: f32 = 120.;
const STATUS_ICON: f32 = 12.;
/// `expanded` key of the folded list.
const FOLDED: &str = "subagents:folded";

fn status_label(status: SubagentStatus) -> String {
    tr(match status {
        SubagentStatus::Pending => "omp.subagents.pending",
        SubagentStatus::Running => "omp.subagents.running",
        SubagentStatus::Completed => "omp.subagents.completed",
        SubagentStatus::Failed => "omp.subagents.failed",
        SubagentStatus::Aborted => "omp.subagents.aborted",
    })
}

fn status_icon(status: SubagentStatus) -> AnyElement {
    match status {
        SubagentStatus::Pending => {
            icon(IconName::Clock, STATUS_ICON, theme::amber()).into_any_element()
        }
        SubagentStatus::Running => app_ui_kit::spinner::spinner(STATUS_ICON).into_any_element(),
        SubagentStatus::Completed => {
            icon(IconName::Check, STATUS_ICON, theme::green()).into_any_element()
        }
        SubagentStatus::Failed => {
            icon(IconName::X, STATUS_ICON, theme::red_soft()).into_any_element()
        }
        SubagentStatus::Aborted => {
            icon(IconName::X, STATUS_ICON, theme::amber()).into_any_element()
        }
    }
}

impl OmpWorkspace {
    /// A new child's subagent frames: turns them on and reads the subagents
    /// already running (an omp that outlived a panel restart keeps them).
    pub(super) fn watch_subagents(
        &mut self,
        id: &str,
        client: Arc<RpcClient>,
        cx: &mut Context<Self>,
    ) {
        if self.is_demo() {
            return;
        }
        let Some(generation) = self.session(id).map(|session| session.generation) else {
            return;
        };
        let work = runtime::spawn(async move {
            client
                .request(
                    "set_subagent_subscription",
                    json!({ "level": SUBSCRIPTION_LEVEL }),
                )
                .await?;
            client.request("get_subagents", Value::Null).await
        });
        let id = id.to_owned();
        cx.spawn(async move |this, cx| {
            let Ok(answer) = work.await else {
                return;
            };
            this.update(cx, |this, cx| {
                // The answer of a child that has been replaced since is stale.
                let Some(session) = this
                    .session_mut(&id)
                    .filter(|session| session.generation == generation)
                else {
                    return;
                };
                match answer {
                    Ok(data) => {
                        if let Some(list) = data["subagents"].as_array() {
                            session.transcript.load_subagents(list);
                        }
                        cx.notify();
                    }
                    Err(error) => log::warn!("omp's subagents could not be read: {error}"),
                }
            })
            .ok();
        })
        .detach();
    }

    /// Reads the transcript of subagent `subagent`, for its tail.
    pub fn load_subagent_tail(&mut self, id: &str, subagent: &str, cx: &mut Context<Self>) {
        if self.is_demo() {
            return;
        }
        let Some(client) = self
            .session(id)
            .and_then(|session| session.handle.as_ref().map(|handle| handle.client.clone()))
        else {
            return;
        };
        let wanted = subagent.to_owned();
        let work = runtime::spawn(async move {
            client
                .request("get_subagent_messages", json!({ "subagentId": wanted }))
                .await
        });
        let (id, subagent) = (id.to_owned(), subagent.to_owned());
        cx.spawn(async move |this, cx| {
            let Ok(answer) = work.await else {
                return;
            };
            this.update(cx, |this, cx| {
                let Some(session) = this.session_mut(&id) else {
                    return;
                };
                match answer {
                    Ok(data) => {
                        if let Some(messages) = data["messages"].as_array() {
                            session
                                .transcript
                                .load_subagent_messages(&subagent, messages);
                        }
                        cx.notify();
                    }
                    // A subagent whose file omp no longer maps: its tail stays
                    // what the events built.
                    Err(error) => log::debug!("subagent {subagent}: {error}"),
                }
            })
            .ok();
        })
        .detach();
    }

    /// Sends `message` to the running subagent as its user.
    pub fn steer_subagent(
        &mut self,
        id: &str,
        subagent: &str,
        message: String,
        cx: &mut Context<Self>,
    ) {
        if self.is_demo() {
            self.session_notice(id, "info", tr("omp.subagents.demo_steered"), cx);
            return;
        }
        let Some(client) = self
            .session(id)
            .and_then(|session| session.handle.as_ref().map(|handle| handle.client.clone()))
        else {
            return;
        };
        let wanted = subagent.to_owned();
        self.subagent_command(
            id,
            client,
            "steer_subagent",
            json!({ "subagentId": wanted, "message": message }),
            cx,
        );
    }

    /// Hard-stops a running subagent. Its end arrives as a lifecycle frame.
    pub fn cancel_subagent(&mut self, id: &str, subagent: &str, cx: &mut Context<Self>) {
        if self.is_demo() {
            if let Some(session) = self.session_mut(id) {
                session.transcript.apply(&Event::from_frame(json!({
                    "type": "subagent_lifecycle",
                    "payload": { "id": subagent, "status": "aborted", "agent": "task" }
                })));
            }
            cx.notify();
            return;
        }
        let Some(client) = self
            .session(id)
            .and_then(|session| session.handle.as_ref().map(|handle| handle.client.clone()))
        else {
            return;
        };
        self.subagent_command(
            id,
            client,
            "cancel_subagent",
            json!({ "subagentId": subagent }),
            cx,
        );
    }

    /// One command to a subagent; a refusal shows as a notice.
    fn subagent_command(
        &mut self,
        id: &str,
        client: Arc<RpcClient>,
        command: &'static str,
        params: Value,
        cx: &mut Context<Self>,
    ) {
        let work = runtime::spawn(async move { client.request(command, params).await });
        let id = id.to_owned();
        cx.spawn(async move |this, cx| {
            let Ok(answer) = work.await else {
                return;
            };
            this.update(cx, |this, cx| match answer {
                // `cancel_subagent` answers `cancelled: false` for one that
                // is not running any more: nothing to report.
                Ok(_) => {}
                Err(error) => this.session_notice(
                    &id,
                    "error",
                    tr_with(
                        "omp.subagents.failed_command",
                        &[("error", error.to_string().as_str())],
                    ),
                    cx,
                ),
            })
            .ok();
        })
        .detach();
    }
}

impl OmpPanel {
    /// The list of subagents, `None` while the session has none.
    pub(super) fn subagents_panel(
        &self,
        workspace: &OmpWorkspace,
        id: &str,
        panel: &Entity<OmpPanel>,
        cx: &App,
    ) -> Option<Div> {
        let session = workspace.session(id)?;
        let rows = session.transcript.subagents();
        if rows.is_empty() {
            return None;
        }
        let working = rows.iter().filter(|row| row.status.active()).count();
        let folded = self.expanded.contains(FOLDED);
        let toggler = panel.clone();
        let summary = if working > 0 {
            tr_with("omp.subagents.working", &[("count", &working.to_string())])
        } else {
            tr("omp.subagents.none_working")
        };
        let header = h_flex()
            .id("omp-subagents-header")
            .w_full()
            .gap(px(6.))
            .items_center()
            .cursor_pointer()
            .text_size(px(12.))
            .child(icon(
                if folded {
                    IconName::ChevronRight
                } else {
                    IconName::ChevronDown
                },
                12.,
                theme::text_muted(),
            ))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(tr("omp.subagents.title")),
            )
            .child(div().text_color(theme::text_muted()).child(summary))
            .on_click(move |_, _, cx| {
                toggler.update(cx, |this, cx| this.toggle(FOLDED.to_owned(), cx))
            });
        Some(
            v_flex()
                .debug_selector(|| SUBAGENTS_TAG.into())
                .flex_none()
                .mx(px(16.))
                .mt(px(8.))
                .px(px(12.))
                .py(px(8.))
                .gap(px(6.))
                .rounded(px(8.))
                .bg(theme::surface_raised())
                .child(header)
                .when(!folded, |card| {
                    card.child(
                        v_flex()
                            .id("omp-subagents-list")
                            .max_h(px(LIST_MAX_HEIGHT))
                            .overflow_y_scrollbar()
                            .gap(px(2.))
                            .children(rows.iter().map(|row| {
                                self.subagent_row(
                                    row,
                                    session.transcript.subagent_tail(&row.id),
                                    id,
                                    panel,
                                    cx,
                                )
                            })),
                    )
                }),
        )
    }

    fn subagent_row(
        &self,
        row: &SubagentRow,
        tail: &[TailLine],
        session_id: &str,
        panel: &Entity<OmpPanel>,
        cx: &App,
    ) -> Div {
        let key = format!("subagent:{}", row.id);
        let open = self.expanded.contains(&key);
        let steering = self.steering.as_deref() == Some(row.id.as_str());
        let toggler = panel.clone();
        let (toggle_session, toggle_id) = (session_id.to_owned(), row.id.clone());
        let header = h_flex()
            .id(SharedString::from(format!("omp-subagent-{}", row.id)))
            .gap(px(6.))
            .items_center()
            .cursor_pointer()
            .rounded(px(6.))
            .px(px(4.))
            .py(px(3.))
            .text_size(px(12.))
            .hover(|header| header.bg(theme::row_hover()))
            .child(icon(
                if open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                },
                12.,
                theme::text_muted(),
            ))
            .child(div().flex_none().child(status_icon(row.status)))
            .child(
                div()
                    .flex_none()
                    .max_w(px(140.))
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(row.id.clone()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(theme::text_muted())
                    .child(row.task.clone()),
            )
            .child(match &row.tool {
                Some(tool) => div()
                    .flex_none()
                    .max_w(px(120.))
                    .truncate()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_color(theme::text_soft())
                    .child(tool.clone()),
                None => div()
                    .flex_none()
                    .text_color(theme::text_faint())
                    .child(status_label(row.status)),
            })
            .on_click(move |_, _, cx| {
                let (session, subagent, key) =
                    (toggle_session.clone(), toggle_id.clone(), key.clone());
                toggler.update(cx, |this, cx| {
                    this.toggle(key.clone(), cx);
                    if this.expanded.contains(&key) {
                        this.workspace.update(cx, |workspace, cx| {
                            workspace.load_subagent_tail(&session, &subagent, cx)
                        });
                    }
                })
            });
        let actions = row.status.active().then(|| {
            let steerer = panel.clone();
            let stopper = panel.clone();
            let (steer_id, stop_session, stop_id) =
                (row.id.clone(), session_id.to_owned(), row.id.clone());
            h_flex()
                .flex_none()
                .gap(px(2.))
                .child(
                    Button::new(SharedString::from(format!("omp-steer-{}", row.id)))
                        .small()
                        .ghost()
                        .label(tr("omp.subagents.steer"))
                        .on_click(move |_, window, cx| {
                            let id = steer_id.clone();
                            steerer.update(cx, |this, cx| this.begin_steer(id, window, cx))
                        }),
                )
                .child(
                    Button::new(SharedString::from(format!("omp-stop-subagent-{}", row.id)))
                        .small()
                        .ghost()
                        .label(tr("omp.subagents.cancel"))
                        .on_click(move |_, _, cx| {
                            let (session, subagent) = (stop_session.clone(), stop_id.clone());
                            stopper.update(cx, |this, cx| {
                                this.workspace.update(cx, |workspace, cx| {
                                    workspace.cancel_subagent(&session, &subagent, cx)
                                })
                            })
                        }),
                )
        });
        let steer_box = steering.then(|| {
            let sender = panel.clone();
            let canceller = panel.clone();
            h_flex()
                .gap(px(4.))
                .pl(px(22.))
                .items_center()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Input::new(&self.steer_input)),
                )
                .child(
                    Button::new("omp-steer-send")
                        .small()
                        .primary()
                        .label(tr("common.send"))
                        .on_click(move |_, window, cx| {
                            sender.update(cx, |this, cx| this.send_steer(window, cx))
                        }),
                )
                .child(
                    Button::new("omp-steer-cancel")
                        .small()
                        .ghost()
                        .label(tr("common.cancel"))
                        .on_click(move |_, _, cx| {
                            canceller.update(cx, |this, cx| {
                                this.steering = None;
                                cx.notify();
                            })
                        }),
                )
        });
        let tail_view = open.then(|| {
            v_flex()
                .id(SharedString::from(format!("omp-subagent-tail-{}", row.id)))
                .max_h(px(TAIL_MAX_HEIGHT))
                .overflow_y_scrollbar()
                .ml(px(22.))
                .px(px(10.))
                .py(px(6.))
                .gap(px(4.))
                .rounded(px(6.))
                .bg(theme::code_surface())
                .text_size(px(12.))
                .when(tail.is_empty(), |view| {
                    view.child(
                        div()
                            .text_color(theme::text_faint())
                            .child(tr("omp.subagents.tail_empty")),
                    )
                })
                .children(tail.iter().map(|line| {
                    match line {
                        TailLine::Said(text) => {
                            div().text_color(theme::text_soft()).child(text.clone())
                        }
                        TailLine::Tool { name, summary } => h_flex()
                            .gap(px(6.))
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_color(theme::text_muted())
                            .child(div().flex_none().child(name.clone()))
                            .child(div().flex_1().min_w_0().truncate().child(summary.clone())),
                    }
                }))
        });
        v_flex()
            .w_full()
            .gap(px(4.))
            .child(
                h_flex()
                    .w_full()
                    .gap(px(4.))
                    .items_center()
                    .child(header.flex_1().min_w_0())
                    .children(actions),
            )
            .children(tail_view)
            .children(steer_box)
    }

    pub(super) fn begin_steer(
        &mut self,
        subagent: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.steer_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.steering = Some(subagent);
        self.steer_input
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Sends the steer box's text to the subagent it was opened for.
    pub(super) fn send_steer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(subagent), Some(id)) = (
            self.steering.clone(),
            self.workspace.read(cx).selected.clone(),
        ) else {
            return;
        };
        let text = self.steer_input.read(cx).value().to_string();
        if composer::validate(&text).is_err() {
            return;
        }
        self.steering = None;
        self.steer_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.workspace.update(cx, |workspace, cx| {
            workspace.steer_subagent(&id, &subagent, text, cx)
        });
        cx.notify();
    }
}
