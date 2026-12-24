//! The in-call bar of the call strip: one row per call that is dialling, ringing out, up or on hold, with hang
//! up, hold/resume, mute and the DTMF keypad. Hold, resume and mute show what the call events
//! said, not what a command answered.

use chrono::Utc;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Disableable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use state::phone::call_model::CallState;

use super::call_strip::CallStrip;
use super::dial_pad::dtmf_target;
use super::worker::CallAction;
use super::{Snapshot, call_title, clock};
use crate::{i18n::tr, theme};

pub(super) const CALL_BAR: &str = "shell/phone-calls/bar";

fn status(state: &CallState) -> String {
    match state {
        CallState::Dialing => tr("phone.calls.calling"),
        CallState::Ringing => tr("phone.calls.ringing"),
        CallState::Established { since } => clock((Utc::now() - *since).num_seconds()),
        CallState::Held => tr("phone.calls.on_hold"),
        CallState::Incoming | CallState::Closed { .. } => String::new(),
    }
}

impl CallStrip {
    pub(super) fn call_bars(&self, view: &Snapshot, cx: &mut Context<Self>) -> Option<Div> {
        let calls: Vec<_> = view
            .live
            .iter()
            .filter(|call| call.row.state != CallState::Incoming)
            .collect();
        if calls.is_empty() {
            return None;
        }
        let keypad_call = dtmf_target(&view.live, view.current.as_ref()).cloned();
        let rows = calls.into_iter().map(|call| {
            let row = &call.row;
            let id = row.id.as_str().to_owned();
            let busy = self.busy.contains(&row.id);
            let up = matches!(row.state, CallState::Established { .. });
            let current = keypad_call.as_ref() == Some(&row.id);
            let (hold_label, hold_action) = if row.state == CallState::Held {
                ("phone.calls.resume", CallAction::Resume)
            } else {
                ("phone.calls.hold", CallAction::Hold)
            };
            let (hold, mute, hangup) = (row.id.clone(), row.id.clone(), row.id.clone());
            let open_for = row.id.clone();
            let muted = row.muted;
            h_flex()
                .w_full()
                .px_3()
                .py_1()
                .gap_2()
                .items_center()
                .bg(theme::surface_raised())
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_2()
                        .child(
                            div()
                                .truncate()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(call_title(view, &call.peer)),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_size(px(12.))
                                .text_color(theme::text_muted())
                                .child(status(&row.state)),
                        ),
                )
                .child(
                    div()
                        .debug_selector(|| format!("{CALL_BAR}/mute"))
                        .flex_none()
                        .child(
                            Button::new(SharedString::from(format!("phone-mute-{id}")))
                                .label(tr(if muted {
                                    "phone.calls.unmute"
                                } else {
                                    "phone.calls.mute"
                                }))
                                .when(muted, |button| button.primary())
                                .disabled(busy || !current)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.act(mute.clone(), CallAction::Mute(!muted), cx)
                                })),
                        ),
                )
                .child(
                    div()
                        .debug_selector(|| format!("{CALL_BAR}/hold"))
                        .flex_none()
                        .child(
                            Button::new(SharedString::from(format!("phone-hold-{id}")))
                                .label(tr(hold_label))
                                .disabled(busy || !(up || row.state == CallState::Held))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.act(hold.clone(), hold_action, cx)
                                })),
                        ),
                )
                .child(
                    div()
                        .debug_selector(|| format!("{CALL_BAR}/keypad-toggle"))
                        .flex_none()
                        .child(
                            Button::new(SharedString::from(format!("phone-keypad-{id}")))
                                .label(tr("phone.calls.keypad"))
                                .when(
                                    current && self.keypad_open.as_ref() == Some(&row.id),
                                    |button| button.primary(),
                                )
                                .disabled(!current)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.keypad_open =
                                        if this.keypad_open.as_ref() == Some(&open_for) {
                                            None
                                        } else {
                                            Some(open_for.clone())
                                        };
                                    cx.notify();
                                })),
                        ),
                )
                .child(
                    div()
                        .debug_selector(|| format!("{CALL_BAR}/hangup"))
                        .flex_none()
                        .child(
                            Button::new(SharedString::from(format!("phone-hangup-{id}")))
                                .label(tr("phone.calls.hang_up"))
                                .danger()
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.act(hangup.clone(), CallAction::Hangup, cx)
                                })),
                        ),
                )
        });
        Some(
            v_flex()
                .debug_selector(|| CALL_BAR.into())
                .flex_none()
                .w_full()
                .children(rows),
        )
    }
}
