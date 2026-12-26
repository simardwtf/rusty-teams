//! Runs an installed desktop program on a desktop nobody sees and shows its picture inside Teams.
//!
//! The desktop is a Wayland compositor without a screen. It lives in a process of its own
//! (`teams --hidden-desktop`): a graphics or library crash there leaves chats and calls alone, and
//! it can outlive Teams for as long as the program needs to save. Teams holds a [`Session`], which
//! talks to that process over a private socket pair and speaks the words of the `surface` crate.
//!
//! The program is never modified and never ended by force. It is asked to close, as with the X of
//! its window, and waited for.
//!
//! Linux only: elsewhere the crate is empty.
#![cfg(target_os = "linux")]

mod client;
mod desktop;
mod outside;
mod typist;
mod wire;

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use surface::Size;

pub use client::Session;

/// The argument that makes Teams this helper instead of the app. It is looked at before any set-up.
pub const HELPER_FLAG: &str = "--hidden-desktop";

/// In the environment of every program on a hidden desktop, so that the holder of a mailbox can be
/// recognised as one of ours, also after its helper has gone. The value is the helper's process id.
pub const MARKER: &str = "RUSTY_TEAMS_HIDDEN_DESKTOP";

/// How long a program that was asked to close is waited for once Teams is gone, counted from the
/// last minute in which it still wrote more than 1 MB.
pub const CLOSE_WAIT: Duration = Duration::from_secs(180);

/// The longest a program is waited for once Teams is gone, however much it still writes.
pub const CLOSE_LIMIT: Duration = Duration::from_secs(30 * 60);

/// What runs the hidden desktop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Helper {
    /// This very program, started again with [`HELPER_FLAG`] through `/proc/self/exe`: that stays
    /// the running version when an update replaced the file.
    ThisProgram,
    /// Another program whose `main` calls [`run_child`], for tests.
    At(PathBuf),
}

/// The program to show.
#[derive(Clone, PartialEq, Eq)]
pub struct Program {
    pub path: PathBuf,
    pub args: Vec<OsString>,
    /// Everything the program would get when it was started on the user's own desktop. The hidden
    /// desktop takes out what must not reach it there and puts in its own.
    pub env: Vec<(OsString, OsString)>,
}

// Arguments can name the user's files, and an environment can hold anything.
impl fmt::Debug for Program {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Program")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub helper: Helper,
    pub program: Program,
    /// The size of the tab the program is shown in.
    pub size: Size,
}

/// Why a program could not be shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StartError {
    #[error("no way to draw: neither a graphics card nor the software renderer")]
    NoGraphics,
    #[error("the program did not start: {0}")]
    Program(io::ErrorKind),
    #[error("the hidden desktop did not start: {0}")]
    Helper(io::ErrorKind),
}

/// The helper's whole life. Its end of the socket pair is standard input.
pub fn run_child() -> ! {
    desktop::run(false)
}

/// [`run_child`] for this crate's own tests: it also listens to [`Session::lose_graphics`]. Teams
/// never calls it, and nothing from outside can turn [`run_child`] into it.
#[doc(hidden)]
pub fn run_child_for_tests() -> ! {
    desktop::run(true)
}
