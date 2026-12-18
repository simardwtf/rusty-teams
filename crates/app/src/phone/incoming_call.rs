//! Ringing calls in the Phone rail: one row per call with Answer and Decline. A call that rings
//! while another is up gets its own row; nothing is held automatically (spec 7.3).

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Disableable as _, h_flex, v_flex};
use gpui_kit::*;
use phone_core::SmsPeer;
use state::phone::call_model::CallState;

use super::worker::CallAction;
use super::{PhonePanel, Snapshot, call_title, number_label};
use crate::{i18n::tr, theme};

pub(super) const RINGING: &str = "shell/islands/main/phone-ringing";

impl PhonePanel {
    pub(super) fn incoming(&self, view: &Snapshot, cx: &mut Context<Self>) -> Option<Div> {
        let ringing: Vec<_> = view
            .live
            .iter()
            .filter(|call| call.row.state == CallState::Incoming)
            .collect();
        if ringing.is_empty() {
            return None;
        }
        let rows = ringing.into_iter().map(|call| {
            let title = call_title(view, &call.peer);
            let number = match &call.peer {
                SmsPeer::Number(number) if number_label(number) != title => {
                    Some(number_label(number))
                }
                _ => None,
            };
            let busy = self.busy.contains(&call.row.id);
            let (answer, decline) = (call.row.id.clone(), call.row.id.clone());
            let id = call.row.id.as_str().to_owned();
            h_flex()
                .w_full()
                .px_3()
                .py_2()
                .gap_2()
                .bg(theme::surface_raised())
                .border_l_4()
                .border_color(theme::accent())
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme::text_muted())
                                .child(tr("phone.calls.incoming_call")),
                        )
                        .child(
                            div()
                                .truncate()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(title),
                        )
                        .children(number.map(|number| {
                            div()
                                .truncate()
                                .text_size(px(12.))
                                .text_color(theme::text_muted())
                                .child(number)
                        })),
                )
                .child(
                    div()
                        .debug_selector(|| format!("{RINGING}/answer"))
                        .flex_none()
                        .child(
                            Button::new(SharedString::from(format!("phone-answer-{id}")))
                                .label(tr("phone.calls.answer"))
                                .success()
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.act(answer.clone(), CallAction::Accept, cx)
                                })),
                        ),
                )
                .child(
                    div()
                        .debug_selector(|| format!("{RINGING}/decline"))
                        .flex_none()
                        .child(
                            Button::new(SharedString::from(format!("phone-decline-{id}")))
                                .label(tr("phone.calls.decline"))
                                .danger()
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.act(decline.clone(), CallAction::Decline, cx)
                                })),
                        ),
                )
        });
        Some(
            v_flex()
                .debug_selector(|| RINGING.into())
                .flex_none()
                .w_full()
                .children(rows),
        )
    }
}

/// Answer or Decline on a ring toast, for the call that toast was shown for. Goes the same way
/// as the row's buttons.
#[cfg(target_os = "linux")]
pub(super) fn reply_from_toast(hub: &super::PhoneHub, reply: state::phone::notify::RingReply) {
    use state::phone::notify::RingReply;

    use super::worker::{CallCommand, Command};

    let (call, action) = match reply {
        RingReply::Answer(call) => (call, CallAction::Accept),
        RingReply::Decline(call) => (call, CallAction::Decline),
    };
    let (done, answer) = tokio::sync::oneshot::channel();
    hub.request(Command::Calls(CallCommand::Act(call, action, done)));
    app_base::runtime::handle().spawn(async move {
        if let Ok(Err(key)) = answer.await {
            log::warn!("phone: {action:?} from the desktop toast failed: {key}");
        }
    });
}
