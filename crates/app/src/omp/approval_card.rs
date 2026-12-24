//! Cards for the dialogs omp waits on, above the composer: tool approvals
//! with the choices omp offers (Allow once / Always for session / Deny, by
//! their labels in the request), choices, confirms and editable dialogs. A click answers
//! once; the card goes when it is answered, when omp cancels it (timeout) or
//! when the child ends. In a session the Teams bridge pins, and on any
//! approval that names a Teams tool, omp's "for this session" answer is not
//! offered: chat text is untrusted, so every call asks (a session-wide grant
//! on `bash` would let a later command read the bridge's token unasked).

use ::omp::{UiAnswer, UiRequest};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::Button;
use gpui_kit::component::{Sizable as _, h_flex, v_flex};
use gpui_kit::*;

use super::APPROVALS_TAG;
use super::dialog_fields::{Dialog, DialogFields};
use super::panel::OmpPanel;
use super::workspace::OmpWorkspace;
use crate::i18n::tr;
use crate::theme;
use crate::views::widgets::icon;

/// omp's name prefix for the tools of the Teams MCP server.
const TEAMS_TOOL_PREFIX: &str = "mcp__teams_";

/// omp's "Approve <tool> for this session" answer where it is not offered:
/// on every approval of a session the Teams bridge pins (`pinned`), and on
/// an approval that names a Teams tool (the tool itself, or a command line
/// that runs one). It would stop omp asking for the rest of the session.
fn is_withheld_session_grant(request: &UiRequest, option: &str, pinned: bool) -> bool {
    request.approval
        && option.to_ascii_lowercase().contains("session")
        && (pinned
            || option.contains(TEAMS_TOOL_PREFIX)
            || request
                .title
                .as_deref()
                .is_some_and(|title| title.contains(TEAMS_TOOL_PREFIX)))
}

/// The buttons of a request: its options as omp labels them, Yes/No for a
/// confirm, and Cancel for an approval that offers nothing to choose. In a
/// session the Teams bridge pins (`pinned`), and for a Teams tool, an
/// approval is offered without its "for this session" answer.
pub fn choices(request: &UiRequest, pinned: bool) -> Vec<(String, UiAnswer)> {
    match request.method.as_str() {
        "confirm" => vec![
            (tr("omp.approval.confirm"), UiAnswer::Confirmed(true)),
            (tr("omp.approval.decline"), UiAnswer::Confirmed(false)),
        ],
        _ if request.options.is_empty() => vec![(tr("common.cancel"), UiAnswer::Cancelled)],
        _ => request
            .options
            .iter()
            .filter(|option| !is_withheld_session_grant(request, option, pinned))
            .map(|option| (option.clone(), UiAnswer::Value(option.clone())))
            .collect(),
    }
}

#[derive(Hash, PartialEq, Eq, Clone)]
pub(super) struct DialogKey {
    session: String,
    generation: u64,
    request: String,
}

impl DialogKey {
    fn answer(&self, panel: &Entity<OmpPanel>, answer: UiAnswer, cx: &mut App) {
        let workspace = panel.read(cx).workspace.clone();
        workspace.update(cx, |workspace, cx| {
            if workspace
                .session(&self.session)
                .is_some_and(|session| session.generation == self.generation)
            {
                workspace.answer(&self.session, &self.request, answer, cx);
            }
        });
    }
}

impl OmpPanel {
    pub(super) fn prune_dialog_fields(&mut self, cx: &App) {
        let workspace = self.workspace.read(cx);
        self.dialog_fields.retain(|key, _| {
            workspace.session(&key.session).is_some_and(|session| {
                session.generation == key.generation
                    && session
                        .approvals
                        .pending()
                        .iter()
                        .any(|request| request.id == key.request)
            })
        });
    }
    pub(super) fn prepare_dialog_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = self.workspace.read(cx);
        let Some(session) = workspace
            .selected
            .as_deref()
            .and_then(|id| workspace.session(id))
        else {
            return;
        };
        let pending: Vec<_> = session
            .approvals
            .pending()
            .iter()
            .filter_map(|request| {
                if !matches!(request.method.as_str(), "input" | "editor" | "form" | "ask") {
                    return None;
                }
                let key = DialogKey {
                    session: session.id.clone(),
                    generation: session.generation,
                    request: request.id.clone(),
                };
                if self.dialog_fields.contains_key(&key) {
                    return None;
                }
                Some((key, Dialog::parse(request)?))
            })
            .collect();
        for (key, dialog) in pending {
            let fields = cx.new(|cx| DialogFields::new(dialog, window, cx));
            self.dialog_fields.insert(key, fields);
        }
    }

    pub(super) fn approvals(
        &self,
        workspace: &OmpWorkspace,
        id: &str,
        panel: &Entity<OmpPanel>,
    ) -> Option<Stateful<Div>> {
        let session = workspace.session(id)?;
        let pinned = session.pinned();
        let pending = session.approvals.pending();
        if pending.is_empty() {
            return None;
        }
        Some(
            v_flex()
                .debug_selector(|| APPROVALS_TAG.into())
                .id("omp-approvals")
                .max_h(relative(0.55))
                .overflow_y_scroll()
                .w_full()
                // Shrinks, and scrolls, before it pushes the composer out of a short window.
                .flex_shrink_1()
                .min_h_0()
                .px(px(16.))
                .pt(px(8.))
                .gap(px(8.))
                .children(pending.iter().map(|request| {
                    let key = DialogKey {
                        session: id.into(),
                        generation: session.generation,
                        request: request.id.clone(),
                    };
                    let fields = self.dialog_fields.get(&key).cloned();
                    card(request, key, panel, pinned, fields)
                })),
        )
    }
}

/// A button id unique to one request and one role, so two pending cards
/// never share a click target.
fn button_id(request_id: &str, role: &str) -> SharedString {
    SharedString::from(format!("omp-dialog-{request_id}-{role}"))
}

fn card(
    request: &UiRequest,
    key: DialogKey,
    panel: &Entity<OmpPanel>,
    pinned: bool,
    fields: Option<Entity<DialogFields>>,
) -> Stateful<Div> {
    let heading = if request.approval {
        tr("omp.approval.title")
    } else {
        tr("omp.approval.question")
    };
    let mut lines: Vec<String> = request
        .title
        .as_deref()
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    if let Some(message) = request.raw["message"].as_str() {
        lines.extend(message.lines().map(str::to_owned));
    }
    let buttons = if let Some(fields) = &fields {
        let (submit_fields, submit_key, submit_panel) =
            (fields.clone(), key.clone(), panel.clone());
        let (cancel_key, cancel_panel) = (key, panel.clone());
        let request_id = request.id.clone();
        vec![
            Button::new(button_id(&request_id, "submit"))
                .small()
                .label(tr("omp.approval.submit"))
                .on_click(move |_, _, cx| {
                    let answer = submit_fields.read(cx).submit(cx);
                    submit_key.answer(&submit_panel, answer, cx);
                }),
            Button::new(button_id(&request_id, "cancel"))
                .small()
                .label(tr("common.cancel"))
                .on_click(move |_, _, cx| {
                    cancel_key.answer(&cancel_panel, UiAnswer::Cancelled, cx)
                }),
        ]
    } else {
        let request_id = request.id.clone();
        choices(request, pinned)
            .into_iter()
            .enumerate()
            .map(|(index, (label, answer))| {
                let (answerer, key) = (panel.clone(), key.clone());
                Button::new(button_id(&request_id, &format!("choice-{index}")))
                    .small()
                    .label(label)
                    .on_click(move |_, _, cx| key.answer(&answerer, answer.clone(), cx))
            })
            .collect()
    };
    v_flex()
        .id(SharedString::from(format!("omp-dialog-{}", request.id)))
        .w_full()
        .px(px(12.))
        .py(px(10.))
        .gap(px(8.))
        .rounded(px(8.))
        .border_l(px(3.))
        .border_color(theme::amber())
        .bg(theme::surface_raised())
        .child(
            h_flex()
                .gap(px(6.))
                .items_center()
                .child(icon(IconName::TriangleAlert, 14., theme::amber()))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(13.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(heading),
                ),
        )
        .children(lines.into_iter().map(|line| {
            div()
                .w_full()
                .text_size(px(12.))
                .text_color(theme::text_soft())
                .child(line)
        }))
        .children(fields)
        .child(h_flex().w_full().flex_wrap().gap(px(8.)).children(buttons))
}

#[cfg(test)]
mod tests {
    use ::omp::{UiAnswer, UiRequest};
    use serde_json::json;

    use super::choices;

    fn request(method: &str, options: &[&str]) -> UiRequest {
        UiRequest {
            id: "r".into(),
            method: method.into(),
            title: None,
            options: options.iter().map(|o| (*o).to_owned()).collect(),
            approval: method == "select",
            tool_call_id: None,
            raw: json!({}),
        }
    }

    #[test]
    fn an_approval_offers_omps_own_choices_in_its_order() {
        let options = ["Approve", "Approve bash for this session", "Deny"];
        let choices = choices(&request("select", &options), false);
        let labels: Vec<_> = choices.iter().map(|(label, _)| label.as_str()).collect();
        assert_eq!(labels, options);
        assert_eq!(choices[2].1, UiAnswer::Value("Deny".into()));
    }

    #[test]
    fn the_session_grant_is_withheld_for_teams_tools_and_in_a_pinned_session() {
        let labels = |request: &UiRequest, pinned: bool| -> Vec<String> {
            choices(request, pinned)
                .into_iter()
                .map(|(label, _)| label)
                .collect()
        };
        let mut teams = request(
            "select",
            &[
                "Approve",
                "Approve mcp__teams_write_message for this session",
                "Deny",
            ],
        );
        teams.title = Some("Allow tool: mcp__teams_write_message".into());
        assert_eq!(labels(&teams, false), ["Approve", "Deny"]);
        // A command line that runs a Teams tool is a Teams approval too.
        let options = ["Approve", "Approve bash for this session", "Deny"];
        let mut shell = request("select", &options);
        shell.title = Some("Allow tool: bash\nCommand: mcp__teams_ping".into());
        assert_eq!(labels(&shell, false), ["Approve", "Deny"]);
        // Any other tool keeps omp's choices, outside a pinned session.
        let mut other = request("select", &options);
        other.title = Some("Allow tool: bash\nCommand: ls".into());
        assert_eq!(labels(&other, false), options);
        // Pinned by the bridge: no session-wide grant on any tool (a later
        // command could read the bridge's token unasked).
        assert_eq!(labels(&other, true), ["Approve", "Deny"]);
    }

    #[test]
    fn a_confirm_answers_yes_or_no_and_an_empty_select_can_be_cancelled() {
        let confirm = choices(&request("confirm", &[]), true);
        assert_eq!(confirm[0].1, UiAnswer::Confirmed(true));
        assert_eq!(confirm[1].1, UiAnswer::Confirmed(false));
        let empty = choices(&request("select", &[]), true);
        assert_eq!(empty[0].1, UiAnswer::Cancelled);
    }

    fn pending(id: &str, method: &str, options: &[&str]) -> UiRequest {
        UiRequest {
            id: id.into(),
            method: method.into(),
            title: Some(id.into()),
            options: options.iter().map(|option| (*option).to_owned()).collect(),
            approval: method == "select",
            tool_call_id: None,
            raw: json!({}),
        }
    }

    struct CardHost {
        panel: gpui_kit::Entity<super::super::panel::OmpPanel>,
    }

    impl gpui_kit::Render for CardHost {
        fn render(
            &mut self,
            window: &mut gpui_kit::Window,
            cx: &mut gpui_kit::Context<Self>,
        ) -> impl gpui_kit::IntoElement {
            let panel = self.panel.clone();
            self.panel.update(cx, |this, cx| {
                this.prepare_dialog_fields(window, cx);
                let workspace = this.workspace.clone();
                let id = workspace
                    .read(cx)
                    .selected
                    .clone()
                    .expect("selected session");
                let workspace = workspace.read(cx);
                this.approvals(&workspace, &id, &panel)
                    .expect("pending cards")
            })
        }
    }

    #[gpui_kit::test]
    fn two_pending_cards_have_distinct_button_ids_and_route_clicks(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::collections::HashSet;
        use std::sync::Arc;

        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{AppContext as _, Modifiers, Role};
        use store::Store;

        use crate::app_state::{AppState, Mode};

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::apply(cx);
        });
        let store = Arc::new(Store::open_in_memory().expect("in-memory store"));
        let mode = Mode {
            demo: true,
            ..Default::default()
        };
        let (host, cx) = cx.add_window_view(|window, cx| {
            let app = cx.new(|_| AppState::new(store, mode));
            let panel = cx.new(|cx| super::super::panel::OmpPanel::new(app, window, cx));
            panel.update(cx, |panel, cx| {
                panel.workspace.update(cx, |workspace, cx| {
                    let id = workspace.selected.clone().expect("selected session");
                    let session = workspace.session_mut(&id).expect("session");
                    session
                        .approvals
                        .push(pending("req-a", "select", &["Allow A"]));
                    session
                        .approvals
                        .push(pending("req-b", "select", &["Allow B"]));
                    session.approvals.push(pending("in-a", "input", &[]));
                    session.approvals.push(pending("in-b", "input", &[]));
                    cx.notify();
                });
            });
            CardHost { panel }
        });

        let buttons = cx.update(|window, cx| {
            window.render_frame(cx);
            gpui_kit::base::test_support::snapshots(window)
                .into_iter()
                .filter(|snap| snap.role() == Some(Role::Button))
                .collect::<Vec<_>>()
        });
        assert!(
            buttons.len() >= 6,
            "expected a choice, submit, and cancel on two cards, got {}",
            buttons.len()
        );
        let mut seen = HashSet::new();
        for button in &buttons {
            let id = button.path().last().expect("button id").to_string();
            assert!(seen.insert(id.clone()), "shared button id {id}");
        }
        let named = |request_id: &str, role: &str| {
            buttons.iter().any(|button| {
                let id = button.path().last().unwrap().to_string();
                id.contains(request_id) && id.contains(role)
            })
        };
        assert!(
            named("req-a", "choice-0"),
            "req-a choice id missing: {seen:?}"
        );
        assert!(
            named("req-b", "choice-0"),
            "req-b choice id missing: {seen:?}"
        );
        assert!(named("in-a", "submit"), "in-a submit id missing: {seen:?}");
        assert!(named("in-a", "cancel"), "in-a cancel id missing: {seen:?}");
        assert!(named("in-b", "submit"), "in-b submit id missing: {seen:?}");
        assert!(named("in-b", "cancel"), "in-b cancel id missing: {seen:?}");

        let click = |cx: &mut gpui_kit::VisualTestContext, request_id: &str, role: &str| {
            let button = cx.update(|window, app| {
                window.render_frame(app);
                gpui_kit::base::test_support::snapshots(window)
                    .into_iter()
                    .find(|snap| {
                        snap.role() == Some(Role::Button)
                            && snap.path().last().is_some_and(|id| {
                                let id = id.to_string();
                                id.contains(request_id) && id.contains(role)
                            })
                    })
                    .unwrap_or_else(|| panic!("no {role} button for {request_id}"))
            });
            cx.simulate_click(button.bounds().center(), Modifiers::default());
            cx.run_until_parked();
        };
        click(cx, "req-b", "choice-0");
        click(cx, "in-b", "cancel");
        let pending = cx.update(|_, app| {
            host.read(app)
                .panel
                .read(app)
                .workspace
                .read(app)
                .selected_session()
                .expect("selected session")
                .approvals
                .pending()
                .iter()
                .map(|request| request.id.clone())
                .collect::<Vec<_>>()
        });
        assert!(
            !pending.iter().any(|id| id == "req-b"),
            "click on req-b answered another card: {pending:?}"
        );
        assert!(
            pending.iter().any(|id| id == "req-a"),
            "click on req-b also answered req-a: {pending:?}"
        );
        assert!(
            !pending.iter().any(|id| id == "in-b"),
            "cancel on in-b answered another card: {pending:?}"
        );
        assert!(
            pending.iter().any(|id| id == "in-a"),
            "cancel on in-b also answered in-a: {pending:?}"
        );
    }
}
