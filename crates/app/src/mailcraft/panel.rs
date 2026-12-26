//! What the MailCraft tab shows: MailCraft's own window, or a card that says why it is not there
//! and what the user can do about it. While Teams waits for MailCraft to quit there is a bar on
//! top. The tab is not covered while the screen is shared: a MailCraft window would not be either.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{Dialog, DialogFooter};
use gpui_kit::component::{WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::service::{MailCraft, MailCraftService};
use super::setup_card;
use super::tab::{Card, Moving, View};
use super::world::Held;
use crate::i18n::tr;
use crate::theme;

const CARD_WIDTH: f32 = 420.;
const DIALOG_WIDTH: f32 = 420.;
const CARD_RADIUS: f32 = 10.;

const PANEL_TAG: &str = "shell/islands/main";
pub const PAGE_TAG: &str = "shell/islands/main/mailcraft";
pub const CARD_TAG: &str = "shell/islands/main/mailcraft-card";
/// The card's first button.
pub const BUTTON_TAG: &str = "shell/islands/main/mailcraft-card/button";
/// "Open in its own window".
pub const OWN_WINDOW_TAG: &str = "shell/islands/main/mailcraft-card/own-window";
pub const END_DIALOG_TAG: &str = "mailcraft/end-dialog";
pub const END_CONFIRM_TAG: &str = "mailcraft/end-dialog/confirm";
pub const QUIT_BAR_TAG: &str = "shell/islands/main/mailcraft-quit";
pub const QUIT_NOW_TAG: &str = "shell/islands/main/mailcraft-quit/now";
pub const STAY_TAG: &str = "shell/islands/main/mailcraft-quit/stay";

pub struct MailCraftPanel {
    mailcraft: Option<Entity<MailCraft>>,
    shown: bool,
    /// The page takes the keyboard when it is drawn next: the user opened the tab, or pressed a
    /// button that brings MailCraft here.
    focus_page: bool,
    _observation: Option<Subscription>,
}

impl MailCraftPanel {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let mailcraft = MailCraftService::get(cx);
        let observation = mailcraft
            .as_ref()
            .map(|mailcraft| cx.observe(mailcraft, |_, _, cx| cx.notify()));
        // A window that goes away (an org switch, the tray) gives the tab up.
        let window = cx.entity_id();
        cx.on_release(move |panel, cx| {
            if let Some(mailcraft) = panel.mailcraft.clone() {
                mailcraft.update(cx, |mailcraft, cx| {
                    mailcraft.set_tab_shown(window, false, cx)
                });
            }
        })
        .detach();
        MailCraftPanel {
            mailcraft,
            shown: false,
            focus_page: false,
            _observation: observation,
        }
    }

    /// Whether the tab is on screen. MailCraft goes on running when it is not.
    pub fn set_shown(&mut self, shown: bool, cx: &mut Context<Self>) {
        if self.shown != shown {
            self.shown = shown;
            self.focus_page = shown;
            self.report_shown(cx);
        }
    }

    /// The window is no longer the one on screen, whatever tab it is on.
    pub fn release(&mut self, cx: &mut Context<Self>) {
        self.shown = false;
        self.report_shown(cx);
    }

    /// Every window has a panel, but there is one MailCraft: the service lets only the window
    /// that has the tab on screen decide.
    fn report_shown(&self, cx: &mut Context<Self>) {
        if let Some(mailcraft) = self.mailcraft.clone() {
            let (window, shown) = (cx.entity_id(), self.shown);
            mailcraft.update(cx, |mailcraft, cx| {
                mailcraft.set_tab_shown(window, shown, cx)
            });
        }
    }

    /// A button of a card that brings MailCraft here.
    fn button(
        &self,
        id: &'static str,
        label: String,
        act: fn(&mut MailCraft, &mut Context<MailCraft>),
        cx: &mut Context<Self>,
    ) -> Button {
        Button::new(id)
            .label(label)
            .primary()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.focus_page = true;
                if let Some(mailcraft) = this.mailcraft.clone() {
                    mailcraft.update(cx, act);
                }
            }))
    }

    fn card(&self, card: &Card, cx: &mut Context<Self>) -> Div {
        let end_offered = card.end_offered(cx.background_executor().now());
        let (title, body): (String, String) = match card {
            Card::AlreadyOpen { moving, .. } => match moving {
                Moving::Asked => (tr("mailcraft.moving_title"), tr("mailcraft.moving_body")),
                Moving::NotOffered => (
                    tr("mailcraft.already_open_title"),
                    tr("mailcraft.already_open_body"),
                ),
                Moving::Offered { again: false } => (
                    tr("mailcraft.already_open_title"),
                    tr("mailcraft.already_open_move_body"),
                ),
                Moving::Offered { again: true } => (
                    tr("mailcraft.already_open_title"),
                    tr("mailcraft.move_failed"),
                ),
            },
            Card::Busy { .. } => (tr("mailcraft.busy_title"), tr("mailcraft.busy_body")),
            Card::Other { .. } => (tr("mailcraft.other_title"), tr("mailcraft.other_body")),
            Card::Closed => (tr("mailcraft.closed_title"), String::new()),
            Card::Crashed => (tr("mailcraft.crashed_title"), tr("mailcraft.crashed_body")),
            Card::Stopped => (tr("mailcraft.stopped_title"), tr("mailcraft.stopped_body")),
            Card::Failed(why) => (tr("mailcraft.failed_title"), why.clone()),
            // The setup card stands for it.
            Card::Missing => (tr("mailcraft.setup_title"), tr("mailcraft.setup_body")),
        };
        let first = match card {
            Card::AlreadyOpen {
                moving: Moving::Offered { .. },
                ..
            } => Some(self.button(
                "mailcraft-move",
                tr("mailcraft.move_here"),
                MailCraft::move_here,
                cx,
            )),
            Card::Busy { held, ending, .. } if end_offered => {
                let held = *held;
                let label = match ending {
                    true => tr("mailcraft.ending"),
                    false => tr("mailcraft.end"),
                };
                Some(
                    Button::new("mailcraft-end")
                        .label(label)
                        .danger()
                        .on_click(move |_, window, cx| ask_to_end(held, window, cx)),
                )
            }
            Card::Closed | Card::Crashed | Card::Stopped => Some(self.button(
                "mailcraft-open-again",
                tr("mailcraft.open_again"),
                MailCraft::open_again,
                cx,
            )),
            Card::Failed(_) => Some(self.button(
                "mailcraft-try-again",
                tr("mailcraft.try_again"),
                MailCraft::open_again,
                cx,
            )),
            _ => None,
        };
        // The demo has no MailCraft for a window of its own.
        let installed = self
            .mailcraft
            .as_ref()
            .is_some_and(|mailcraft| mailcraft.read(cx).install().is_some());
        let own_window = (installed && matches!(card, Card::Failed(_))).then(|| {
            Button::new("mailcraft-own-window")
                .label(tr("mailcraft.own_window"))
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Some(mailcraft) = this.mailcraft.clone() {
                        mailcraft.update(cx, |mailcraft, cx| mailcraft.open_in_its_own_window(cx));
                    }
                }))
        });
        frame()
            .child(
                div()
                    .text_size(px(16.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::text())
                    .child(title),
            )
            .when(!body.is_empty(), |card| {
                card.child(div().text_color(theme::text_muted()).child(body))
            })
            .when(first.is_some() || own_window.is_some(), |card| {
                card.child(
                    h_flex()
                        .flex_wrap()
                        .gap_2()
                        .children(
                            first.map(|button| {
                                div().debug_selector(|| BUTTON_TAG.into()).child(button)
                            }),
                        )
                        .children(own_window.map(|button| {
                            div().debug_selector(|| OWN_WINDOW_TAG.into()).child(button)
                        })),
                )
            })
    }

    fn quit_bar(&self, cx: &mut Context<Self>) -> Div {
        let act = |act: fn(&mut MailCraft, &mut Context<MailCraft>)| {
            cx.listener(move |this: &mut Self, _: &ClickEvent, _, cx| {
                if let Some(mailcraft) = this.mailcraft.clone() {
                    mailcraft.update(cx, act);
                }
            })
        };
        h_flex()
            .debug_selector(|| QUIT_BAR_TAG.into())
            .w_full()
            .flex_none()
            .flex_wrap()
            .items_center()
            .gap_2()
            .px_4()
            .py_2()
            .bg(theme::surface_raised())
            .child(
                div()
                    .flex_1()
                    .min_w(px(200.))
                    .text_color(theme::text())
                    .child(tr("mailcraft.quit_waits")),
            )
            .child(
                div().debug_selector(|| QUIT_NOW_TAG.into()).child(
                    Button::new("mailcraft-quit-now")
                        .label(tr("mailcraft.quit_now"))
                        .on_click(act(MailCraft::quit_without_waiting)),
                ),
            )
            .child(
                div().debug_selector(|| STAY_TAG.into()).child(
                    Button::new("mailcraft-stay")
                        .label(tr("mailcraft.dont_quit"))
                        .primary()
                        .on_click(act(MailCraft::stay)),
                ),
            )
    }
}

/// The box of a card.
fn frame() -> Div {
    v_flex()
        .debug_selector(|| CARD_TAG.into())
        .w_full()
        .max_w(px(CARD_WIDTH))
        .gap_3()
        .p_5()
        .rounded(px(CARD_RADIUS))
        .bg(theme::popup())
}

/// "End MailCraft" asks once more, and says what it costs.
fn ask_to_end(held: Held, window: &mut Window, cx: &mut App) {
    window.open_dialog(cx, move |dialog: Dialog, _, _| {
        dialog
            .title(tr("mailcraft.end_title"))
            .w(px(DIALOG_WIDTH))
            .child(
                div()
                    .debug_selector(|| END_DIALOG_TAG.into())
                    .text_color(theme::text())
                    .child(tr("mailcraft.end_body")),
            )
            .footer(
                DialogFooter::new()
                    .child(
                        Button::new("mailcraft-end-cancel")
                            .primary()
                            .label(tr("common.cancel"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        div().debug_selector(|| END_CONFIRM_TAG.into()).child(
                            Button::new("mailcraft-end-confirm")
                                .danger()
                                .label(tr("mailcraft.end"))
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    if let Some(mailcraft) = MailCraftService::get(cx) {
                                        mailcraft.update(cx, |mailcraft, cx| {
                                            mailcraft.end_by_force(held, cx)
                                        });
                                    }
                                }),
                        ),
                    ),
            )
    });
}

impl Render for MailCraftPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Another window may have had the tab since this one was last drawn.
        if self.shown {
            self.report_shown(cx);
        }
        let (view, quit_bar) = match &self.mailcraft {
            Some(mailcraft) => {
                let mailcraft = mailcraft.read(cx);
                (mailcraft.view(), mailcraft.quit_bar())
            }
            None => (View::Nothing, false),
        };
        let centred = |card: Div| {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .p_4()
                .child(card)
                .into_any_element()
        };
        let body = match view {
            View::Page(page) => {
                if std::mem::take(&mut self.focus_page) {
                    let focus = page.read(cx).focus_handle().clone();
                    window.focus(&focus, cx);
                }
                div()
                    .debug_selector(|| PAGE_TAG.into())
                    .size_full()
                    .child(page)
                    .into_any_element()
            }
            View::Card(card) => centred(self.card(&card, cx)),
            View::Setup => match &self.mailcraft {
                Some(mailcraft) => centred(frame().child(setup_card::inline(mailcraft.read(cx)))),
                None => div().into_any_element(),
            },
            View::Nothing => div().into_any_element(),
        };
        v_flex()
            .debug_selector(|| PANEL_TAG.into())
            .flex_1()
            .min_w_0()
            .size_full()
            .rounded(px(CARD_RADIUS))
            .bg(theme::surface())
            .overflow_hidden()
            .when(quit_bar, |panel| panel.child(self.quit_bar(cx)))
            .child(div().flex_1().min_h_0().w_full().child(body))
    }
}
