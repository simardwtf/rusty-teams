//! Finding, starting and handing files to a local MailCraft install.
//!
//! No GPUI and no network: process launching, `mailto:` links and a private
//! staging area for files that are about to be attached.

mod control;
mod detect;
mod launch;
pub mod lock;
mod mailto;
mod staging;

pub use control::{AppStatus, Capabilities, ComposeOutcome, ControlClient, ControlError, KeyMark};
pub use detect::{
    DetectError, FLATPAK_APP_ID, Install, Launch, Version, detect, in_flatpak_sandbox, key_path,
    parse_version, settings_dir,
};
pub use launch::{arguments, child_env, hand_over, launch, open_mailto};
pub use mailto::mailto_link;
pub use staging::{Staging, sanitize_name};

/// The oldest MailCraft whose control channel this crate relies on.
pub const MIN_MAILCRAFT_VERSION: &str = "0.18.0";
/// The port MailCraft is asked to listen on when nothing else is configured.
pub const DEFAULT_CONTROL_PORT: u16 = 7991;
/// MailCraft refuses a larger file per attachment.
pub const MAX_ATTACHMENT_BYTES: u64 = 67_108_864;
