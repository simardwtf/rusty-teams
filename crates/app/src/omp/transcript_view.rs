//! A session's transcript: the user's messages, omp's answers as markdown
//! (through the message renderer, so links take the external-browser path and
//! no remote image loads), tool and thinking blocks folded, the todo list and
//! notices.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use state::omp::{OUTPUT_CUT_MARKER, Row, TodoItem, TodoStatus, ToolStatus};

use super::TRANSCRIPT_TAG;
use super::panel::OmpPanel;
use super::workspace::OmpWorkspace;
use crate::i18n::tr;
use crate::render::blocks::Block;
use crate::render::{layout_card_blocks, render_blocks};
use crate::theme;
use crate::views::widgets::icon;

const LABEL_WIDTH: f32 = 44.;
const STATUS_ICON: f32 = 12.;
const OUTPUT_MAX_HEIGHT: f32 = 240.;
const ROW_GAP: f32 = 12.;
const BODY_SIZE: f32 = 13.;

fn label(text: String) -> Div {
    div()
        .w(px(LABEL_WIDTH))
        .flex_none()
        .pt(px(1.))
        .truncate()
        .text_size(px(12.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::text_muted())
        .child(text)
}

fn chevron(open: bool) -> Icon {
    icon(
        if open {
            IconName::ChevronDown
        } else {
            IconName::ChevronRight
        },
        12.,
        theme::text_muted(),
    )
}

type Icon = gpui_kit::component::Icon;

fn status_icon(status: ToolStatus) -> AnyElement {
    match status {
        ToolStatus::Pending => {
            icon(IconName::Clock, STATUS_ICON, theme::amber()).into_any_element()
        }
        ToolStatus::Running => app_ui_kit::spinner::spinner(STATUS_ICON).into_any_element(),
        ToolStatus::Done => icon(IconName::Check, STATUS_ICON, theme::green()).into_any_element(),
        ToolStatus::Failed => icon(IconName::X, STATUS_ICON, theme::red_soft()).into_any_element(),
    }
}

fn todo_glyph(status: TodoStatus) -> &'static str {
    match status {
        TodoStatus::Pending => "○",
        TodoStatus::InProgress => "◐",
        TodoStatus::Completed => "✓",
        TodoStatus::Abandoned => "✕",
    }
}

fn hash(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// For each row, how many tool rows of the same call id come before it (0
/// for other rows). Several calls can share an id (a local llama.cpp engine
/// names every call `call_1`): the id and this number name a row's fold
/// state and its elements, and stay the same while the transcript grows.
fn tool_ordinals(rows: &[Row]) -> Vec<usize> {
    let mut seen: HashMap<&str, usize> = HashMap::new();
    rows.iter()
        .map(|row| match row {
            Row::Tool { call_id, .. } => {
                let count = seen.entry(call_id.as_str()).or_default();
                *count += 1;
                *count - 1
            }
            _ => 0,
        })
        .collect()
}

impl OmpPanel {
    pub(super) fn transcript(
        &mut self,
        workspace: &OmpWorkspace,
        id: &str,
        panel: &Entity<OmpPanel>,
        cx: &App,
    ) -> AnyElement {
        let mut body = v_flex().w_full().px(px(16.)).py(px(12.)).gap(px(ROW_GAP));
        if let Some(session) = workspace.session(id) {
            let waiting: Vec<&str> = session
                .approvals
                .pending()
                .iter()
                .filter_map(|request| request.tool_call_id.as_deref())
                .collect();
            let rows = session.transcript.rows();
            if rows.is_empty() {
                body = body.child(
                    div()
                        .py(px(24.))
                        .text_center()
                        .text_size(px(BODY_SIZE))
                        .text_color(theme::text_muted())
                        .child(tr("omp.session.start_hint")),
                );
            }
            let ordinals = tool_ordinals(rows);
            for (index, (row, ordinal)) in rows.iter().zip(ordinals).enumerate() {
                let element = match row {
                    Row::User { text } => user_row(text),
                    Row::Assistant {
                        text,
                        thinking,
                        streaming,
                    } => {
                        self.assistant_row(index, text, thinking.as_deref(), *streaming, panel, cx)
                    }
                    Row::Tool {
                        call_id,
                        name,
                        summary,
                        status,
                        output,
                    } => self.tool_row(
                        &format!("{call_id}-{ordinal}"),
                        name,
                        summary,
                        *status,
                        output.as_deref(),
                        // A call that ended waits for nothing.
                        matches!(status, ToolStatus::Pending | ToolStatus::Running)
                            && waiting.contains(&call_id.as_str()),
                        panel,
                        cx,
                    ),
                    Row::Todos(items) => todos_row(items),
                    Row::Notice { level, text } => notice_row(level, text),
                };
                body = body.child(element);
            }
        }
        // The tag sits on the viewport, not on the content that scrolls in it.
        v_flex()
            .debug_selector(|| TRANSCRIPT_TAG.into())
            .flex_1()
            .min_h_0()
            .w_full()
            .child(
                div()
                    .id("omp-transcript")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scrollbar()
                    .track_scroll(&self.transcript_scroll)
                    .child(body),
            )
            .into_any_element()
    }

    fn markdown(&mut self, index: usize, text: &str) -> Rc<Vec<Block>> {
        let key = hash(text);
        if let Some((known, blocks)) = self.markdown.get(&index)
            && *known == key
        {
            return blocks.clone();
        }
        let spans = teams_core::html_to_spans(&teams_core::markdown_to_html(text));
        let blocks = Rc::new(layout_card_blocks(&spans));
        self.markdown.insert(index, (key, blocks.clone()));
        blocks
    }

    fn assistant_row(
        &mut self,
        index: usize,
        text: &str,
        thinking: Option<&str>,
        streaming: bool,
        panel: &Entity<OmpPanel>,
        cx: &App,
    ) -> Div {
        let thinking = thinking.map(|thinking| {
            let key = format!("thinking:{index}");
            let open = self.expanded.contains(&key);
            let toggler = panel.clone();
            v_flex()
                .gap(px(4.))
                .child(
                    h_flex()
                        .id(SharedString::from(format!("omp-thinking-{index}")))
                        .gap(px(4.))
                        .items_center()
                        .cursor_pointer()
                        .text_size(px(12.))
                        .text_color(theme::text_muted())
                        .hover(|toggle| toggle.text_color(theme::text_soft()))
                        .child(chevron(open))
                        .child(tr("omp.transcript.thinking"))
                        .on_click(move |_, _, cx| {
                            let key = key.clone();
                            toggler.update(cx, |this, cx| this.toggle(key, cx))
                        }),
                )
                .when(open, |block| {
                    block.child(
                        div()
                            .pl(px(16.))
                            .text_size(px(12.))
                            .text_color(theme::text_muted())
                            .child(thinking.to_owned()),
                    )
                })
        });
        let content = (!text.is_empty()).then(|| {
            let blocks = self.markdown(index, text);
            div().w_full().text_size(px(BODY_SIZE)).child(render_blocks(
                &blocks,
                &format!("omp-answer-{index}"),
                false,
                cx,
            ))
        });
        h_flex()
            .w_full()
            .items_start()
            .gap(px(8.))
            .child(label("omp".to_owned()))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(6.))
                    .children(thinking)
                    .children(content)
                    .when(streaming && text.is_empty(), |column| {
                        column.child(app_ui_kit::spinner::spinner(STATUS_ICON))
                    }),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn tool_row(
        &self,
        row_key: &str,
        name: &str,
        summary: &str,
        status: ToolStatus,
        output: Option<&str>,
        waiting: bool,
        panel: &Entity<OmpPanel>,
        cx: &App,
    ) -> Div {
        let key = format!("tool:{row_key}");
        let open = self.expanded.contains(&key);
        let toggler = panel.clone();
        let header = h_flex()
            .id(SharedString::from(format!("omp-tool-{row_key}")))
            .w_full()
            .gap(px(6.))
            .items_center()
            .cursor_pointer()
            .text_size(px(12.))
            .hover(|header| header.bg(theme::row_hover()))
            .rounded(px(6.))
            .child(chevron(open))
            .child(div().flex_none().child(status_icon(status)))
            .child(
                div()
                    .flex_none()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::text())
                    .child(name.to_owned()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_color(theme::text_muted())
                    .child(summary.to_owned()),
            )
            .when(waiting, |header| {
                header.child(
                    div()
                        .flex_none()
                        .text_color(theme::amber())
                        .child(tr("omp.transcript.needs_approval")),
                )
            })
            .on_click(move |_, _, cx| {
                let key = key.clone();
                toggler.update(cx, |this, cx| this.toggle(key, cx))
            });
        let body = (open).then(|| {
            let text = output.unwrap_or_default();
            let (cut, text) = match text.strip_prefix(OUTPUT_CUT_MARKER) {
                Some(rest) => (true, rest),
                None => (false, text),
            };
            div()
                .id(SharedString::from(format!("omp-tool-output-{row_key}")))
                .w_full()
                .max_h(px(OUTPUT_MAX_HEIGHT))
                .overflow_y_scroll()
                .px(px(10.))
                .py(px(8.))
                .rounded(px(6.))
                .bg(theme::code_surface())
                .font_family(cx.theme().mono_font_family.clone())
                .text_size(px(12.))
                .text_color(theme::text_soft())
                .when(cut, |output| {
                    output.child(
                        div()
                            .pb(px(4.))
                            .text_color(theme::text_faint())
                            .child(tr("omp.transcript.output_cut")),
                    )
                })
                .child(if text.is_empty() {
                    tr("omp.transcript.no_output")
                } else {
                    text.to_owned()
                })
        });
        h_flex()
            .w_full()
            .items_start()
            .gap(px(8.))
            .child(div().w(px(LABEL_WIDTH)).flex_none())
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(4.))
                    .child(header)
                    .children(body),
            )
    }
}

fn user_row(text: &str) -> Div {
    h_flex()
        .w_full()
        .items_start()
        .gap(px(8.))
        .child(label(tr("common.you")))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(BODY_SIZE))
                .text_color(theme::text())
                .child(text.to_owned()),
        )
}

fn todos_row(items: &[TodoItem]) -> Div {
    let mut list = v_flex().gap(px(2.));
    let mut phase = None;
    for item in items {
        if phase != Some(item.phase.as_str()) && !item.phase.is_empty() {
            list = list.child(
                div()
                    .pt(px(4.))
                    .text_size(px(11.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::text_faint())
                    .child(item.phase.clone()),
            );
        }
        phase = Some(item.phase.as_str());
        let done = matches!(item.status, TodoStatus::Completed | TodoStatus::Abandoned);
        list = list.child(
            h_flex()
                .gap(px(6.))
                .items_start()
                .text_size(px(12.))
                .child(
                    div()
                        .w(px(12.))
                        .flex_none()
                        .text_color(match item.status {
                            TodoStatus::InProgress => theme::accent_text(),
                            TodoStatus::Completed => theme::green(),
                            _ => theme::text_faint(),
                        })
                        .child(todo_glyph(item.status)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(if done {
                            theme::text_muted()
                        } else {
                            theme::text()
                        })
                        .child(item.content.clone()),
                ),
        );
    }
    h_flex()
        .w_full()
        .items_start()
        .gap(px(8.))
        .child(label(tr("omp.transcript.todo")))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .px(px(10.))
                .py(px(8.))
                .rounded(px(8.))
                .bg(theme::surface_raised())
                .child(list),
        )
}

fn notice_row(level: &str, text: &str) -> Div {
    let color = match level {
        "error" => theme::red_soft(),
        "warn" | "warning" => theme::amber(),
        _ => theme::text_muted(),
    };
    h_flex()
        .w_full()
        .items_start()
        .gap(px(8.))
        .child(div().w(px(LABEL_WIDTH)).flex_none())
        .child(
            div()
                .flex_1()
                .min_w_0()
                .pl(px(8.))
                .border_l(px(2.))
                .border_color(color)
                .text_size(px(12.))
                .text_color(color)
                .child(text.to_owned()),
        )
}

#[cfg(test)]
mod tests {
    use state::omp::{Row, ToolStatus};

    use super::tool_ordinals;

    fn tool(call_id: &str) -> Row {
        Row::Tool {
            call_id: call_id.to_owned(),
            name: "read".to_owned(),
            summary: String::new(),
            status: ToolStatus::Done,
            output: None,
        }
    }

    #[test]
    fn tool_rows_that_share_a_call_id_get_keys_of_their_own() {
        let rows = [
            tool("call_1"),
            Row::User {
                text: "again".to_owned(),
            },
            tool("call_1"),
            tool("c2"),
            tool("call_1"),
        ];
        assert_eq!(tool_ordinals(&rows), [0, 0, 1, 0, 2]);
    }
}
