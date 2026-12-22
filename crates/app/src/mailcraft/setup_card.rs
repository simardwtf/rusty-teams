//! "MailCraft is a separate program": a dialog when the launcher finds MailCraft missing or too
//! old or a start fails, and the top of Settings → MailCraft. It gives hints and links only:
//! Teams never downloads or installs MailCraft.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{Dialog, DialogFooter};
use gpui_kit::component::{WindowExt as _, h_flex, v_flex};
use gpui_kit::*;

use super::Availability;
use super::service::{MailCraft, MailCraftService};
use crate::i18n::{tr, tr_with};
use crate::theme;

const RELEASES_URL: &str = "https://github.com/UCSLabs/mailcraft/releases";
const SITE_URL: &str = "https://mailcraft.work";
const SITE_LABEL: &str = "mailcraft.work";
const ARTCRAFT_URL: &str = "https://github.com/storytold/craft-launcher";
/// A product name, the same in every language.
const ARTCRAFT_LABEL: &str = "ArtCraft Launcher";
const DIALOG_WIDTH: f32 = 460.;
const CARD_PADDING: f32 = 12.;
pub const SETUP_CARD_TAG: &str = "mailcraft/setup-card";

/// The card as a dialog. It draws from the current state, so "Check again" can show what it
/// found when it opens again.
pub fn open(window: &mut Window, cx: &mut App) {
    window.open_dialog(cx, |dialog: Dialog, _, cx| {
        let lines = MailCraftService::get(cx)
            .map(|mailcraft| lines(mailcraft.read(cx)))
            .unwrap_or_default();
        dialog
            .title(tr("mailcraft.setup_title"))
            .w(px(DIALOG_WIDTH))
            .child(body(lines))
            .footer(
                DialogFooter::new()
                    .child(
                        Button::new("mailcraft-setup-check")
                            .label(tr("mailcraft.check_again"))
                            .on_click(|_, window, cx| {
                                window.close_dialog(cx);
                                if let Some(mailcraft) = MailCraftService::get(cx) {
                                    mailcraft.update(cx, |mailcraft, cx| {
                                        mailcraft.check_again_from_card(cx)
                                    });
                                }
                            }),
                    )
                    .child(releases_button("mailcraft-setup-releases").primary()),
            )
    });
}

/// The card at the top of Settings → MailCraft, with its buttons inline.
pub fn inline(mailcraft: &MailCraft) -> Div {
    v_flex()
        .w_full()
        .p(px(CARD_PADDING))
        .gap(px(12.))
        .rounded(px(8.))
        .bg(theme::surface_raised())
        .child(
            div()
                .text_size(px(14.))
                .line_height(px(20.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme::text())
                .child(tr("mailcraft.setup_title")),
        )
        .child(body(lines(mailcraft)))
        .child(
            h_flex()
                .gap(px(8.))
                .child(check_again_button("mailcraft-settings-check"))
                .child(releases_button("mailcraft-settings-releases")),
        )
}

fn lines(mailcraft: &MailCraft) -> Vec<String> {
    let mut lines = vec![tr("mailcraft.setup_body")];
    if let Availability::TooOld { found } = &mailcraft.model().availability {
        lines.push(tr_with(
            "mailcraft.setup_too_old",
            &[
                ("found", found),
                ("need", mailcraft_link::MIN_MAILCRAFT_VERSION),
            ],
        ));
    }
    lines
}

fn body(lines: Vec<String>) -> Div {
    v_flex()
        .debug_selector(|| SETUP_CARD_TAG.into())
        .gap(px(8.))
        .text_size(px(13.))
        .line_height(px(18.))
        .text_color(theme::text())
        .children(lines.into_iter().map(|line| div().child(line)))
        .child(
            h_flex()
                .gap(px(16.))
                .child(link("mailcraft-site", SITE_LABEL, SITE_URL))
                .child(link("mailcraft-artcraft", ARTCRAFT_LABEL, ARTCRAFT_URL)),
        )
}

fn link(id: &'static str, label: &'static str, url: &'static str) -> Button {
    Button::new(id)
        .link()
        .label(label)
        .on_click(move |_, _, cx| app_base::open_link::open_url(cx, url))
}

fn releases_button(id: &'static str) -> Button {
    Button::new(id)
        .label(tr("mailcraft.open_releases"))
        .on_click(|_, _, cx| app_base::open_link::open_url(cx, RELEASES_URL))
}

fn check_again_button(id: &'static str) -> Button {
    Button::new(id)
        .label(tr("mailcraft.check_again"))
        .on_click(|_, _, cx| {
            if let Some(mailcraft) = MailCraftService::get(cx) {
                mailcraft.update(cx, |mailcraft, cx| mailcraft.check_again(cx));
            }
        })
}
