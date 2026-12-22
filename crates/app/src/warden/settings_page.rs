//! Settings → Warden: the server address of the web vault, and "Forget this device".

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{Forgetting, Warden};
use crate::i18n::tr;
use crate::theme;
use crate::views::settings_rows::{ROW_INSET, control_row, stacked_field, text_button};

pub const ADDRESS_TAG: &str = "settings/warden/address";
pub const FORGET_TAG: &str = "settings/warden/forget";

pub struct WardenSettings {
    warden: Entity<Warden>,
    address: Entity<InputState>,
    /// The text key of what is wrong with the address.
    problem: Option<&'static str>,
    confirming: bool,
    _subscriptions: [Subscription; 2],
}

/// The page of the settings dialog, when the app installed the tab.
pub fn open(window: &mut Window, cx: &mut App) -> Option<AnyView> {
    let warden = Warden::get(cx)?;
    Some(cx.new(|cx| WardenSettings::new(warden, window, cx)).into())
}

impl WardenSettings {
    fn new(warden: Entity<Warden>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let saved = warden.read(cx).address().unwrap_or_default().to_owned();
        let address = cx.new(|cx| InputState::new(window, cx));
        address.update(cx, |input, cx| input.set_value(saved, window, cx));
        let subscriptions = [
            cx.subscribe_in(
                &address,
                window,
                |this, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                        this.save(window, cx);
                    }
                },
            ),
            cx.observe(&warden, |_, _, cx| cx.notify()),
        ];
        WardenSettings {
            warden,
            address,
            problem: None,
            confirming: false,
            _subscriptions: subscriptions,
        }
    }

    /// Saves the typed address; a refused one stays in the field with its reason beside it.
    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.address.read(cx).value().to_string();
        let result = self
            .warden
            .update(cx, |warden, cx| warden.set_address(&text, cx));
        self.problem = result.err();
        if result.is_ok() {
            // The field shows the address as it was saved.
            let saved = self
                .warden
                .read(cx)
                .address()
                .unwrap_or_default()
                .to_owned();
            if saved != text {
                self.address
                    .update(cx, |input, cx| input.set_value(saved, window, cx));
            }
        }
        cx.notify();
    }

    fn forget_row(&self, cx: &mut Context<Self>) -> Div {
        let state = self.warden.read(cx).forgetting();
        let working = state == Forgetting::Working;
        let detail = match state {
            Forgetting::Done => tr("warden.forget_done"),
            Forgetting::InUse => tr("warden.forget_in_use"),
            Forgetting::Failed => tr("warden.forget_failed"),
            Forgetting::Working => tr("warden.forget_working"),
            Forgetting::Idle => tr("warden.forget_detail"),
        };
        let buttons = h_flex()
            .gap_2()
            .when(self.confirming && !working, |buttons| {
                buttons.child(
                    text_button("warden-forget-cancel", tr("common.cancel")).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.confirming = false;
                            cx.notify();
                        },
                    )),
                )
            })
            .child(
                div().debug_selector(|| FORGET_TAG.into()).child(
                    text_button(
                        "warden-forget",
                        tr(if self.confirming {
                            "warden.forget_confirm"
                        } else {
                            "warden.forget"
                        }),
                    )
                    .when(working, |button| {
                        button.opacity(0.4).cursor_default().hover(|button| button)
                    })
                    .when(!working, |button| {
                        button.on_click(cx.listener(|this, _, _, cx| {
                            if !this.confirming {
                                this.confirming = true;
                                cx.notify();
                                return;
                            }
                            this.confirming = false;
                            this.warden.update(cx, |warden, cx| warden.forget(cx));
                        }))
                    }),
                ),
            );
        control_row(tr("warden.forget"), detail, buttons)
    }
}

impl Render for WardenSettings {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .w_full()
            .child(
                div()
                    .debug_selector(|| ADDRESS_TAG.into())
                    .w_full()
                    .child(stacked_field(
                        tr("warden.address_label"),
                        tr("warden.address_detail"),
                        Input::new(&self.address),
                    )),
            )
            .when_some(self.problem, |page, key| {
                page.child(
                    div()
                        .px(px(ROW_INSET))
                        .pb(px(6.))
                        .text_size(px(13.))
                        .text_color(theme::red_soft())
                        .child(tr(key)),
                )
            })
            .child(self.forget_row(cx))
    }
}
