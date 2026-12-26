//! MailCraft in Teams: the installed program in a tab of the window, with the Inbox unread count
//! on its icon, the setup card, Settings → MailCraft, and "Email this file". Where the tab cannot
//! work, or is switched off, the icon starts MailCraft in a window of its own. MailCraft is a
//! separate program; Teams finds it and starts it, and never installs or changes it.

mod demo;
mod email_file;
#[cfg(test)]
mod email_item_tests;
mod engine;
pub mod launcher;
mod panel;
mod quit;
pub mod service;
pub mod settings_page;
pub mod setup_card;
mod tab;
#[cfg(test)]
pub(crate) mod tab_tests;
mod world;

pub use state::mailcraft::*;

pub use email_file::{email_file, email_offered};
pub use panel::MailCraftPanel;
pub use quit::{ask_before_quit, cancelled as quit_cancelled, quit_would_ask};

use gpui_kit::*;

use crate::app_state::AppState;

/// Installs the service on the store of `state`. The demo gets an installed and connected
/// MailCraft, and neither starts nor reaches one.
pub fn install(state: &Entity<AppState>, cx: &mut App) {
    let (store, demo) = {
        let state = state.read(cx);
        (state.store.clone(), state.mode.demo)
    };
    service::install(store, demo, cx);
}

/// A click on the icon and the `OpenMailCraft` action: opens the tab, or starts MailCraft in its
/// own window or brings that forward, or opens the setup card while MailCraft is missing or too
/// old.
pub fn open(window: &mut Window, cx: &mut App) {
    let Some(mailcraft) = service::MailCraftService::get(cx) else {
        return;
    };
    if mailcraft.read(cx).needs_setup() {
        setup_card::open(window, cx);
    } else {
        mailcraft.update(cx, |mailcraft, cx| mailcraft.start(cx));
    }
}

/// Where the parts of the tab are, for the layout tests.
#[cfg(test)]
pub(crate) mod tags {
    pub use super::panel::{
        BUTTON_TAG, CARD_TAG, END_CONFIRM_TAG, END_DIALOG_TAG, OWN_WINDOW_TAG, PAGE_TAG,
        QUIT_BAR_TAG, QUIT_NOW_TAG, STAY_TAG,
    };
    pub use super::settings_page::INSIDE_TAG;
}
