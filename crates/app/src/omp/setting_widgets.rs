//! Element builders for the settings page: a setting's row, its controls and
//! the banners. They hold no state; the page passes what to show and what a
//! click does.

use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::i18n::tr;
use crate::theme;
use crate::views::widgets::icon;

const MENU_WIDTH: f32 = 280.;
const MENU_HEIGHT: f32 = 320.;

/// A click that carries the window: what the page runs for a control.
pub type Act = Rc<dyn Fn(&mut Window, &mut App)>;

/// Where a write stands, shown under the control.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowStatus {
    Saving,
    Saved,
    Failed(String),
}

/// What a row shows besides its control.
pub struct RowFacts<'a> {
    pub key: &'a str,
    pub description: &'a str,
    /// The layer that still supplies the effective value after a write.
    pub overridden_by: Option<&'a str>,
    pub locked: bool,
    pub status: Option<&'a RowStatus>,
    pub resetting: bool,
}

fn id(key: &str, part: &str) -> SharedString {
    SharedString::from(format!("omp-setting-{key}-{part}"))
}

pub fn note(text: String, color: Hsla) -> Div {
    div().text_size(px(11.)).text_color(color).child(text)
}

/// The row of one setting: key and Reset, description, `control` (a locked
/// key gets a read-only value), notes.
pub fn row(facts: &RowFacts, control: AnyElement, reset: Act) -> Div {
    let reset_button = Button::new(id(facts.key, "reset"))
        .ghost()
        .small()
        .label(tr("omp.settings.reset"))
        .disabled(facts.locked || facts.resetting)
        .on_click(move |_, window, cx| reset(window, cx));
    v_flex()
        .w_full()
        .gap(px(6.))
        .px(px(12.))
        .py(px(10.))
        .rounded(px(8.))
        .bg(theme::surface_raised())
        .child(
            h_flex()
                .w_full()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_family("monospace")
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(facts.key.to_owned()),
                )
                .child(reset_button),
        )
        .when(!facts.description.is_empty(), |row| {
            row.child(note(facts.description.to_owned(), theme::text_muted()))
        })
        .child(control)
        .when_some(facts.overridden_by, |row, layer| {
            row.child(note(
                crate::i18n::tr_with("omp.settings.overridden", &[("layer", layer)]),
                theme::amber(),
            ))
        })
        .when(facts.locked, |row| {
            row.child(
                h_flex()
                    .gap(px(6.))
                    .items_center()
                    .child(icon(IconName::Lock, 12., theme::amber()))
                    .child(note(tr("omp.settings.locked"), theme::amber())),
            )
        })
        .when_some(facts.status, |row, status| {
            row.child(match status {
                RowStatus::Saving => note(tr("omp.settings.saving"), theme::text_faint()),
                RowStatus::Saved => note(tr("omp.settings.saved"), theme::accent_text()),
                RowStatus::Failed(message) => note(message.clone(), theme::red_soft()),
            })
        })
        .child(note(tr("omp.settings.restart_hint"), theme::text_faint()))
}

pub fn switch(key: &str, on: bool, disabled: bool, toggle: Act) -> AnyElement {
    div()
        .id(id(key, "switch"))
        .when(!disabled, |switch| switch.cursor_pointer())
        .when(disabled, |switch| switch.opacity(0.5))
        .on_click(move |_, window, cx| {
            if !disabled {
                toggle(window, cx)
            }
        })
        .child(app_widgets::views::settings_rows::switch(on))
        .into_any_element()
}

pub fn read_only(text: String) -> AnyElement {
    div()
        .w_full()
        .px(px(12.))
        .py(px(6.))
        .rounded(px(8.))
        .bg(theme::surface())
        .font_family("monospace")
        .text_size(px(12.))
        .text_color(theme::text_soft())
        .child(text)
        .into_any_element()
}

/// A dropdown of the enum's members; `choose` gets the one picked.
pub fn enum_menu(
    key: &str,
    current: Option<&str>,
    members: &[String],
    disabled: bool,
    choose: Rc<dyn Fn(&str, &mut Window, &mut App)>,
) -> AnyElement {
    let label = current.map_or_else(|| tr("omp.settings.unset"), str::to_owned);
    let members = members.to_vec();
    let current = current.map(str::to_owned);
    Button::new(id(key, "enum"))
        .outline()
        .w_full()
        .label(label)
        .icon(IconName::ChevronDown)
        .disabled(disabled)
        .dropdown_menu(move |menu, _, _| {
            let mut menu = menu
                .min_w(px(MENU_WIDTH))
                .max_h(px(MENU_HEIGHT))
                .scrollable(true);
            for member in &members {
                let choose = choose.clone();
                let picked = member.clone();
                menu = menu.item(
                    PopupMenuItem::new(member.clone())
                        .checked(current.as_deref() == Some(member.as_str()))
                        .on_click(move |_, window, cx| choose(&picked, window, cx)),
                );
            }
            menu
        })
        .listbox()
        .into_any_element()
}

/// A field with the button that writes it.
pub fn field_with_button(
    key: &str,
    field: impl IntoElement,
    label: String,
    disabled: bool,
    apply: Act,
) -> AnyElement {
    h_flex()
        .w_full()
        .gap(px(8.))
        .items_start()
        .child(div().flex_1().min_w_0().child(field))
        .child(
            Button::new(id(key, "apply"))
                .small()
                .label(label)
                .disabled(disabled)
                .on_click(move |_, window, cx| apply(window, cx)),
        )
        .into_any_element()
}

/// A full-width banner: `bg` fill, a warning icon, text, and a button.
pub fn banner(
    button_id: &'static str,
    bg: Hsla,
    text: String,
    action: Option<(String, Act)>,
    light_text: bool,
) -> Div {
    let color = if light_text {
        theme::white()
    } else {
        theme::text()
    };
    h_flex()
        .w_full()
        .flex_none()
        .px(px(16.))
        .py(px(10.))
        .gap(px(12.))
        .items_center()
        .bg(bg)
        .text_color(color)
        .child(icon(IconName::TriangleAlert, 16., color))
        .child(div().flex_1().min_w_0().text_size(px(13.)).child(text))
        .when_some(action, |banner, (label, act)| {
            banner.child(
                Button::new(button_id)
                    .small()
                    .label(label)
                    .on_click(move |_, window, cx| act(window, cx)),
            )
        })
}

pub fn nav_item(
    item_id: SharedString,
    label: String,
    depth: usize,
    chevron: Option<bool>,
    active: bool,
    click: Act,
    toggle: Option<Act>,
) -> Stateful<Div> {
    h_flex()
        .id(item_id.clone())
        .mx(px(6.))
        .pl(px(6. + depth as f32 * 12.))
        .pr(px(8.))
        .py(px(5.))
        .gap(px(4.))
        .items_center()
        .rounded(px(6.))
        .cursor_pointer()
        .when(active, |item| item.bg(theme::selection()))
        .when(!active, |item| {
            item.hover(|item| item.bg(theme::row_hover()))
        })
        .on_click(move |_, window, cx| click(window, cx))
        .child(match chevron {
            Some(open) => {
                let toggle = toggle.clone();
                div()
                    .id(SharedString::from(format!("{item_id}-toggle")))
                    .w(px(16.))
                    .flex_none()
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        if let Some(toggle) = &toggle {
                            toggle(window, cx)
                        }
                    })
                    .child(icon(
                        if open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        },
                        12.,
                        theme::text_muted(),
                    ))
                    .into_any_element()
            }
            None => div().w(px(16.)).flex_none().into_any_element(),
        })
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(13.))
                .child(label),
        )
}
