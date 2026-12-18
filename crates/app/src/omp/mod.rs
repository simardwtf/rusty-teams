//! The omp workspace panel: a full, independent omp inside the app, one
//! `omp --mode rpc-ui` child per open session, in the app's own omp profile
//! (spec 7.2). Upstream files only register it: the rail entry and tab, the
//! shell page, the quit question and the locale keys.

mod approval_card;
pub mod composer;
mod demo;
mod new_session_dialog;
mod panel;
mod quit_guard;
mod session_list;
mod setup_card;
mod transcript_view;
mod workspace;

use gpui_kit::App;

pub use panel::{OmpPanel, OmpPanelEvent};
pub use quit_guard::{ask_before_quit, would_ask as quit_would_ask};
pub use workspace::{OmpWorkspace, workspace};

/// Layout-guard tags. The panel takes the place of the conversation island,
/// as the Calls page does.
pub const PANEL_TAG: &str = "shell/islands/main";
pub const SESSIONS_TAG: &str = "shell/islands/main/omp-sessions";
pub const SESSION_TAG: &str = "shell/islands/main/omp-session";
pub const HEADER_TAG: &str = "shell/islands/main/omp-session/header";
pub const TRANSCRIPT_TAG: &str = "shell/islands/main/omp-session/transcript";
pub const APPROVALS_TAG: &str = "shell/islands/main/omp-session/approvals";
pub use composer::COMPOSER_TAG;

gpui_kit::actions!(omp, [OpenOmp]);

/// Dialogs omp waits on in any session: the rail's badge.
pub fn pending_requests(cx: &App) -> usize {
    workspace(cx).map_or(0, |workspace| workspace.read(cx).pending_requests())
}
