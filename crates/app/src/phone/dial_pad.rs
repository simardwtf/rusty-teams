//! The dial pad of the Calls section, and the same keys as the DTMF keypad of a call.
//!
//! Emergency numbers are refused here first (spec 7.3, Review Focus 2): while the typed text is
//! one, the pad says to use a regular phone and Call stays disabled. The call service and the
//! dial encoder refuse them again.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Disableable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use phone_sip::CallId;
use state::phone::call_model::CallState;
use tokio::sync::oneshot;

use super::worker::{CallCommand, EMERGENCY, LiveCall};
use super::{Command, PhoneHub, Snapshot};
use crate::{i18n::tr, theme};

const KEYS: [char; 12] = ['1', '2', '3', '4', '5', '6', '7', '8', '9', '*', '0', '#'];
pub(super) const PAD_WIDTH: f32 = 240.;
const KEY_HEIGHT: f32 = 32.;
const DIAL_FAILED: &str = "phone.calls.error.dial";

/// What the text in the number field allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Typed {
    Empty,
    /// An emergency number in any spelling: refused, nothing is sent.
    Emergency,
    Number,
}

pub(super) fn typed(text: &str) -> Typed {
    let text = text.trim();
    if text.is_empty() {
        Typed::Empty
    } else if phone_core::is_emergency(text) {
        Typed::Emergency
    } else {
        Typed::Number
    }
}

/// The call DTMF keys act on: the current call, and only while it is established.
pub(super) fn dtmf_target<'a>(
    live: &'a [LiveCall],
    current: Option<&CallId>,
) -> Option<&'a CallId> {
    let current = current?;
    live.iter()
        .find(|call| &call.row.id == current)
        .filter(|call| matches!(call.row.state, CallState::Established { .. }))
        .map(|call| &call.row.id)
}

/// One Call activation until the engine answered: Enter and a click in the same frame, or a
/// double click, place one call.
#[derive(Default)]
struct DialGate {
    dialing: bool,
}

impl DialGate {
    fn open(&self) -> bool {
        !self.dialing
    }

    // Closes synchronously, before a second input in the same frame can dial again.
    fn activate<T>(&mut self, dial: impl FnOnce() -> T) -> Option<T> {
        if self.dialing {
            return None;
        }
        self.dialing = true;
        Some(dial())
    }

    fn done(&mut self) {
        self.dialing = false;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PadMode {
    /// Number field, keys and Call.
    Dial,
    /// Keys only; each key sends one DTMF tone on the current call.
    Dtmf,
}

pub(super) struct DialPad {
    hub: Entity<PhoneHub>,
    mode: PadMode,
    input: Entity<InputState>,
    gate: DialGate,
    error: Option<&'static str>,
    /// Tones sent on the call the keypad is open for.
    tones: String,
    _subscriptions: Vec<Subscription>,
}

impl DialPad {
    pub(super) fn new(
        hub: Entity<PhoneHub>,
        mode: PadMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx
            .new(|cx| InputState::new(window, cx).placeholder(tr("phone.calls.dial_placeholder")));
        let subscriptions =
            vec![
                cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
                    match event {
                        InputEvent::Change => {
                            this.error = None;
                            cx.notify();
                        }
                        InputEvent::PressEnter { .. } => this.submit(window, cx),
                        _ => {}
                    }
                }),
                cx.observe(&hub, |this, hub, cx| {
                    if this.mode == PadMode::Dtmf {
                        let view = &hub.read(cx).view;
                        if dtmf_target(&view.live, view.current.as_ref()).is_none() {
                            this.tones.clear();
                        }
                    }
                    cx.notify();
                }),
            ];
        Self {
            hub,
            mode,
            input,
            gate: DialGate::default(),
            error: None,
            tones: String::new(),
            _subscriptions: subscriptions,
        }
    }

    /// The last dial error, for the panel banner when the pad is not on screen.
    pub(super) fn error(&self) -> Option<&'static str> {
        self.error
    }

    /// Whether a Call button anywhere in the rail may place a call now.
    pub(super) fn can_dial(&self, view: &Snapshot) -> bool {
        self.gate.open() && view.can_call()
    }

    fn text(&self, cx: &App) -> String {
        self.input.read(cx).value().trim().to_owned()
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == PadMode::Dial {
            let text = self.text(cx);
            // The field already says why an emergency number does not go out.
            if typed(&text) != Typed::Emergency {
                self.dial(text, window, cx);
            }
        }
    }

    /// Places a call to `text` (the pad's field, a thread's number or a history row).
    pub(super) fn dial(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        match typed(&text) {
            Typed::Empty => return,
            Typed::Emergency => {
                self.error = Some(EMERGENCY);
                cx.notify();
                return;
            }
            Typed::Number => {}
        }
        let hub = self.hub.read(cx);
        if !hub.view.can_call() {
            return;
        }
        let commands = hub.commands.clone();
        let Some(answer) = self.gate.activate(|| {
            let (reply, answer) = oneshot::channel();
            let _ = commands.send(Command::Calls(CallCommand::Dial(text, reply)));
            answer
        }) else {
            return;
        };
        self.error = None;
        cx.spawn_in(window, async move |this, cx| {
            let result = answer.await.unwrap_or(Err(DIAL_FAILED));
            let _ = this.update_in(cx, |this, window, cx| {
                this.gate.done();
                match result {
                    Ok(()) => this
                        .input
                        .update(cx, |input, cx| input.set_value("", window, cx)),
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn press(&mut self, key: char, window: &mut Window, cx: &mut Context<Self>) {
        match self.mode {
            PadMode::Dial => {
                let text = format!("{}{key}", self.input.read(cx).value());
                self.input
                    .update(cx, |input, cx| input.set_value(text, window, cx));
                self.error = None;
            }
            PadMode::Dtmf => {
                let hub = self.hub.read(cx);
                let Some(call) = dtmf_target(&hub.view.live, hub.view.current.as_ref()) else {
                    return;
                };
                hub.request(Command::Calls(CallCommand::Dtmf(call.clone(), key)));
                self.tones.push(key);
            }
        }
        cx.notify();
    }

    fn keys(&self, root: &'static str, enabled: bool, cx: &mut Context<Self>) -> Div {
        v_flex()
            .w_full()
            .gap_1()
            .children(KEYS.chunks(3).map(|row| {
                h_flex().w_full().gap_1().children(row.iter().map(|&key| {
                    div()
                        .debug_selector(move || format!("{root}/key-{key}"))
                        .flex_1()
                        .child(
                            Button::new(SharedString::from(format!("{root}-key-{key}")))
                                .label(key.to_string())
                                .w_full()
                                .h(px(KEY_HEIGHT))
                                .disabled(!enabled)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.press(key, window, cx)
                                })),
                        )
                }))
            }))
    }
}

pub(super) const DIAL_PAD: &str = "shell/islands/main/phone-calls/dial-pad";
pub(super) const KEYPAD: &str = "shell/islands/main/phone-call-bar/keypad";

impl Render for DialPad {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = self.hub.read(cx).view.clone();
        if self.mode == PadMode::Dtmf {
            let enabled = dtmf_target(&view.live, view.current.as_ref()).is_some();
            return v_flex()
                .debug_selector(|| KEYPAD.into())
                .flex_none()
                .w(px(PAD_WIDTH))
                .px_3()
                .pb_2()
                .gap_1()
                .child(
                    div()
                        .h(px(20.))
                        .truncate()
                        .text_color(theme::text_muted())
                        .child(if self.tones.is_empty() {
                            tr("phone.calls.keypad_hint")
                        } else {
                            self.tones.clone()
                        }),
                )
                .child(self.keys(KEYPAD, enabled, cx))
                .into_any_element();
        }
        let text = self.text(cx);
        // Only the field: an emergency number dialled from a thread shows in the panel banner.
        let emergency = typed(&text) == Typed::Emergency;
        let call = typed(&text) == Typed::Number && self.can_dial(&view);
        let other_error = self.error.filter(|error| *error != EMERGENCY);
        v_flex()
            .id("phone-dial-pad")
            .size_full()
            .overflow_y_scrollbar()
            .p_3()
            .gap_2()
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(
                        div()
                            .debug_selector(|| format!("{DIAL_PAD}/number"))
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.input)),
                    )
                    .child(
                        div()
                            .debug_selector(|| format!("{DIAL_PAD}/call"))
                            .flex_none()
                            .child(
                                Button::new("phone-dial")
                                    .label(tr("phone.calls.call"))
                                    .primary()
                                    .disabled(!call)
                                    .on_click(
                                        cx.listener(|this, _, window, cx| this.submit(window, cx)),
                                    ),
                            ),
                    ),
            )
            .when(emergency, |pad| {
                pad.child(
                    div()
                        .debug_selector(|| format!("{DIAL_PAD}/emergency"))
                        .text_size(px(12.))
                        .text_color(theme::red_soft())
                        .child(tr("phone.calls.emergency")),
                )
            })
            .when_some(other_error, |pad, error| {
                pad.child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme::red_soft())
                        .child(tr(error)),
                )
            })
            .when(!emergency && !view.can_call(), |pad| {
                pad.child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme::text_muted())
                        .child(tr("phone.calls.error.not_ready")),
                )
            })
            .child(self.keys(DIAL_PAD, true, cx))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use gpui_kit::{
        AppContext as _, Entity, Keystroke, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent,
        PlatformInput, TestAppContext, VisualTestContext,
    };
    use state::phone::call_model::CallState;
    use tokio::sync::mpsc;

    use super::super::worker::{CallCommand, LiveCall, demo_snapshot};
    use super::super::{Command, PhoneHub};
    use super::{DialGate, DialPad, PadMode, Typed, dtmf_target, typed};

    const EMERGENCY_PATH: &str = "shell/islands/main/phone-calls/dial-pad/emergency";
    const CALL_PATH: &str = "shell/islands/main/phone-calls/dial-pad/call";
    const NINE: &str = "shell/islands/main/phone-calls/dial-pad/key-9";
    const ONE: &str = "shell/islands/main/phone-calls/dial-pad/key-1";

    #[test]
    fn every_emergency_spelling_is_refused_while_typing() {
        for text in [
            "911",
            "9-1-1",
            "112",
            "+44 999",
            "tel:911",
            "+1 911",
            "*67911",
            "sip:911@host;transport=tls",
            "９１１",
        ] {
            assert_eq!(typed(text), Typed::Emergency, "{text}");
        }
        assert_eq!(typed(""), Typed::Empty);
        assert_eq!(typed("  "), Typed::Empty);
        assert_eq!(typed("+1 438 555 0102"), Typed::Number);
        assert_eq!(typed("91"), Typed::Number, "a number still being typed");
    }

    fn call(id: &str, state: CallState) -> LiveCall {
        let mut row = state::phone::demo::ringing_row();
        row.id = phone_sip::CallId::new(id).unwrap();
        row.state = state;
        LiveCall {
            row,
            peer: phone_core::SmsPeer::Other("anonymous".into()),
        }
    }

    #[test]
    fn dtmf_keys_need_the_established_current_call() {
        let up = CallState::Established { since: Utc::now() };
        let a = phone_sip::CallId::new("a").unwrap();
        for state in [
            CallState::Dialing,
            CallState::Ringing,
            CallState::Incoming,
            CallState::Held,
            CallState::Closed {
                reason: "done".into(),
            },
        ] {
            let live = [call("a", state.clone())];
            assert_eq!(dtmf_target(&live, Some(&a)), None, "{state:?}");
        }
        let live = [call("b", CallState::Incoming), call("a", up.clone())];
        assert_eq!(dtmf_target(&live, Some(&a)), Some(&a));
        // Two established calls (no auto-hold): tones go to the current one only.
        let live = [call("a", up.clone()), call("b", up)];
        let b = phone_sip::CallId::new("b").unwrap();
        assert_eq!(dtmf_target(&live, Some(&b)), Some(&b));
        assert_eq!(dtmf_target(&live, None), None);
    }

    #[test]
    fn one_call_activation_until_the_engine_answers() {
        let mut gate = DialGate::default();
        let mut dials = 0;
        for _ in 0..2 {
            gate.activate(|| dials += 1);
        }
        assert_eq!(dials, 1);
        assert!(!gate.open());
        gate.done();
        assert!(gate.activate(|| ()).is_some());
    }

    fn pad(
        cx: &mut TestAppContext,
        mode: PadMode,
    ) -> (
        Entity<PhoneHub>,
        Entity<DialPad>,
        &mut VisualTestContext,
        mpsc::UnboundedReceiver<Command>,
    ) {
        cx.update(gpui_kit::init);
        let (commands, sent) = mpsc::unbounded_channel();
        let hub = cx.new(|_| PhoneHub {
            view: demo_snapshot(),
            commands,
        });
        let (pad, window_cx) =
            cx.add_window_view(|window, cx| DialPad::new(hub.clone(), mode, window, cx));
        (hub, pad, window_cx, sent)
    }

    fn click(window_cx: &mut VisualTestContext, path: &'static str) {
        let bounds = window_cx
            .debug_bounds(path)
            .unwrap_or_else(|| panic!("{path} missing"));
        window_cx.update(|window, cx| {
            for event in [
                PlatformInput::MouseDown(MouseDownEvent {
                    button: MouseButton::Left,
                    position: bounds.center(),
                    modifiers: Modifiers::default(),
                    click_count: 1,
                    first_mouse: false,
                }),
                PlatformInput::MouseUp(MouseUpEvent {
                    button: MouseButton::Left,
                    position: bounds.center(),
                    modifiers: Modifiers::default(),
                    click_count: 1,
                }),
            ] {
                window.dispatch_event(event, cx);
            }
        });
    }

    fn type_and_draw(window_cx: &mut VisualTestContext, pad: &Entity<DialPad>, text: &str) {
        let text = text.to_owned();
        window_cx.update(|window, cx| {
            pad.update(cx, |pad, cx| {
                pad.input
                    .update(cx, |input, cx| input.set_value(text, window, cx));
                pad.input.update(cx, |input, cx| input.focus(window, cx));
            });
            window.draw(cx).clear(cx);
        });
    }

    fn dials(sent: &mut mpsc::UnboundedReceiver<Command>) -> Vec<String> {
        let mut dials = Vec::new();
        while let Ok(command) = sent.try_recv() {
            if let Command::Calls(CallCommand::Dial(text, _)) = command {
                dials.push(text);
            }
        }
        dials
    }

    #[gpui_kit::test]
    fn typing_911_shows_use_a_regular_phone_and_call_stays_disabled(cx: &mut TestAppContext) {
        let _locale = crate::i18n::locale_test_lock();
        app_base::ui_locale::apply_locale("en");
        let (_, pad, window_cx, mut sent) = pad(cx, PadMode::Dial);
        for text in ["911", "9-1-1", "+44 999", "tel:911"] {
            type_and_draw(window_cx, &pad, text);
            assert!(
                window_cx.debug_bounds(EMERGENCY_PATH).is_some(),
                "{text}: the emergency message shows"
            );
            assert!(
                crate::i18n::tr("phone.calls.emergency").contains("regular phone"),
                "the message says to use a regular phone"
            );
            click(window_cx, CALL_PATH);
            window_cx.update(|window, cx| {
                window.dispatch_keystroke(Keystroke::parse("enter").unwrap(), cx);
            });
            window_cx.run_until_parked();
            assert!(dials(&mut sent).is_empty(), "{text}: nothing is dialled");
        }
        // Keys build an emergency number too.
        type_and_draw(window_cx, &pad, "");
        for key in [NINE, ONE, ONE] {
            click(window_cx, key);
        }
        window_cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(window_cx.debug_bounds(EMERGENCY_PATH).is_some());
        click(window_cx, CALL_PATH);
        assert!(dials(&mut sent).is_empty());
    }

    #[gpui_kit::test]
    fn enter_and_a_click_in_one_frame_dial_once(cx: &mut TestAppContext) {
        let (_, pad, window_cx, mut sent) = pad(cx, PadMode::Dial);
        type_and_draw(window_cx, &pad, "+1 438 555 0102");
        assert!(window_cx.debug_bounds(EMERGENCY_PATH).is_none());
        // No reply arrives: the dial stays in flight, as while the engine is answering.
        window_cx.update(|window, cx| {
            window.dispatch_keystroke(Keystroke::parse("enter").unwrap(), cx);
        });
        click(window_cx, CALL_PATH);
        assert_eq!(dials(&mut sent), ["+1 438 555 0102"]);
    }

    #[gpui_kit::test]
    fn dtmf_keys_send_only_on_the_established_current_call(cx: &mut TestAppContext) {
        let (hub, _pad, window_cx, mut sent) = pad(cx, PadMode::Dtmf);
        let tones = |sent: &mut mpsc::UnboundedReceiver<Command>| {
            let mut tones = Vec::new();
            while let Ok(command) = sent.try_recv() {
                if let Command::Calls(CallCommand::Dtmf(call, key)) = command {
                    tones.push((call.as_str().to_owned(), key));
                }
            }
            tones
        };
        // The demo call is still ringing.
        window_cx.update(|window, cx| window.draw(cx).clear(cx));
        click(window_cx, "shell/islands/main/phone-call-bar/keypad/key-1");
        assert!(tones(&mut sent).is_empty());
        window_cx.update(|window, cx| {
            hub.update(cx, |hub, _| {
                let mut live = hub.view.live.to_vec();
                live[0].row.state = CallState::Established { since: Utc::now() };
                hub.view.current = Some(live[0].row.id.clone());
                hub.view.live = live.into();
            });
            window.draw(cx).clear(cx);
        });
        click(window_cx, "shell/islands/main/phone-call-bar/keypad/key-1");
        click(window_cx, "shell/islands/main/phone-call-bar/keypad/key-#");
        assert_eq!(
            tones(&mut sent),
            [("demo-ring".to_owned(), '1'), ("demo-ring".to_owned(), '#')]
        );
        // On hold: the keys go quiet again.
        window_cx.update(|window, cx| {
            hub.update(cx, |hub, _| {
                let mut live = hub.view.live.to_vec();
                live[0].row.state = CallState::Held;
                hub.view.current = None;
                hub.view.live = live.into();
            });
            window.draw(cx).clear(cx);
        });
        click(window_cx, "shell/islands/main/phone-call-bar/keypad/key-1");
        assert!(tones(&mut sent).is_empty());
    }
}
