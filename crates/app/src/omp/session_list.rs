//! The session column: New and Settings, a search over titles and folders,
//! the open sessions (● a turn runs, ○ idle or parked) and the saved ones by
//! day.

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use state::omp::{GroupKind, SessionEntry};

use super::panel::OmpPanel;
use super::workspace::{OmpWorkspace, Status};
use super::{PROVIDERS_BUTTON_TAG, SESSIONS_TAG, SETTINGS_BUTTON_TAG};
use crate::i18n::tr;
use crate::theme;

const HEADER_HEIGHT: f32 = 52.;
const ROW_RADIUS: f32 = 8.;
const GLYPH_WIDTH: f32 = 12.;
const BADGE_SIZE: f32 = 18.;

fn heading(kind: GroupKind) -> String {
    match kind {
        GroupKind::Live => tr("omp.list.open"),
        GroupKind::Today => tr("omp.list.today"),
        GroupKind::Yesterday => tr("omp.list.yesterday"),
        GroupKind::Older => tr("omp.list.older"),
    }
}

fn section_header(text: String) -> Div {
    div()
        .truncate()
        .px(px(16.))
        .pt(px(10.))
        .pb(px(4.))
        .text_size(px(11.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::text_faint())
        .child(text)
}

impl OmpPanel {
    pub(super) fn sessions_column(
        &self,
        workspace: &OmpWorkspace,
        query: &str,
        width: f32,
        panel: &Entity<OmpPanel>,
        cx: &App,
    ) -> Div {
        let ready = workspace.status == Status::Ready;
        let new_panel = panel.clone();
        let settings_panel = panel.clone();
        let providers_panel = panel.clone();
        let header = h_flex()
            .h(px(HEADER_HEIGHT))
            .flex_none()
            .pl(px(16.))
            .pr(px(8.))
            .gap(px(4.))
            .items_center()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(16.))
                    .font_weight(FontWeight::BOLD)
                    .child(tr("omp.title")),
            )
            .child(
                Button::new("omp-new-session")
                    .ghost()
                    .small()
                    .icon(IconName::Plus)
                    .tooltip(tr("omp.list.new"))
                    .disabled(!ready)
                    .on_click(move |_, window, cx| {
                        new_panel.update(cx, |this, cx| this.new_session(window, cx))
                    }),
            )
            .child(
                div().debug_selector(|| PROVIDERS_BUTTON_TAG.into()).child(
                    Button::new("omp-providers")
                        .ghost()
                        .small()
                        .icon(IconName::Plug)
                        .tooltip(tr("omp.providers.button"))
                        .on_click(move |_, window, cx| {
                            providers_panel.update(cx, |this, cx| this.open_providers(window, cx))
                        }),
                ),
            )
            .child(
                div().debug_selector(|| SETTINGS_BUTTON_TAG.into()).child(
                    Button::new("omp-settings")
                        .ghost()
                        .small()
                        .icon(IconName::Settings)
                        .tooltip(tr("common.settings"))
                        .on_click(move |_, window, cx| {
                            settings_panel.update(cx, |this, cx| this.open_settings(window, cx))
                        }),
                ),
            );
        let search = div()
            .flex_none()
            .mx(px(12.))
            .mb(px(4.))
            .px(px(10.))
            .py(px(4.))
            .rounded(px(ROW_RADIUS))
            .bg(theme::surface_raised())
            .child(
                Input::new(&self.search_input)
                    .appearance(false)
                    .bordered(false)
                    .prefix(crate::views::widgets::icon(
                        IconName::Search,
                        14.,
                        theme::text_muted(),
                    )),
            );
        let selected = workspace.selected.as_deref();
        let mut list = v_flex().w_full().pb(px(12.));
        let searching = !query.trim().is_empty();
        if searching {
            let found = workspace.list.search(query);
            if found.is_empty() {
                list = list.child(empty_line(tr("omp.list.no_match")));
            }
            for entry in found {
                list = list.child(self.entry_row(workspace, entry, selected, panel, cx));
            }
        } else if workspace.list.groups().is_empty() {
            if ready {
                list = list.child(empty_line(tr("omp.list.none")));
            }
        } else {
            for group in workspace.list.groups() {
                list = list.child(section_header(heading(group.kind)));
                for entry in &group.entries {
                    list = list.child(self.entry_row(workspace, entry, selected, panel, cx));
                }
            }
        }
        v_flex()
            .debug_selector(|| SESSIONS_TAG.into())
            .w(px(width))
            .h_full()
            .flex_none()
            .child(header)
            .when(ready, |column| column.child(search))
            .child(
                div()
                    .id("omp-session-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .track_scroll(&self.list_scroll)
                    .child(list),
            )
    }

    fn entry_row(
        &self,
        workspace: &OmpWorkspace,
        entry: &SessionEntry,
        selected: Option<&str>,
        panel: &Entity<OmpPanel>,
        _: &App,
    ) -> Stateful<Div> {
        let session = workspace.session(&entry.id);
        let pending = session.map_or(0, |session| session.approvals.pending().len());
        let glyph = entry.live.then_some(if entry.busy { "●" } else { "○" });
        // The name given from the first prompt shows before omp's file has it.
        let title = workspace
            .title(&entry.id)
            .map(str::to_owned)
            .or_else(|| entry.title.clone())
            .unwrap_or_else(|| tr("omp.list.untitled"));
        let opener = panel.clone();
        let (id, cwd) = (entry.id.clone(), entry.cwd.clone());
        let active = selected == Some(entry.id.as_str());
        h_flex()
            .id(SharedString::from(format!("omp-session-{}", entry.id)))
            .mx(px(6.))
            .px(px(10.))
            .py(px(6.))
            .gap(px(8.))
            .items_center()
            .rounded(px(ROW_RADIUS))
            .cursor_pointer()
            .when(active, |row| row.bg(theme::selection()))
            .when(!active, |row| row.hover(|row| row.bg(theme::row_hover())))
            .child(
                div()
                    .w(px(GLYPH_WIDTH))
                    .flex_none()
                    .text_size(px(10.))
                    .text_color(if entry.busy {
                        theme::accent_text()
                    } else {
                        theme::text_faint()
                    })
                    .children(glyph),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .truncate()
                            .text_size(px(13.))
                            .text_color(theme::text())
                            .child(title),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(px(11.))
                            .text_color(theme::text_muted())
                            .child(entry.cwd.display().to_string()),
                    ),
            )
            .when(pending > 0, |row| {
                row.child(
                    div()
                        .flex_none()
                        .min_w(px(BADGE_SIZE))
                        .h(px(BADGE_SIZE))
                        .px(px(5.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .bg(theme::amber())
                        .text_size(px(11.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(theme::white())
                        .child(pending.to_string()),
                )
            })
            .on_click(move |_, _, cx| {
                let (id, cwd) = (id.clone(), cwd.clone());
                opener.update(cx, |this, cx| {
                    this.workspace
                        .update(cx, |workspace, cx| workspace.open(&id, cwd, cx))
                })
            })
    }
}

fn empty_line(text: String) -> Div {
    div()
        .px(px(16.))
        .py(px(12.))
        .text_size(px(12.))
        .text_color(theme::text_muted())
        .child(text)
}
