//! The omp workspace panel: a full, independent omp inside the app, one
//! `omp --mode rpc-ui` child per open session, in the app's own omp profile
//! (spec 7.2). Upstream files only register it: the rail entry and tab, the
//! shell page, the quit question and the locale keys.

mod approval_card;
mod bridge_settings;
pub mod composer;
mod demo;
mod dialog_fields;
mod model_picker;
mod new_session_dialog;
mod panel;
mod providers_page;
mod quit_guard;
mod session_actions;
mod session_list;
mod setting_widgets;
mod settings_page;
mod setup_card;
mod subagents_view;
mod transcript_view;
mod workspace;

pub use panel::OmpPanel;
#[cfg(test)]
pub(crate) use quit_guard::answer_for_test;
pub use quit_guard::{
    ask_before_quit, cancelled as quit_cancelled, close_before_leaving, would_ask as quit_would_ask,
};
#[cfg(test)]
pub(crate) use workspace::QuitPhase;
#[cfg(all(test, unix))]
pub(crate) use workspace::tests::{give_host, takes_session};
pub use workspace::{OmpWorkspace, workspace};

/// Layout-guard tags. The panel takes the place of the conversation island,
/// as the Calls page does.
pub const PANEL_TAG: &str = "shell/islands/main";
pub const SESSIONS_TAG: &str = "shell/islands/main/omp-sessions";
pub const SESSION_TAG: &str = "shell/islands/main/omp-session";
pub const HEADER_TAG: &str = "shell/islands/main/omp-session/header";
pub const TRANSCRIPT_TAG: &str = "shell/islands/main/omp-session/transcript";
pub const APPROVALS_TAG: &str = "shell/islands/main/omp-session/approvals";
/// The actions menu button in the session header.
pub const ACTIONS_TAG: &str = "shell/islands/main/omp-session/header/actions";
/// The subagent list above the composer, shown while the session has any.
pub const SUBAGENTS_TAG: &str = "shell/islands/main/omp-session/subagents";
pub const SETTINGS_TAG: &str = "shell/islands/main/omp-settings";
pub const SETTINGS_NAV_TAG: &str = "shell/islands/main/omp-settings/nav";
pub const SETTINGS_CONTENT_TAG: &str = "shell/islands/main/omp-settings/content";
pub const SETTINGS_BACK_TAG: &str = "shell/islands/main/omp-settings/back";
/// The MCP page's entry in the settings nav (the layout guard clicks it).
pub const SETTINGS_MCP_TAG: &str = "shell/islands/main/omp-settings/nav/mcp";
/// The Teams bridge card's title row with its switch, on the MCP page.
pub const BRIDGE_TAG: &str = "shell/islands/main/omp-settings/content/bridge";
/// The Settings button of the session column (the layout guard clicks it).
pub const SETTINGS_BUTTON_TAG: &str = "shell/islands/main/omp-sessions/settings";
pub const PROVIDERS_TAG: &str = "shell/islands/main/omp-providers";
pub const PROVIDERS_CONTENT_TAG: &str = "shell/islands/main/omp-providers/content";
pub const PROVIDERS_BACK_TAG: &str = "shell/islands/main/omp-providers/back";
/// The Providers button of the session column (the layout guard clicks it).
pub const PROVIDERS_BUTTON_TAG: &str = "shell/islands/main/omp-sessions/providers";
pub use composer::COMPOSER_TAG;

gpui_kit::actions!(omp, [OpenOmp]);
