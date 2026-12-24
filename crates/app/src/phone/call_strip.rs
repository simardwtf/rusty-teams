//! The call strip at the top of the main window, on every page: Answer and Decline while a call
//! rings, Mute, Hold, Keypad and Hang up once it is up. The rows are drawn by `incoming_call` and
//! `call_bar`; this file owns what only calls need: the command in flight, its error, the call
//! clock and the DTMF keypad.

use std::collections::HashSet;
use std::time::Duration;

use gpui_kit::component::{WindowExt as _, v_flex};
use gpui_kit::*;
use phone_sip::CallId;
use state::phone::call_model::CallState;
use tokio::sync::oneshot;

use super::dial_pad::{DialPad, PadMode, dtmf_target};
use super::worker::{CallAction, CallCommand};
use super::{Command, PhoneHub, Snapshot, hub};
use crate::{i18n::tr, theme};

const CALL_CLOCK_TICK: Duration = Duration::from_secs(1);

pub(super) const STRIP: &str = "shell/phone-calls";

/// While a call rings the strip is above the splash, the image viewer and the dialogs (10 plus
/// their layer), below menus (100) and tooltips (200): a call must be answerable whatever covers
/// the page.
const RINGING_PRIORITY: usize = 50;

/// The keypad over the page, under the dialogs (10 plus their layer).
const KEYPAD_PRIORITY: usize = 5;

/// How far the keypad panel sits in from the window's right edge.
const KEYPAD_INSET: f32 = 12.;

pub struct CallStrip {
    pub(super) hub: Entity<PhoneHub>,
    pub(super) keypad: Entity<DialPad>,
    /// The call the keypad was opened for.
    pub(super) keypad_open: Option<CallId>,
    /// Calls with a command in flight: their buttons wait for the answer, so a double click
    /// sends one command.
    pub(super) busy: HashSet<CallId>,
    /// A layer (a dialog, a viewer, the splash) covers the column the strip is a row of; the
    /// shell says so each render.
    covered: bool,
    /// What the last command of a call answered with; shown while that call is live.
    call_error: Option<(CallId, &'static str)>,
    /// A repaint is scheduled for the call clock.
    ticking: bool,
    _subscriptions: Vec<Subscription>,
}

impl CallStrip {
    /// The strip of the app's phone hub, which must be installed.
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let hub = hub(cx);
        let keypad = cx.new(|cx| DialPad::new(hub.clone(), PadMode::Dtmf, window, cx));
        let subscriptions = vec![cx.observe(&hub, |this, hub, cx| {
            let view = &hub.read(cx).view;
            let live = |call: &CallId| view.live.iter().any(|live| &live.row.id == call);
            if this.keypad_open.as_ref().is_some_and(|call| !live(call)) {
                this.keypad_open = None;
            }
            if this
                .call_error
                .as_ref()
                .is_some_and(|(call, _)| !live(call))
            {
                this.call_error = None;
            }
            cx.notify();
        })];
        Self {
            hub,
            keypad,
            keypad_open: None,
            busy: HashSet::new(),
            covered: false,
            call_error: None,
            ticking: false,
            _subscriptions: subscriptions,
        }
    }

    /// Whether a layer covers the strip's row. A change repaints the strip, nothing else.
    pub fn set_covered(&mut self, covered: bool, cx: &mut Context<Self>) {
        if self.covered != covered {
            self.covered = covered;
            cx.notify();
        }
    }

    /// Sends one command for a call; the call's buttons stay disabled until it is answered.
    pub(super) fn act(&mut self, call: CallId, action: CallAction, cx: &mut Context<Self>) {
        if !self.busy.insert(call.clone()) {
            return;
        }
        let (reply, answer) = oneshot::channel();
        self.hub.read(cx).request(Command::Calls(CallCommand::Act(
            call.clone(),
            action,
            reply,
        )));
        self.call_error = None;
        cx.spawn(async move |this, cx| {
            let result = answer.await.unwrap_or(Err("phone.calls.error.action"));
            let _ = this.update(cx, |this, cx| {
                this.busy.remove(&call);
                this.call_error = result.err().map(|key| (call, key));
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    // Repaints once a second while a call is up, for its duration.
    fn tick(&mut self, view: &Snapshot, cx: &mut Context<Self>) {
        let up = view
            .live
            .iter()
            .any(|call| matches!(call.row.state, CallState::Established { .. }));
        if !up || self.ticking {
            return;
        }
        self.ticking = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(CALL_CLOCK_TICK).await;
            let _ = this.update(cx, |this, cx| {
                this.ticking = false;
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for CallStrip {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.hub.read(cx).view.live.is_empty() {
            // No call: no space, nothing to hit.
            return div().into_any_element();
        }
        let view = self.hub.read(cx).view.clone();
        self.tick(&view, cx);
        let ringing = self.incoming(&view, cx);
        let is_ringing = ringing.is_some();
        let bars = self.call_bars(&view, cx);
        // A window without the library's root (a unit test) has no dialogs.
        let dialog = window.root::<gpui_kit::base::Root>().flatten().is_some()
            && window.has_active_dialog(cx);
        let covered = self.covered || dialog;
        // The call's own buttons stay reachable over whatever covers the column; the keypad
        // would float over the layer, so it waits until the layer closes.
        let floating = (covered && !is_ringing)
            .then(|| self.floating_bar(&view, window, cx))
            .flatten();
        let target = dtmf_target(&view.live, view.current.as_ref());
        let keypad = !covered && target.is_some() && self.keypad_open.as_ref() == target;
        let error = self
            .call_error
            .as_ref()
            .filter(|(call, _)| view.live.iter().any(|live| &live.row.id == call))
            .map(|(_, key)| *key);
        // The keypad floats below the strip: the page does not move when it opens.
        let keypad = keypad.then(|| {
            let panel = div()
                .absolute()
                .top_full()
                .right(px(KEYPAD_INSET))
                .pt_2()
                .rounded_b(px(10.))
                .bg(theme::surface_raised())
                .shadow_md()
                .occlude()
                .child(self.keypad.clone());
            if is_ringing {
                panel.into_any_element()
            } else {
                deferred(panel)
                    .with_priority(KEYPAD_PRIORITY)
                    .into_any_element()
            }
        });
        let strip = v_flex()
            .debug_selector(|| STRIP.into())
            .relative()
            .flex_none()
            .w_full()
            .occlude()
            .children(ringing)
            .children(bars)
            .children(error.map(|key| {
                div()
                    .px_3()
                    .py_1()
                    .bg(theme::surface_raised())
                    .text_color(theme::red_soft())
                    .child(tr(key))
            }))
            .children(keypad)
            .children(floating);
        if is_ringing {
            // Deferred paints it over the page, the dialogs and the splash; the layout still
            // reserves its row in the shell's column, so the islands start below it. A press on
            // it stops here: a dialog's backdrop under it must not close.
            deferred(strip)
                .with_priority(RINGING_PRIORITY)
                .into_any_element()
        } else {
            // An answered call is a normal row of the column: dialogs and viewers cover it.
            strip.into_any_element()
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use gpui_kit::component::v_flex;
    use gpui_kit::{
        AppContext as _, Bounds, Context, Entity, IntoElement, Modifiers, ParentElement as _,
        Pixels, Point, Render, Styled as _, TestAppContext, VisualTestContext, Window, point,
    };
    use phone_sip::CallId;
    use state::phone::call_model::CallState;
    use tokio::sync::mpsc;

    use super::{CallStrip, STRIP};
    use crate::phone::share;
    use crate::phone::worker::{CallAction, CallCommand};
    use crate::phone::worker::{LiveCall, demo_snapshot};
    use crate::phone::{Command, PhoneHub};

    /// The strip in a column like the shell's: as tall as its rows, not as the window.
    struct Host(Entity<CallStrip>);

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            v_flex().size_full().child(self.0.clone())
        }
    }

    fn ringing(id: &str) -> LiveCall {
        let mut call = demo_snapshot().live[0].clone();
        call.row.id = CallId::new(id).unwrap();
        call
    }

    fn mount(
        cx: &mut TestAppContext,
        live: Vec<LiveCall>,
    ) -> (
        Entity<PhoneHub>,
        &mut VisualTestContext,
        mpsc::UnboundedReceiver<Command>,
    ) {
        cx.update(gpui_kit::init);
        let (commands, sent) = mpsc::unbounded_channel();
        let mut view = demo_snapshot();
        view.live = live.into();
        let hub = cx.new(|_| PhoneHub::new(view, commands));
        cx.update(|cx| share(hub.clone(), cx));
        let (_, window_cx) =
            cx.add_window_view(|window, cx| Host(cx.new(|cx| CallStrip::new(window, cx))));
        window_cx.update(|window, cx| window.draw(cx).clear(cx));
        (hub, window_cx, sent)
    }

    fn click_at(window_cx: &mut VisualTestContext, at: Point<Pixels>) {
        window_cx.simulate_click(at, Modifiers::default());
        window_cx.run_until_parked();
        window_cx.update(|window, cx| window.draw(cx).clear(cx));
    }

    fn click(window_cx: &mut VisualTestContext, path: &'static str) {
        let bounds = window_cx
            .debug_bounds(path)
            .unwrap_or_else(|| panic!("{path} missing"));
        click_at(window_cx, bounds.center());
    }

    fn acts(sent: &mut mpsc::UnboundedReceiver<Command>) -> Vec<(String, CallAction)> {
        let mut acts = Vec::new();
        while let Ok(command) = sent.try_recv() {
            if let Command::Calls(CallCommand::Act(call, action, _)) = command {
                acts.push((call.as_str().to_owned(), action));
            }
        }
        acts
    }

    #[gpui_kit::test]
    fn answer_sends_one_command_until_it_is_answered(cx: &mut TestAppContext) {
        let (_hub, window_cx, mut sent) = mount(cx, vec![ringing("call-a")]);
        click(window_cx, "shell/phone-calls/ringing/answer");
        click(window_cx, "shell/phone-calls/ringing/answer");
        assert_eq!(acts(&mut sent), [("call-a".to_owned(), CallAction::Accept)]);
    }

    #[gpui_kit::test]
    fn decline_sends_decline(cx: &mut TestAppContext) {
        let (_hub, window_cx, mut sent) = mount(cx, vec![ringing("call-a")]);
        click(window_cx, "shell/phone-calls/ringing/decline");
        assert_eq!(
            acts(&mut sent),
            [("call-a".to_owned(), CallAction::Decline)]
        );
    }

    #[gpui_kit::test]
    fn each_of_two_ringing_calls_acts_on_its_own(cx: &mut TestAppContext) {
        let (_hub, window_cx, mut sent) = mount(cx, vec![ringing("call-a"), ringing("call-b")]);
        let rows = window_cx.debug_bounds("shell/phone-calls/ringing").unwrap();
        let answer = window_cx
            .debug_bounds("shell/phone-calls/ringing/answer")
            .unwrap();
        let decline = window_cx
            .debug_bounds("shell/phone-calls/ringing/decline")
            .unwrap();
        let row = rows.size.height / 2.;
        let at = |button: Bounds<Pixels>, index: usize| {
            point(button.center().x, rows.top() + row * (index as f32 + 0.5))
        };
        click_at(window_cx, at(answer, 1));
        click_at(window_cx, at(decline, 0));
        let mut found = acts(&mut sent);
        found.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            found,
            [
                ("call-a".to_owned(), CallAction::Decline),
                ("call-b".to_owned(), CallAction::Accept),
            ]
        );
    }

    #[gpui_kit::test]
    fn a_failed_command_shows_its_error(cx: &mut TestAppContext) {
        let (_hub, window_cx, mut sent) = mount(cx, vec![ringing("call-a")]);
        click(window_cx, "shell/phone-calls/ringing/answer");
        let Ok(Command::Calls(CallCommand::Act(_, _, reply))) = sent.try_recv() else {
            panic!("no command sent");
        };
        let before = window_cx.debug_bounds(STRIP).unwrap().size.height;
        reply.send(Err("phone.calls.error.action")).ok();
        window_cx.run_until_parked();
        window_cx.update(|window, cx| window.draw(cx).clear(cx));
        let after = window_cx.debug_bounds(STRIP).unwrap().size.height;
        assert!(after > before, "the error row is drawn below the calls");
        // The buttons work again once the command is answered.
        click(window_cx, "shell/phone-calls/ringing/answer");
        assert_eq!(acts(&mut sent), [("call-a".to_owned(), CallAction::Accept)]);
    }

    #[gpui_kit::test]
    fn the_strip_is_empty_without_calls(cx: &mut TestAppContext) {
        let (hub, window_cx, _sent) = mount(cx, vec![ringing("call-a")]);
        assert!(window_cx.debug_bounds(STRIP).is_some());
        window_cx.update(|window, cx| {
            hub.update(cx, |hub, cx| {
                hub.view.live = Default::default();
                cx.notify();
            });
            window.draw(cx).clear(cx);
        });
        assert!(window_cx.debug_bounds(STRIP).is_none());
    }

    #[gpui_kit::test]
    fn an_answered_call_gets_the_bar_and_a_keypad_that_floats(cx: &mut TestAppContext) {
        let (hub, window_cx, mut sent) = mount(cx, vec![ringing("call-a")]);
        window_cx.update(|window, cx| {
            hub.update(cx, |hub, cx| {
                let mut live = hub.view.live.to_vec();
                live[0].row.state = CallState::Established { since: Utc::now() };
                hub.view.current = Some(live[0].row.id.clone());
                hub.view.live = live.into();
                cx.notify();
            });
            window.draw(cx).clear(cx);
        });
        assert!(
            window_cx
                .debug_bounds("shell/phone-calls/ringing")
                .is_none()
        );
        let strip = window_cx.debug_bounds(STRIP).unwrap();
        click(window_cx, "shell/phone-calls/bar/keypad-toggle");
        assert_eq!(
            window_cx.debug_bounds(STRIP).unwrap(),
            strip,
            "the keypad does not push anything"
        );
        click(window_cx, "shell/phone-keypad/key-5");
        click(window_cx, "shell/phone-calls/bar/hangup");
        let found: Vec<_> = {
            let mut all = Vec::new();
            while let Ok(command) = sent.try_recv() {
                match command {
                    Command::Calls(CallCommand::Dtmf(call, key)) => {
                        all.push((call.as_str().to_owned(), format!("dtmf {key}")))
                    }
                    Command::Calls(CallCommand::Act(call, action, _)) => {
                        all.push((call.as_str().to_owned(), format!("{action:?}")))
                    }
                    _ => {}
                }
            }
            all
        };
        assert_eq!(
            found,
            [
                ("call-a".to_owned(), "dtmf 5".to_owned()),
                ("call-a".to_owned(), "Hangup".to_owned())
            ]
        );
    }

    fn set_live(window_cx: &mut VisualTestContext, hub: &Entity<PhoneHub>, live: Vec<LiveCall>) {
        window_cx.update(|window, cx| {
            hub.update(cx, |hub, cx| {
                hub.view.current = live
                    .iter()
                    .find(|call| matches!(call.row.state, CallState::Established { .. }))
                    .map(|call| call.row.id.clone());
                hub.view.live = live.into();
                cx.notify();
            });
            window.draw(cx).clear(cx);
        });
    }

    fn up(mut call: LiveCall) -> LiveCall {
        call.row.state = CallState::Established { since: Utc::now() };
        call
    }

    #[gpui_kit::test]
    fn a_late_error_of_an_ended_call_never_shows_under_another_call(cx: &mut TestAppContext) {
        let (hub, window_cx, mut sent) = mount(cx, vec![ringing("call-a"), ringing("call-b")]);
        let rows = window_cx.debug_bounds("shell/phone-calls/ringing").unwrap();
        let answer = window_cx
            .debug_bounds("shell/phone-calls/ringing/answer")
            .unwrap();
        click_at(
            window_cx,
            point(answer.center().x, rows.top() + rows.size.height / 4.),
        );
        let Ok(Command::Calls(CallCommand::Act(call, _, reply))) = sent.try_recv() else {
            panic!("no command sent");
        };
        assert_eq!(call.as_str(), "call-a");
        // A ends; B keeps ringing and the late error of A arrives.
        set_live(window_cx, &hub, vec![ringing("call-b")]);
        let alone = window_cx.debug_bounds(STRIP).unwrap().size.height;
        reply.send(Err("phone.calls.error.action")).ok();
        window_cx.run_until_parked();
        window_cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(window_cx.debug_bounds(STRIP).unwrap().size.height, alone);
        // Nor under a call that rings later.
        set_live(window_cx, &hub, vec![ringing("call-c")]);
        assert_eq!(window_cx.debug_bounds(STRIP).unwrap().size.height, alone);
    }

    #[gpui_kit::test]
    fn the_keypad_belongs_to_the_call_it_was_opened_for(cx: &mut TestAppContext) {
        let (hub, window_cx, _sent) = mount(cx, vec![up(ringing("call-a")), ringing("call-b")]);
        set_live(
            window_cx,
            &hub,
            vec![up(ringing("call-a")), ringing("call-b")],
        );
        click(window_cx, "shell/phone-calls/bar/keypad-toggle");
        assert!(window_cx.debug_bounds("shell/phone-keypad").is_some());
        // A ends, B is answered: the keypad does not reopen for B.
        set_live(window_cx, &hub, vec![ringing("call-b")]);
        set_live(window_cx, &hub, vec![up(ringing("call-b"))]);
        assert!(window_cx.debug_bounds("shell/phone-calls/bar").is_some());
        assert!(window_cx.debug_bounds("shell/phone-keypad").is_none());
    }
}
