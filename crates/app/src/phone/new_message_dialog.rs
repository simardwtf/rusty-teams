use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{Dialog, DialogFooter};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Disableable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use phone_core::{CountryCode, PhoneNumber};

use super::{Command, PhoneHub, number_label};
use crate::{i18n::tr, theme};

struct NewMessage {
    hub: Entity<PhoneHub>,
    from: PhoneNumber,
    to: Entity<InputState>,
    _input: Subscription,
}

impl NewMessage {
    fn peer(&self, cx: &App) -> Option<PhoneNumber> {
        PhoneNumber::parse(&self.to.read(cx).value(), CountryCode::NANP).ok()
    }

    fn submit(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(peer) = self.peer(cx) {
            self.hub
                .read(cx)
                .request(Command::New(self.from.clone(), peer));
            window.close_dialog(cx);
        }
    }
}

impl Render for NewMessage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let valid = self.peer(cx).is_some();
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
                        .when(number == self.from, |button| button.primary())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.from = number.clone();
                            cx.notify();
                        }))
                });
        v_flex()
            .gap_2()
            .child(tr("phone.from"))
            .child(h_flex().flex_wrap().gap_1().children(choices))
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
                            .disabled(!valid)
                            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                    ),
            )
    }
}

pub(super) fn open(hub: Entity<PhoneHub>, window: &mut Window, cx: &mut App) {
    let Some(from) = hub
        .read(cx)
        .view
        .numbers
        .iter()
        .find(|n| n.sms_enabled)
        .map(|n| n.e164.clone())
    else {
        return;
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
