use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{Dialog, DialogFooter};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Disableable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use phone_core::{CountryCode, PhoneNumber};

use state::phone::account_choice;

use super::worker::Snapshot;
use super::{Command, PhoneHub, number_label};
use crate::{i18n::tr, theme};

/// The default number, when it can send texts; no other number is ever picked for the owner.
fn default_from(view: &Snapshot) -> Option<PhoneNumber> {
    account_choice::default_number(&view.settings, &view.numbers)
        .filter(|number| number.sms_enabled)
        .map(|number| number.e164.clone())
}

struct NewMessage {
    hub: Entity<PhoneHub>,
    from: Option<PhoneNumber>,
    to: Entity<InputState>,
    _input: Subscription,
}

impl NewMessage {
    fn peer(&self, cx: &App) -> Option<PhoneNumber> {
        PhoneNumber::parse(&self.to.read(cx).value(), CountryCode::NANP).ok()
    }

    fn submit(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let (Some(from), Some(peer)) = (self.from.clone(), self.peer(cx)) {
            self.hub.read(cx).request(Command::New(from, peer));
            window.close_dialog(cx);
        }
    }
}

impl Render for NewMessage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let valid = self.peer(cx).is_some();
        let sendable = valid && self.from.is_some();
        let numbers = self.hub.read(cx).view.numbers.clone();
        let choices =
            numbers
                .iter()
                .filter(|n| n.sms_enabled)
                .enumerate()
                .map(|(index, number)| {
                    let number = number.e164.clone();
                    Button::new(("sms-from", index))
                        .label(number_label(&number))
                        .when(self.from.as_ref() == Some(&number), |button| {
                            button.primary()
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.from = Some(number.clone());
                            cx.notify();
                        }))
                });
        v_flex()
            .gap_2()
            .child(tr("phone.from"))
            .child(h_flex().flex_wrap().gap_1().children(choices))
            .when(self.from.is_none(), |form| {
                form.child(
                    div()
                        .text_color(theme::text_muted())
                        .child(tr("phone.pick_from")),
                )
            })
            .child(tr("phone.to"))
            .child(Input::new(&self.to))
            .when(!valid && !self.to.read(cx).value().is_empty(), |form| {
                form.child(
                    div()
                        .text_color(theme::red_soft())
                        .child(tr("phone.invalid")),
                )
            })
            .child(
                DialogFooter::new()
                    .child(
                        Button::new("sms-cancel")
                            .label(tr("common.cancel"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("sms-open")
                            .label(tr("phone.open"))
                            .primary()
                            .disabled(!sendable)
                            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                    ),
            )
    }
}

pub(super) fn open(hub: Entity<PhoneHub>, window: &mut Window, cx: &mut App) {
    let from = {
        let view = &hub.read(cx).view;
        if !view.numbers.iter().any(|n| n.sms_enabled) {
            return;
        }
        default_from(view)
    };
    let to = cx.new(|cx| InputState::new(window, cx).placeholder(tr("phone.number")));
    let form = cx.new(|cx: &mut Context<NewMessage>| {
        let input =
            cx.subscribe_in(
                &to,
                window,
                |this, _, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => cx.notify(),
                    InputEvent::PressEnter { .. } => this.submit(window, cx),
                    _ => {}
                },
            );
        NewMessage {
            hub,
            from,
            to: to.clone(),
            _input: input,
        }
    });
    window.open_dialog(cx, move |dialog: Dialog, _, _| {
        dialog
            .title(tr("phone.new"))
            .w(px(420.))
            .child(form.clone())
    });
    window.defer(cx, move |window, cx| {
        to.update(cx, |field, cx| field.focus(window, cx))
    });
}

#[cfg(test)]
mod tests {
    use super::default_from;
    use crate::phone::worker::demo_snapshot;

    #[test]
    fn new_message_preselects_only_the_default_number() {
        let mut view = demo_snapshot();
        let own = view.numbers[0].e164.clone();
        view.settings.default_number = None;
        assert_eq!(default_from(&view), None, "no choice, no preselection");
        view.settings.default_number = Some(own.as_e164().to_owned());
        view.numbers = view
            .numbers
            .iter()
            .cloned()
            .map(|mut number| {
                number.sms_enabled = true;
                number
            })
            .collect();
        assert_eq!(default_from(&view), Some(own.clone()));
        // A default number without SMS is never preselected, whatever else has SMS.
        view.numbers = view
            .numbers
            .iter()
            .cloned()
            .map(|mut number| {
                number.sms_enabled = number.e164 != own;
                number
            })
            .collect();
        assert_eq!(default_from(&view), None);
        // A default number the last sync does not list is no choice either.
        view.settings.default_number = Some("+19995550123".into());
        assert_eq!(default_from(&view), None);
    }
}
