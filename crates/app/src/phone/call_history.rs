//! The Calls section: the dial pad next to the call history. Rows of phone numbers have a
//! call-back button; anonymous and alphanumeric callers cannot be called back.

use gpui_kit::component::button::Button;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Disableable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use phone_core::SmsPeer;
use phone_store::{CallDirection, CallResult};

use super::dial_pad::{DIAL_PAD, PAD_WIDTH};
use super::{PhonePanel, Snapshot, call_title, clock};
use crate::{i18n::tr, theme};

pub(super) const CALLS: &str = "shell/islands/main/phone-calls";

fn result_key(result: Option<CallResult>) -> &'static str {
    match result {
        Some(CallResult::Answered) => "phone.answered",
        Some(CallResult::Declined) => "phone.declined",
        Some(CallResult::Missed) => "phone.missed",
        Some(CallResult::Failed) => "phone.failed",
        None => "phone.unfinished",
    }
}

/// What goes under a failed row: the server's own words, or our notice in the UI language.
fn failure_text(reason: &str) -> String {
    match reason {
        "phone.calls.engine_restarted" => tr("phone.calls.engine_restarted").to_string(),
        "phone.calls.engine_stopped" => tr("phone.calls.engine_stopped").to_string(),
        words => words.to_owned(),
    }
}

/// The number a history row calls back; anonymous and alphanumeric callers have none.
fn call_back_number(peer: &SmsPeer) -> Option<String> {
    match peer {
        SmsPeer::Number(number) => Some(number.as_e164().to_owned()),
        SmsPeer::Other(_) => None,
    }
}

impl PhonePanel {
    pub(super) fn calls(&self, view: &Snapshot, cx: &mut Context<Self>) -> Div {
        let today = chrono::Local::now().date_naive();
        let can_dial = self.dial_pad.read(cx).can_dial(view);
        let rows = view.calls.iter().enumerate().map(|(index, call)| {
            let direction = match call.direction {
                CallDirection::Incoming => "phone.incoming",
                CallDirection::Outgoing => "phone.outgoing",
            };
            let mut detail = format!("{} · {}", tr(direction), tr(result_key(call.result)));
            if let (Some(CallResult::Answered), Some(seconds)) = (call.result, call.duration_s) {
                detail = format!("{detail} · {}", clock(i64::from(seconds)));
            }
            let back = call_back_number(&call.peer);
            h_flex()
                .flex_none()
                .w_full()
                .gap_3()
                .p_2()
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(div().truncate().child(call_title(view, &call.peer)))
                        .child(
                            div()
                                .truncate()
                                .text_size(px(12.))
                                .text_color(theme::text_muted())
                                .child(detail),
                        )
                        .children(view.failures.get(&call.id.0).map(|reason| {
                            div()
                                .truncate()
                                .text_size(px(12.))
                                .text_color(theme::red_soft())
                                .child(failure_text(reason))
                        })),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(px(12.))
                        .text_color(theme::text_muted())
                        .child(app_base::format::post_time_label(
                            call.started_at,
                            today,
                            app_base::format::Zone::Local,
                        )),
                )
                .children(back.map(|number| {
                    Button::new(("phone-call-back", index))
                        .label(tr("phone.calls.call_back"))
                        .disabled(!can_dial)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.dial(number.clone(), window, cx)
                        }))
                }))
        });
        h_flex()
            .debug_selector(|| CALLS.into())
            .flex_1()
            .min_h_0()
            .w_full()
            // The pad and the history scroll inside their frames when the window is short.
            .child(
                div()
                    .debug_selector(|| DIAL_PAD.into())
                    .flex_none()
                    .w(px(PAD_WIDTH))
                    .h_full()
                    .min_h_0()
                    .child(self.dial_pad.clone()),
            )
            .child(div().w(px(1.)).h_full().flex_none().bg(theme::border()))
            .child(
                div()
                    .debug_selector(|| format!("{CALLS}/history"))
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .min_h_0()
                    .child(
                        v_flex()
                            .id("phone-history")
                            .size_full()
                            .overflow_y_scrollbar()
                            .p_2()
                            .gap_1()
                            .when(view.calls.is_empty(), |list| {
                                list.child(div().p_2().child(tr("phone.no_calls")))
                            })
                            .children(rows),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use phone_core::{CountryCode, PhoneNumber, SmsPeer};

    use super::super::{call_title, worker::demo_snapshot};
    use super::call_back_number;

    #[test]
    fn a_failure_shows_the_servers_words_and_our_notices_in_the_ui_language() {
        let _locale = crate::i18n::locale_test_lock();
        app_base::ui_locale::apply_locale("en");
        assert_eq!(super::failure_text("404 Not Found"), "404 Not Found");
        let stopped = super::failure_text("phone.calls.engine_stopped");
        assert_ne!(stopped, "phone.calls.engine_stopped");
        assert!(!stopped.is_empty());
    }

    #[test]
    fn anonymous_and_alphanumeric_callers_have_no_call_back() {
        let _locale = crate::i18n::locale_test_lock();
        let view = demo_snapshot();
        let anonymous = SmsPeer::Other("anonymous".into());
        let sender = SmsPeer::other("BELLALERTS").unwrap();
        let ada =
            SmsPeer::Number(PhoneNumber::parse("+1 438 555 0101", CountryCode::NANP).unwrap());
        for (locale, label) in [("en", "Anonymous"), ("de", "Anonym")] {
            app_base::ui_locale::apply_locale(locale);
            assert_eq!(call_title(&view, &anonymous), label);
        }
        app_base::ui_locale::apply_locale("en");
        assert_eq!(call_back_number(&anonymous), None);
        assert_eq!(call_title(&view, &sender), "BELLALERTS");
        assert_eq!(call_back_number(&sender), None);
        // A number calls back; its row shows the contact name.
        assert_eq!(call_title(&view, &ada), "Ada Demo");
        assert_eq!(call_back_number(&ada).as_deref(), Some("+14385550101"));
    }
}
