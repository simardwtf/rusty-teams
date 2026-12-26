//! What the shell offers to the features below it: globals it sets, and actions that need its windows.

use std::sync::Arc;

use gpui_kit::*;

use crate::activity::ActivityCenter;
use crate::app_state::AppState;
use crate::chat_list_width::ChatListWidth;
use crate::mailcraft::EmailFile;
use crate::user_activity::UserInput;

/// Installed by the shell. Without it, as in a test of one feature, the actions do nothing.
#[derive(Clone, Copy)]
pub struct AppHooks {
    pub pop_out_chat: fn(&Entity<AppState>, &str, &mut App),
    pub main_window: fn(&App) -> Option<AnyWindowHandle>,
    /// The loaded orgs, the home org first.
    pub loaded_orgs: fn(&App) -> Vec<Entity<AppState>>,
    pub activity_for: fn(&Entity<AppState>, &App) -> Option<Entity<ActivityCenter>>,
    pub confirm_sign_out: fn(&Entity<AppState>, &mut Window, &mut App),
    /// True when a quit now would show a question first.
    pub quit_would_ask: fn(&App) -> bool,
    /// Quits, or asks in the main window first.
    pub request_quit: fn(&mut App),
    /// The Phone page of the settings dialog. None until the phone service is installed.
    pub phone_settings: fn(&mut Window, &mut App) -> Option<AnyView>,
}

impl Global for AppHooks {}

pub fn pop_out_chat(state: &Entity<AppState>, chat_id: &str, cx: &mut App) {
    if let Some(hooks) = cx.try_global::<AppHooks>().copied() {
        (hooks.pop_out_chat)(state, chat_id, cx);
    }
}

pub fn loaded_orgs(cx: &App) -> Vec<Entity<AppState>> {
    cx.try_global::<AppHooks>()
        .map(|hooks| (hooks.loaded_orgs)(cx))
        .unwrap_or_default()
}

/// The activity feed of `state`, once its views exist.
pub fn activity_for(state: &Entity<AppState>, cx: &App) -> Option<Entity<ActivityCenter>> {
    (cx.try_global::<AppHooks>()?.activity_for)(state, cx)
}

pub fn confirm_sign_out(state: &Entity<AppState>, window: &mut Window, cx: &mut App) {
    if let Some(hooks) = cx.try_global::<AppHooks>().copied() {
        (hooks.confirm_sign_out)(state, window, cx);
    }
}

pub fn quit_would_ask(cx: &App) -> bool {
    cx.try_global::<AppHooks>()
        .is_some_and(|hooks| (hooks.quit_would_ask)(cx))
}

pub fn request_quit(cx: &mut App) {
    if let Some(hooks) = cx.try_global::<AppHooks>().copied() {
        (hooks.request_quit)(cx);
    }
}

pub fn phone_settings(window: &mut Window, cx: &mut App) -> Option<AnyView> {
    let hooks = cx.try_global::<AppHooks>().copied()?;
    (hooks.phone_settings)(window, cx)
}

pub fn main_window(cx: &App) -> Option<AnyWindowHandle> {
    (cx.try_global::<AppHooks>()?.main_window)(cx)
}

pub struct UserInputHandle(pub Arc<UserInput>);

impl Global for UserInputHandle {}

pub struct UserActive(pub tokio::sync::watch::Receiver<bool>);

impl Global for UserActive {}

/// The width while the edge is dragged, for the views that wrap text to it. The app state only
/// gets it on release.
#[derive(Default)]
pub struct LiveChatListWidth(pub Option<ChatListWidth>);

impl Global for LiveChatListWidth {}

/// Dialogs the OMP workspace waits on in any session, for the rail's badge. The app sets it.
#[derive(Default)]
pub struct OmpPending(pub usize);

impl Global for OmpPending {}

pub fn omp_pending(cx: &App) -> usize {
    cx.try_global::<OmpPending>().map_or(0, |pending| pending.0)
}

/// What the rail and the notifications show of the phone service. The app sets it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PhoneStatus {
    pub unread: usize,
    /// A phone call is up or ringing, for "mute notifications during calls".
    pub call_active: bool,
}

impl Global for PhoneStatus {}

pub fn phone_status(cx: &App) -> PhoneStatus {
    cx.try_global::<PhoneStatus>().copied().unwrap_or_default()
}

/// What MailCraft's part of the shell offers to the features. Without it, as in a test of one
/// feature, there is no launcher, no settings page and no "Email this file".
#[derive(Clone, Copy)]
pub struct MailCraftHooks {
    /// The launcher under the rail's apps.
    pub rail_launcher: fn(&App) -> AnyElement,
    /// Settings → MailCraft.
    pub settings_page: fn() -> AnyElement,
    pub email_offered: fn(&App) -> bool,
    pub email_file: fn(EmailFile, &mut Window, &mut App),
    /// The rail's item while MailCraft opens inside Teams; the launcher is empty then.
    pub rail_tab: fn(&App) -> Option<MailCraftRailTab>,
    /// The tab can be open.
    pub tab_offered: fn(&App) -> bool,
    /// A click on the icon.
    pub open: fn(&mut Window, &mut App),
}

impl Global for MailCraftHooks {}

/// What the rail shows on MailCraft's icon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MailCraftRailTab {
    pub unread: Option<u32>,
    /// MailCraft asked to be looked at.
    pub attention: bool,
}

pub fn mailcraft_launcher(cx: &App) -> Option<AnyElement> {
    cx.try_global::<MailCraftHooks>()
        .map(|hooks| (hooks.rail_launcher)(cx))
}

pub fn mailcraft_settings(cx: &App) -> Option<AnyElement> {
    cx.try_global::<MailCraftHooks>()
        .map(|hooks| (hooks.settings_page)())
}

pub fn mailcraft_rail_tab(cx: &App) -> Option<MailCraftRailTab> {
    cx.try_global::<MailCraftHooks>()
        .and_then(|hooks| (hooks.rail_tab)(cx))
}

pub fn mailcraft_tab_offered(cx: &App) -> bool {
    cx.try_global::<MailCraftHooks>()
        .is_some_and(|hooks| (hooks.tab_offered)(cx))
}

pub fn open_mailcraft(window: &mut Window, cx: &mut App) {
    if let Some(hooks) = cx.try_global::<MailCraftHooks>().copied() {
        (hooks.open)(window, cx);
    }
}

/// Whether a chat file card offers "Email this file" now.
pub fn email_offered(cx: &App) -> bool {
    cx.try_global::<MailCraftHooks>()
        .is_some_and(|hooks| (hooks.email_offered)(cx))
}

/// "Email this file": the file in a MailCraft draft.
pub fn email_file(request: EmailFile, window: &mut Window, cx: &mut App) {
    if let Some(hooks) = cx.try_global::<MailCraftHooks>().copied() {
        (hooks.email_file)(request, window, cx);
    }
}

/// What the Warden tab's part of the shell offers. Installed only where the tab can run (Linux,
/// not in a Flatpak): without it the rail has no Warden item and Settings has no Warden page.
#[derive(Clone, Copy)]
pub struct WardenHooks {
    /// Settings → Warden.
    pub settings_page: fn(&mut Window, &mut App) -> Option<AnyView>,
    /// A server address is saved, so the rail shows the tab.
    pub configured: fn(&App) -> bool,
}

impl Global for WardenHooks {}

/// This build offers the Warden tab, so Settings lists its page.
pub fn warden_offered(cx: &App) -> bool {
    cx.has_global::<WardenHooks>()
}

pub fn warden_configured(cx: &App) -> bool {
    cx.try_global::<WardenHooks>()
        .is_some_and(|hooks| (hooks.configured)(cx))
}

pub fn warden_settings(window: &mut Window, cx: &mut App) -> Option<AnyView> {
    let hooks = cx.try_global::<WardenHooks>().copied()?;
    (hooks.settings_page)(window, cx)
}
