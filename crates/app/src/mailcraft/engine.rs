//! The hidden desktop behind the tab: what runs MailCraft where nobody sees it and gives its
//! picture. Only Linux has one. The tab knows it through [`Engine`], so that it is tested without a
//! desktop and compiles where the `hidden-desktop` crate is empty.

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use ::surface::{Event, Input, Size};
use tokio::sync::mpsc;

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// The program to show, with everything it would get on the user's own desktop.
#[derive(Clone, PartialEq, Eq)]
pub struct Launch {
    pub path: PathBuf,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
}

// Arguments can name the user's files, and an environment can hold anything.
impl fmt::Debug for Launch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Launch")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// Why the program could not be shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// Neither a graphics card nor the software renderer.
    NoGraphics,
    /// The program itself did not start.
    Program(io::ErrorKind),
    /// The hidden desktop did not start.
    Helper(io::ErrorKind),
}

/// A program on a hidden desktop. Dropping it does not end the program: the hidden desktop then
/// asks it to close and waits for it by itself.
pub trait Running: Send {
    fn resize(&self, size: Size);
    fn send(&self, input: Input);
    /// Out of sight no pictures come and the program has no keyboard; it starts in sight.
    fn set_visible(&self, visible: bool);
    /// Asks the program to close, as with the X of its window. It may ask the user something first.
    fn ask_to_close(&self);
    fn program_pid(&self) -> u32;
}

/// The program, and what comes from it: the last event is `Gone`.
pub type Started = (Box<dyn Running>, mpsc::Receiver<Event>);

pub trait Engine: Send + Sync {
    /// Nothing of the future may depend on the executor it is awaited on.
    fn start(&self, launch: Launch, size: Size) -> BoxFuture<Result<Started, Failure>>;
}

/// What this computer has for the tab.
pub struct Support {
    pub engine: Arc<dyn Engine>,
    /// More than one graphics card, which is not tested: the tab starts switched off.
    pub several_cards: bool,
}

/// `None` where MailCraft can only have a window of its own: not Linux, or Teams in a Flatpak. A
/// test brings an engine of its own and never gets the real one.
pub fn support() -> Option<Support> {
    if cfg!(test) { None } else { imp::support() }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::io;
    use std::sync::Arc;

    use ::surface::{Input, Size};
    use hidden_desktop::{Config, Helper, Program, Session, StartError};

    use super::{BoxFuture, Engine, Failure, Launch, Running, Started, Support};

    struct HiddenDesktop;

    pub fn support() -> Option<Support> {
        (!mailcraft_link::in_flatpak_sandbox()).then(|| Support {
            engine: Arc::new(HiddenDesktop),
            several_cards: render_nodes() > 1,
        })
    }

    /// Counted by name; none is opened here.
    fn render_nodes() -> usize {
        std::fs::read_dir("/dev/dri").map_or(0, |entries| {
            entries
                .flatten()
                .filter(|entry| entry.file_name().to_string_lossy().starts_with("renderD"))
                .count()
        })
    }

    impl Engine for HiddenDesktop {
        fn start(&self, launch: Launch, size: Size) -> BoxFuture<Result<Started, Failure>> {
            let config = Config {
                helper: Helper::ThisProgram,
                program: Program {
                    path: launch.path,
                    args: launch.args,
                    env: launch.env,
                },
                size,
            };
            // Its socket lives on the app's runtime.
            let started = app_base::runtime::spawn(Session::start(config));
            Box::pin(async move {
                match started.await {
                    Ok(Ok((session, events))) => {
                        Ok((Box::new(Live(session)) as Box<dyn Running>, events))
                    }
                    Ok(Err(StartError::NoGraphics)) => Err(Failure::NoGraphics),
                    Ok(Err(StartError::Program(kind))) => Err(Failure::Program(kind)),
                    Ok(Err(StartError::Helper(kind))) => Err(Failure::Helper(kind)),
                    Err(_) => Err(Failure::Helper(io::ErrorKind::Interrupted)),
                }
            })
        }
    }

    struct Live(Session);

    impl Running for Live {
        fn resize(&self, size: Size) {
            self.0.resize(size);
        }

        fn send(&self, input: Input) {
            self.0.send(input);
        }

        fn set_visible(&self, visible: bool) {
            self.0.set_visible(visible);
        }

        fn ask_to_close(&self) {
            self.0.ask_to_close();
        }

        fn program_pid(&self) -> u32 {
            self.0.program_pid()
        }
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn the_lock_reader_knows_the_marker_of_the_hidden_desktop() {
            assert_eq!(mailcraft_link::lock::MARKER, hidden_desktop::MARKER);
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use super::Support;

    pub fn support() -> Option<Support> {
        None
    }
}
