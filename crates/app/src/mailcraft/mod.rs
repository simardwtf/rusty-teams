//! MailCraft beside Teams: a launcher under the rail's apps with the Inbox unread count, the
//! setup card, and Settings → MailCraft. MailCraft is a separate program; Teams finds it and
//! starts it, and never installs it.

mod demo;
pub mod launcher;
pub mod service;
pub mod settings_page;
pub mod setup_card;

pub use state::mailcraft::*;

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

/// A click on the launcher and the `OpenMailCraft` action: starts MailCraft or brings its window
/// forward, or opens the setup card while MailCraft is missing or too old.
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
