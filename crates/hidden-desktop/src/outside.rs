//! What the program starts must open on the user's real desktop, not on the hidden one: web pages
//! go to Teams, everything else to the real `xdg-open` and the like with the real environment.
//! Also takes out of the program's environment what must not reach it here.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::BorrowedFd;
use std::path::Path;

/// The scripts in the hidden desktop's private folder and what comes back through them.
pub(crate) struct Outside {}

impl Outside {
    /// Writes the scripts into `folder`, which is private to the user and goes with the helper.
    /// `real` is the environment the program would have on the user's own desktop, `display` the
    /// name or path of the hidden desktop's socket.
    pub(crate) fn prepare(
        _folder: &Path,
        _real: &[(OsString, OsString)],
        _display: &OsStr,
    ) -> io::Result<Outside> {
        todo!("the outside world")
    }

    /// The whole environment for the program.
    pub(crate) fn env(&self) -> Vec<(OsString, OsString)> {
        todo!("the outside world")
    }

    /// Readable when [`Outside::pages`] has something new.
    pub(crate) fn wake(&self) -> BorrowedFd<'_> {
        todo!("the outside world")
    }

    /// The addresses of the web pages the program asked for since the last call, in order.
    pub(crate) fn pages(&mut self) -> Vec<String> {
        todo!("the outside world")
    }

    /// Opens a page with the user's real browser, for when Teams is gone.
    pub(crate) fn open_page(&self, _address: &str) -> io::Result<()> {
        todo!("the outside world")
    }
}
