use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::{Disableable as _, h_flex, v_flex};
use gpui_kit::*;
use phone_store::{ConversationId, MessageId};
use state::phone::model::ComposerState;
use state::phone::send::SendError;
use tokio::sync::oneshot;

use super::{Command, PhoneHub};
use crate::{i18n::tr, theme};

const MIN_ROWS: usize = 1;
const MAX_ROWS: usize = 5;
// A claim that never shows up in a snapshot (the reload failed) must not lock the composer.
const CLAIM_PATIENCE: Duration = Duration::from_secs(3);

#[derive(Default)]
enum SendGate {
    #[default]
    Ready,
    Claiming,
    Pending(MessageId),
}

impl SendGate {
    fn enabled(&self, draft: ComposerState) -> bool {
        matches!(self, Self::Ready) && draft.can_send
    }

    // Close synchronously, before either Enter or a click can submit the same draft again.
    fn activate<T>(&mut self, draft: ComposerState, send: impl FnOnce() -> T) -> Option<T> {
        if !self.enabled(draft) {
            return None;
        }
        *self = Self::Claiming;
        Some(send())
    }

    fn claimed(&mut self, id: MessageId) {
        *self = Self::Pending(id);
    }

    fn failed(&mut self) {
        *self = Self::Ready;
    }

    fn pending(&self) -> Option<MessageId> {
        match self {
            Self::Pending(id) => Some(*id),
            _ => None,
        }
    }

    fn visible(&mut self, id: MessageId) {
        if matches!(self, Self::Pending(pending) if *pending == id) {
            *self = Self::Ready;
        }
    }
}

fn error_key(error: &SendError) -> &'static str {
    match error {
        SendError::DailyLimit => "phone.daily_limit",
        SendError::Paused => "phone.paused",
        SendError::NotANumber => "phone.error.not_a_number",
        _ => "phone.error.send",
    }
}

/// The draft of one conversation. Kept alive by the panel so a draft survives switching threads.
pub(super) struct Composer {
    hub: Entity<PhoneHub>,
    conversation: ConversationId,
    input: Entity<TextareaState>,
    gate: SendGate,
    error: Option<&'static str>,
    _subscriptions: Vec<Subscription>,
}

impl Composer {
    pub(super) fn new(
        hub: Entity<PhoneHub>,
        conversation: ConversationId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(MIN_ROWS, MAX_ROWS)
                .submit_on_enter(true)
                .placeholder(tr("phone.message_placeholder"))
        });
        let subscriptions =
            vec![
                cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
                    match event {
                        InputEvent::Change => cx.notify(),
                        InputEvent::PressEnter { shift: false, .. } => this.submit(window, cx),
                        _ => {}
                    }
                }),
                cx.observe(&hub, |this, _, cx| {
                    this.release_if_visible(cx);
                    cx.notify();
                }),
            ];
        Self {
            hub,
            conversation,
            input,
            gate: SendGate::default(),
            error: None,
            _subscriptions: subscriptions,
        }
    }

    pub(super) fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }

    fn release_if_visible(&mut self, cx: &App) {
        let Some(id) = self.gate.pending() else {
            return;
        };
        if self
            .hub
            .read(cx)
            .view
            .model
            .thread(self.conversation)
            .iter()
            .any(|row| row.id == id)
        {
            self.gate.visible(id);
        }
    }

    fn draft(&self, cx: &App) -> (String, ComposerState) {
        let text = self.input.read(cx).value().trim().to_owned();
        let state = self.hub.read(cx).view.model.composer(&text);
        (text, state)
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (body, draft) = self.draft(cx);
        let hub = self.hub.read(cx);
        if !hub.view.ready() {
            return;
        }
        let commands = hub.commands.clone();
        let conversation = self.conversation;
        let Some(reply) = self.gate.activate(draft, || {
            let (reply, answer) = oneshot::channel();
            let _ = commands.send(Command::Send(conversation, body, reply));
            answer
        }) else {
            return;
        };
        self.error = None;
        cx.spawn_in(window, async move |this, cx| {
            let result = reply.await.unwrap_or(Err(SendError::Stopped));
            let claimed = this.update_in(cx, |this, window, cx| {
                match &result {
                    Ok(id) => {
                        this.gate.claimed(*id);
                        this.input
                            .update(cx, |input, cx| input.set_value("", window, cx));
                        this.release_if_visible(cx);
                    }
                    Err(error) => {
                        this.gate.failed();
                        this.error = Some(error_key(error));
                    }
                }
                cx.notify();
                result.ok()
            });
            if let Ok(Some(id)) = claimed {
                cx.background_executor().timer(CLAIM_PATIENCE).await;
                let _ = this.update(cx, |this, cx| {
                    this.gate.visible(id);
                    cx.notify();
                });
            }
        })
        .detach();
        cx.notify();
    }
}

impl Render for Composer {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (_, draft) = self.draft(cx);
        let ready = self.hub.read(cx).view.ready();
        let send = ready && self.gate.enabled(draft);
        let counter = if draft.over_limit {
            theme::red_soft()
        } else {
            theme::text_muted()
        };
        v_flex()
            .debug_selector(|| "shell/islands/main/phone-thread/composer".into())
            .flex_none()
            .w_full()
            .gap_1()
            .p_3()
            .child(
                div()
                    .debug_selector(|| "shell/islands/main/phone-thread/composer/input".into())
                    .w_full()
                    .child(Textarea::new(&self.input)),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(12.))
                            .text_color(theme::red_soft())
                            .children(self.error.map(tr)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(12.))
                            .text_color(counter)
                            .child(format!("{}/{}", draft.count, draft.max)),
                    )
                    .child(
                        div()
                            .debug_selector(|| {
                                "shell/islands/main/phone-thread/composer/send".into()
                            })
                            .child(
                                Button::new("sms-send")
                                    .label(tr("phone.send"))
                                    .primary()
                                    .disabled(!send)
                                    .on_click(
                                        cx.listener(|this, _, window, cx| this.submit(window, cx)),
                                    ),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::SendGate;
    use phone_core::{DailyUsage, SmsRules};
    use phone_store::{DEFAULT_ACCOUNT, MessageId, PhoneStore};
    use state::phone::{model::PhoneModel, sync::SyncEvent};

    #[test]
    fn send_refuses_empty_long_and_exhausted_drafts() {
        let mut model = PhoneModel::new(DEFAULT_ACCOUNT, SmsRules::default());
        let gate = SendGate::default();
        assert!(!gate.enabled(model.composer("")));
        assert!(!gate.enabled(model.composer("  ")));
        assert!(gate.enabled(model.composer(&"é".repeat(160))));
        assert!(!gate.enabled(model.composer(&"é".repeat(161))));
        model
            .apply_event(
                &PhoneStore::open_in_memory().unwrap(),
                &SyncEvent::DailyUsage(DailyUsage::Exhausted),
            )
            .unwrap();
        assert!(!gate.enabled(model.composer("hello")));
    }

    #[test]
    fn double_activation_submits_once_until_the_claim_is_visible() {
        let mut gate = SendGate::default();
        let draft = PhoneModel::new(DEFAULT_ACCOUNT, SmsRules::default()).composer("hello");
        let mut sends = 0;
        for _ in 0..2 {
            gate.activate(draft, || sends += 1);
        }
        assert_eq!(sends, 1);
        gate.claimed(MessageId(7));
        gate.visible(MessageId(6));
        assert!(!gate.enabled(draft));
        gate.visible(MessageId(7));
        assert!(gate.enabled(draft));
    }

    #[test]
    fn a_refused_send_lets_the_same_draft_go_again_once() {
        let mut gate = SendGate::default();
        let draft = PhoneModel::new(DEFAULT_ACCOUNT, SmsRules::default()).composer("hello");
        assert!(gate.activate(draft, || ()).is_some());
        assert!(gate.activate(draft, || ()).is_none());
        gate.failed();
        assert!(gate.activate(draft, || ()).is_some());
        assert!(gate.activate(draft, || ()).is_none());
    }

    #[gpui_kit::test]
    fn enter_and_a_click_before_the_next_frame_send_once(cx: &mut gpui_kit::TestAppContext) {
        use super::super::{Command, PhoneHub, worker::demo_snapshot};
        use super::Composer;
        use gpui_kit::{
            AppContext as _, Keystroke, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent,
            PlatformInput,
        };

        cx.update(gpui_kit::init);
        let (commands, mut sent) = tokio::sync::mpsc::unbounded_channel();
        let view = demo_snapshot();
        let conversation = view.selected.expect("a demo conversation");
        let hub = cx.new(|_| PhoneHub::new(view, commands));
        let (composer, window_cx) =
            cx.add_window_view(|window, cx| Composer::new(hub.clone(), conversation, window, cx));
        window_cx.update(|window, cx| {
            composer.update(cx, |composer, cx| {
                composer
                    .input
                    .update(cx, |input, cx| input.set_value("hello", window, cx));
                composer.focus(window, cx);
            });
            window.draw(cx).clear(cx);
        });
        let send = window_cx
            .debug_bounds("shell/islands/main/phone-thread/composer/send")
            .expect("Send button");
        // Both inputs land before the next frame, so the Send button still looks enabled. No
        // reply arrives: the claim stays pending, as while the worker is still storing it.
        window_cx.update(|window, cx| {
            window.dispatch_keystroke(Keystroke::parse("enter").unwrap(), cx);
            window.dispatch_event(
                PlatformInput::MouseDown(MouseDownEvent {
                    button: MouseButton::Left,
                    position: send.center(),
                    modifiers: Modifiers::default(),
                    click_count: 1,
                    first_mouse: false,
                }),
                cx,
            );
            window.dispatch_event(
                PlatformInput::MouseUp(MouseUpEvent {
                    button: MouseButton::Left,
                    position: send.center(),
                    modifiers: Modifiers::default(),
                    click_count: 1,
                }),
                cx,
            );
        });
        let mut sends = Vec::new();
        while let Ok(command) = sent.try_recv() {
            if let Command::Send(conv, body, reply) = command {
                sends.push((conv, body, reply));
            }
        }
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0].0, conversation);
        assert_eq!(sends[0].1, "hello");
    }
}
