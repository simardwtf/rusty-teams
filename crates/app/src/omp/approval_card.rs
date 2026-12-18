//! Cards for the dialogs omp waits on, above the composer: tool approvals
//! with the choices omp offers (Allow once / Always for session / Deny, by
//! their labels in the request), other choices and confirms. A click answers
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

impl OmpPanel {
    pub(super) fn approvals(
        &self,
        workspace: &OmpWorkspace,
        id: &str,
        panel: &Entity<OmpPanel>,
    ) -> Option<Div> {
        let session = workspace.session(id)?;
        let pinned = session.pinned();
        let pending = session.approvals.pending();
        if pending.is_empty() {
            return None;
        }
        Some(
            v_flex()
                .debug_selector(|| APPROVALS_TAG.into())
                .w_full()
                .flex_none()
                .px(px(16.))
                .pt(px(8.))
                .gap(px(8.))
                .children(
                    pending
                        .iter()
                        .map(|request| card(request, id, panel, pinned)),
                ),
        )
    }
}

fn card(request: &UiRequest, session_id: &str, panel: &Entity<OmpPanel>, pinned: bool) -> Div {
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
    let buttons =
        choices(request, pinned)
            .into_iter()
            .enumerate()
            .map(|(index, (label, answer))| {
                let answerer = panel.clone();
                let session_id = session_id.to_owned();
                let request_id = request.id.clone();
                Button::new(SharedString::from(format!(
                    "omp-answer-{}-{index}",
                    request.id
                )))
                .small()
                .label(label)
                .on_click(move |_, _, cx| {
                    let (session_id, request_id, answer) =
                        (session_id.clone(), request_id.clone(), answer.clone());
                    answerer.update(cx, |this, cx| {
                        this.workspace.update(cx, |workspace, cx| {
                            workspace.answer(&session_id, &request_id, answer, cx)
                        })
                    })
                })
            });
    v_flex()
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
}
