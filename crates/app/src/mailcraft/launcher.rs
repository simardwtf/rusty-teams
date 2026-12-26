//! MailCraft in the rail. Where it opens inside Teams it is a tab like the others. Elsewhere it is
//! the item under the rail's apps: a click starts it (or brings its window forward).

use app_ui_kit::layout::RAIL_ITEM_WIDTH;
use gpui_kit::assets::IconName;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::*;

use super::service::MailCraftService;
use crate::i18n::{tr, tr_with};
use crate::theme;
use crate::views::app_hooks::MailCraftRailTab;
use crate::views::widgets::{RAIL_BADGE, badge_pill, icon};

pub const LAUNCHER_TAG: &str = "shell/islands/rail/mailcraft";
pub const BADGE_TAG: &str = "shell/islands/rail/mailcraft/badge";

// The look of the rail's items in `views/rail.rs`.
const ITEM_HEIGHT: f32 = 52.;
const ICON_SIZE: f32 = 20.;
const LABEL_INSET: f32 = 2.;
const LABEL_HEIGHT: f32 = 12.;
/// With the rail's 2 px gap, 8 px between the apps and the launcher.
const SEPARATION: f32 = 6.;

/// What the rail shows of the tab; `None` while the launcher stands in the rail, or nothing.
pub fn rail_tab(cx: &App) -> Option<MailCraftRailTab> {
    let mailcraft = MailCraftService::get(cx)?;
    let mailcraft = mailcraft.read(cx);
    let (model, settings) = (mailcraft.model(), mailcraft.settings());
    (mailcraft.opens_inside() && model.show_launcher(settings.rail)).then(|| MailCraftRailTab {
        unread: model.badge(settings),
        attention: mailcraft.wants_attention(),
    })
}

/// The launcher, or an empty element while the "Show in rail" setting hides it or MailCraft is a
/// tab.
pub fn rail_launcher(cx: &App) -> AnyElement {
    let Some(mailcraft) = MailCraftService::get(cx) else {
        return div().into_any_element();
    };
    let mailcraft = mailcraft.read(cx);
    let (model, settings) = (mailcraft.model(), mailcraft.settings());
    if !model.show_launcher(settings.rail) || mailcraft.opens_inside() {
        return div().into_any_element();
    }
    let count = model.unread.unwrap_or_default().to_string();
    let tooltip = SharedString::from(tr_with(model.tooltip_key(), &[("count", &count)]));
    let color = theme::text_muted();
    let badge = model.badge(settings).map(|count| {
        div()
            .debug_selector(|| BADGE_TAG.into())
            .absolute()
            .top(px(5.))
            .left(px(28.))
            .child(badge_pill(
                count,
                RAIL_BADGE,
                theme::accent(),
                theme::on_accent(),
            ))
    });
    div()
        .debug_selector(|| LAUNCHER_TAG.into())
        .w_full()
        .flex()
        .flex_none()
        .justify_center()
        .mt(px(SEPARATION))
        .child(
            div()
                .id("rail-mailcraft")
                .relative()
                .w(px(RAIL_ITEM_WIDTH))
                .h(px(ITEM_HEIGHT))
                .flex()
                .flex_col()
                .flex_none()
                .items_center()
                .justify_center()
                .pt(px(2.))
                .gap(px(4.))
                .rounded(px(10.))
                .cursor_pointer()
                .hover(|button| button.bg(theme::row_hover()))
                .child(icon(IconName::Mail, ICON_SIZE, color))
                .child(
                    div()
                        .max_w(px(RAIL_ITEM_WIDTH - 2. * LABEL_INSET))
                        .truncate()
                        .h(px(LABEL_HEIGHT))
                        .text_size(px(9.))
                        .line_height(px(LABEL_HEIGHT))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(color)
                        .child(tr("mailcraft.rail_label")),
                )
                .children(badge)
                .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
                .on_click(|_, window, cx| super::open(window, cx)),
        )
        .into_any_element()
}
