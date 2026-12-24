//! Ringing calls in the call strip: one row per call with Answer and Decline. A call that rings
//! while another is up gets its own row; nothing is held automatically (spec 7.3).

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Disableable as _, h_flex, v_flex};
use gpui_kit::*;
use phone_core::SmsPeer;
use state::phone::call_model::CallState;

use super::call_strip::CallStrip;
use super::worker::CallAction;
use super::{Snapshot, call_title, number_label};
use crate::{i18n::tr, theme};

pub(super) const RINGING: &str = "shell/phone-calls/ringing";

impl CallStrip {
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
                .py_1()
                .gap_2()
                .items_center()
                .bg(theme::surface_raised())
                .border_l_4()
                .border_color(theme::accent())
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(11.))
                                .line_height(px(14.))
                                .text_color(theme::text_muted())
                                .child(tr("phone.calls.incoming_call")),
                        )
                        // The number shares the name's line: a ringing call costs the page
                        // two lines, not three.
                        .child(
                            h_flex()
                                .gap_2()
                                .line_height(px(18.))
                                .child(
                                    div()
                                        .truncate()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(title),
                                )
                                .children(number.map(|number| {
                                    div()
                                        .flex_none()
                                        .text_size(px(12.))
                                        .text_color(theme::text_muted())
                                        .child(number)
                                })),
                        ),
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

/// What a click on a ring toast asks for, for the call that toast was shown for. Answer and
/// Decline go the same way as the strip's buttons; a click on the pop-up itself opens the main
/// window, where the strip shows the call.
#[cfg(target_os = "linux")]
pub(super) fn reply_from_toast(
    hub: &super::PhoneHub,
    reply: state::phone::notify::RingReply,
    cx: &mut App,
) {
    use state::phone::notify::RingReply;

    use super::worker::{CallCommand, Command};

    let (call, action) = match reply {
        RingReply::Answer(call) => (call, CallAction::Accept),
        RingReply::Decline(call) => (call, CallAction::Decline),
        RingReply::Show(_) => return crate::main_window::show(cx),
    };
    let (done, answer) = tokio::sync::oneshot::channel();
    hub.request(Command::Calls(CallCommand::Act(call, action, done)));
    app_base::runtime::handle().spawn(async move {
        if let Ok(Err(key)) = answer.await {
            log::warn!("phone: {action:?} from the desktop toast failed: {key}");
        }
    });
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use gpui_kit::{AppContext as _, TestAppContext};
    use state::phone::notify::RingReply;

    use super::reply_from_toast;
    use crate::phone::{PhoneHub, worker::demo_snapshot};

    #[gpui_kit::test]
    fn a_click_on_the_pop_up_opens_a_main_window_closed_into_the_tray(cx: &mut TestAppContext) {
        let opened = Rc::new(Cell::new(0));
        let counter = opened.clone();
        let (commands, mut sent) = tokio::sync::mpsc::unbounded_channel();
        let hub = cx.new(|_| PhoneHub::new(demo_snapshot(), commands));
        let call = demo_snapshot().live[0].row.id.clone();
        cx.update(|cx| {
            // The first open is the app's start; the window is gone since: closed into the tray.
            crate::main_window::install(
                move |_| {
                    counter.set(counter.get() + 1);
                    None
                },
                cx,
            );
            assert_eq!(opened.get(), 1);
            hub.update(cx, |hub, cx| {
                reply_from_toast(hub, RingReply::Show(call), cx)
            });
        });
        cx.run_until_parked();
        assert_eq!(opened.get(), 2, "the window opens again");
        assert!(
            sent.try_recv().is_err(),
            "the call is neither answered nor declined"
        );
    }
}
