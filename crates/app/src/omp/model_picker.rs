//! The model picker of the providers page: omp's models (`get_model_picker`)
//! filtered by a search, a thinking slider over the chosen model's own steps,
//! and one button per model role. Picking a role does not write anything
//! here: the page gets [`PickerEvent::Assign`] and writes `modelRoles`.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::{Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use state::omp::{ROLES, RoleAssignments, pattern, thinking_index, thinking_level, thinking_steps};

use super::workspace::ModelRow;
use crate::i18n::{tr, tr_with};
use crate::theme;
use app_ui_kit::settings_controls::text_field;

/// Rows drawn at once; a search narrows the rest.
const MAX_ROWS: usize = 60;
const LIST_HEIGHT: f32 = 220.;
const ROW_HEIGHT: f32 = 30.;

pub enum PickerEvent {
    /// Give `role` to `row`; `thinking` only when the slider was moved.
    Assign {
        role: String,
        row: ModelRow,
        thinking: Option<String>,
    },
}

pub struct OmpModelPicker {
    rows: Vec<ModelRow>,
    roles: RoleAssignments,
    search: Entity<InputState>,
    /// `provider/id` of the chosen model.
    selected: Option<String>,
    slider: Option<Entity<SliderState>>,
    /// The level the slider was moved to; `None` leaves the model's own.
    chosen_level: Option<String>,
    scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
    _slider_subscription: Option<Subscription>,
}

impl EventEmitter<PickerEvent> for OmpModelPicker {}

impl OmpModelPicker {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr("omp.providers.model_search")));
        let subscriptions = vec![cx.subscribe(&search, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        })];
        Self {
            rows: Vec::new(),
            roles: RoleAssignments::default(),
            search,
            selected: None,
            slider: None,
            chosen_level: None,
            scroll: ScrollHandle::new(),
            _subscriptions: subscriptions,
            _slider_subscription: None,
        }
    }

    pub fn set_rows(
        &mut self,
        rows: Vec<ModelRow>,
        roles: RoleAssignments,
        cx: &mut Context<Self>,
    ) {
        self.rows = rows;
        self.roles = roles;
        cx.notify();
    }

    pub fn set_roles(&mut self, roles: RoleAssignments, cx: &mut Context<Self>) {
        self.roles = roles;
        cx.notify();
    }

    fn selected_row(&self) -> Option<&ModelRow> {
        let key = self.selected.as_deref()?;
        self.rows.iter().find(|row| pattern(row) == key)
    }

    fn select(&mut self, key: String, window: &mut Window, cx: &mut Context<Self>) {
        self.selected = Some(key);
        self.chosen_level = None;
        self.slider = None;
        self._slider_subscription = None;
        if let Some(row) = self.selected_row().cloned() {
            let steps = thinking_steps(&row).len();
            if steps > 1 {
                let start = thinking_index(&row, None) as f32;
                let slider = cx.new(|_| {
                    SliderState::new()
                        .min(0.)
                        .max((steps - 1) as f32)
                        .step(1.)
                        .default_value(start)
                });
                self._slider_subscription = Some(cx.subscribe_in(
                    &slider,
                    window,
                    |this, _, event: &SliderEvent, _, cx| {
                        if let SliderEvent::Change(value) = event {
                            let at = value.start().round().max(0.) as usize;
                            this.chosen_level = this
                                .selected_row()
                                .and_then(|row| thinking_level(row, at))
                                .map(str::to_owned);
                            cx.notify();
                        }
                    },
                ));
                self.slider = Some(slider);
            }
        }
        cx.notify();
    }

    fn assign(&mut self, role: &str, cx: &mut Context<Self>) {
        let Some(row) = self.selected_row().cloned() else {
            return;
        };
        cx.emit(PickerEvent::Assign {
            role: role.to_owned(),
            row,
            thinking: self.chosen_level.clone(),
        });
    }

    fn matches(&self, query: &str) -> Vec<&ModelRow> {
        let query = query.trim().to_lowercase();
        self.rows
            .iter()
            .filter(|row| {
                query.is_empty()
                    || pattern(row).to_lowercase().contains(&query)
                    || row.name.to_lowercase().contains(&query)
            })
            .take(MAX_ROWS)
            .collect()
    }

    fn detail(&self, cx: &mut Context<Self>) -> Option<Div> {
        let row = self.selected_row()?.clone();
        let level = self
            .chosen_level
            .clone()
            .or_else(|| row.thinking_level.clone());
        let thinking = match (&self.slider, level) {
            (Some(slider), Some(level)) => v_flex()
                .gap(px(4.))
                .child(div().text_size(px(12.)).child(tr_with(
                    "omp.providers.thinking",
                    &[("level", level.as_str())],
                )))
                .child(Slider::new(slider).horizontal())
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme::text_faint())
                        .child(thinking_steps(&row).join(" · ")),
                ),
            _ => v_flex().child(
                div()
                    .text_size(px(12.))
                    .text_color(theme::text_muted())
                    .child(tr("omp.providers.no_thinking")),
            ),
        };
        let picker = cx.entity();
        let mut roles = h_flex().gap(px(6.)).flex_wrap();
        for role in ROLES {
            let held = self.roles.holds(role, &row);
            let picker = picker.clone();
            let button = Button::new(SharedString::from(format!("omp-role-{role}")))
                .small()
                .label(role.to_owned())
                .on_click(move |_, _, cx| picker.update(cx, |this, cx| this.assign(role, cx)));
            roles = roles.child(if held {
                button.primary()
            } else {
                button.outline()
            });
        }
        Some(
            v_flex()
                .gap(px(8.))
                .p(px(10.))
                .rounded(px(8.))
                .bg(theme::surface_raised())
                .child(
                    div()
                        .font_family("monospace")
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(pattern(&row)),
                )
                .when(row.over_context, |detail| {
                    detail.child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::amber())
                            .child(tr("omp.providers.over_context")),
                    )
                })
                .child(thinking)
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme::text_muted())
                        .child(tr("omp.providers.assign_role")),
                )
                .child(roles),
        )
    }
}

impl Render for OmpModelPicker {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let query = self.search.read(cx).value().to_string();
        let picker = cx.entity();
        let found: Vec<(String, String, String, bool)> = self
            .matches(&query)
            .into_iter()
            .map(|row| {
                (
                    pattern(row),
                    row.name.clone(),
                    self.roles_text(row),
                    row.current,
                )
            })
            .collect();
        let empty = found.is_empty();
        let list = found.into_iter().enumerate().fold(
            v_flex().w_full(),
            |list, (at, (key, name, roles, current))| {
                let chosen = self.selected.as_deref() == Some(key.as_str());
                let picker = picker.clone();
                let owned = key.clone();
                list.child(
                    h_flex()
                        .id(SharedString::from(format!("omp-model-{at}")))
                        .w_full()
                        .h(px(ROW_HEIGHT))
                        .flex_none()
                        .px(px(10.))
                        .gap(px(8.))
                        .items_center()
                        .cursor_pointer()
                        .rounded(px(6.))
                        .when(chosen, |row| row.bg(theme::surface_raised()))
                        .hover(|row| row.bg(theme::surface_raised()))
                        .on_click(move |_, window, cx| {
                            let owned = owned.clone();
                            picker.update(cx, |this, cx| this.select(owned, window, cx))
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(12.))
                                .child(if name == key.rsplit('/').next().unwrap_or_default() {
                                    key.clone()
                                } else {
                                    format!("{name} · {key}")
                                }),
                        )
                        .when(!roles.is_empty() || current, |row| {
                            row.child(
                                div()
                                    .flex_none()
                                    .text_size(px(11.))
                                    .text_color(theme::accent_text())
                                    .child(roles),
                            )
                        }),
                )
            },
        );
        v_flex()
            .w_full()
            .gap(px(8.))
            .child(text_field(&self.search, false, false, cx))
            .child(
                div()
                    .id("omp-model-list")
                    .w_full()
                    .h(px(LIST_HEIGHT))
                    .flex_none()
                    .overflow_y_scrollbar()
                    .track_scroll(&self.scroll)
                    .child(if empty {
                        div()
                            .p(px(10.))
                            .text_size(px(12.))
                            .text_color(theme::text_muted())
                            .child(tr("omp.providers.no_models"))
                            .into_any_element()
                    } else {
                        list.into_any_element()
                    }),
            )
            .children(self.detail(cx))
    }
}

impl OmpModelPicker {
    /// The roles a row holds, as the list shows them: omp's own and the ones
    /// assigned on this page since.
    fn roles_text(&self, row: &ModelRow) -> String {
        let mut held: Vec<&str> = row.roles.iter().map(String::as_str).collect();
        for role in ROLES {
            if self.roles.holds(role, row) && !held.contains(&role) {
                held.push(role);
            }
        }
        if row.current && !held.contains(&"default") {
            held.push("default");
        }
        held.join(", ")
    }
}
