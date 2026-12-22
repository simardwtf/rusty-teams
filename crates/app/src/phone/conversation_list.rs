use chrono::Local;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::Button;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Disableable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use phone_core::SmsPeer;
use phone_store::ConversationRow;
use state::phone::model::conversation_title;

use super::{Command, PhonePanel, Snapshot, new_message_dialog, number_label};
use crate::i18n::tr;
use crate::theme;
use crate::views::widgets::count_badge;

pub(super) fn title(row: &ConversationRow) -> String {
    if row.alias.is_none()
        && let SmsPeer::Number(number) = &row.peer
    {
        return number_label(number);
    }
    conversation_title(row)
}

impl PhonePanel {
    pub(super) fn conversations(
        &self,
        view: &Snapshot,
        narrow: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let today = Local::now().date_naive();
        let rows = view.model.conversations().iter().map(|row| {
            let id = row.id;
            let time = app_base::format::list_time_label(
                row.last_message_at,
                today,
                app_base::format::Zone::Local,
            );
            let selected = view.selected == Some(id);
            let preview = row
                .last_body
                .as_deref()
                .unwrap_or_default()
                .lines()
                .next()
                .unwrap_or_default();
            v_flex()
                .id(("sms-row", id.0 as usize))
                .flex_none()
                .gap_1()
                .px_2()
                .py_2()
                .rounded(px(8.))
                .cursor_pointer()
                .when(selected, |row| row.bg(theme::selection()))
                .when(!selected, |row| row.hover(|row| row.bg(theme::row_hover())))
                .child(
                    h_flex()
                        .gap_1()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(13.))
                                .when(row.unread > 0, |text| text.font_weight(FontWeight::BOLD))
                                .child(title(row)),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_size(px(11.))
                                .text_color(theme::text_muted())
                                .child(time),
                        ),
                )
                .child(
                    h_flex()
                        .gap_1()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(12.))
                                .text_color(theme::text_muted())
                                .child(preview.to_owned()),
                        )
                        .when(row.unread > 0, |line| {
                            line.child(count_badge(row.unread, false))
                        }),
                )
                .on_click(
                    cx.listener(move |this, _, _, cx| this.hub.read(cx).request(Command::Open(id))),
                )
        });
        v_flex()
            .debug_selector(|| "shell/islands/main/phone-list".into())
            .w(px(if narrow { 204. } else { 296. }))
            .flex_none()
            .h_full()
            .p_2()
            .gap_2()
            .child(
                div()
                    .flex_none()
                    .p_2()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(tr("phone.conversations")),
            )
            .child(
                v_flex()
                    .id("sms-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .children(rows),
            )
            .child(
                Button::new("sms-new")
                    .icon(IconName::Plus)
                    .label(tr("phone.new"))
                    .disabled(!view.numbers.iter().any(|n| n.sms_enabled))
                    .on_click(cx.listener(|this, _, window, cx| {
                        new_message_dialog::open(this.hub.clone(), window, cx)
                    })),
            )
    }
}
