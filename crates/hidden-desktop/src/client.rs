//! Teams' side of a hidden desktop.

use surface::{Event, Input, Size};
use tokio::sync::mpsc;

use crate::{Config, StartError};

/// A program running on a hidden desktop. Dropping it closes the socket and nothing else: the
/// hidden desktop then asks the program to close and waits for it by itself.
pub struct Session {}

impl Session {
    /// Starts the helper and the program. The receiver gets `Frame`, `Cursor`, `Attention`,
    /// `Copied` and `OpenUrl`, and one last `Gone(Closed | Crashed | Stopped)`.
    pub async fn start(_config: Config) -> Result<(Session, mpsc::Receiver<Event>), StartError> {
        todo!("the hidden desktop")
    }

    pub fn resize(&self, _size: Size) {
        todo!("the hidden desktop")
    }

    pub fn send(&self, _input: Input) {
        todo!("the hidden desktop")
    }

    /// Whether the tab is in sight. Out of sight no pictures come and the program has no keyboard,
    /// but it still gets one picture turn a second.
    pub fn set_visible(&self, _visible: bool) {
        todo!("the hidden desktop")
    }

    /// Asks the program to close, as with the X of its window. It may refuse, or ask the user.
    pub fn ask_to_close(&self) {
        todo!("the hidden desktop")
    }

    pub fn program_pid(&self) -> u32 {
        todo!("the hidden desktop")
    }
}
