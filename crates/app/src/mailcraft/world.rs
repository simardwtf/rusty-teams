//! Everything the service and the tab touch outside Teams: the installed MailCraft, the lock on its
//! mailbox, its control channel, and the processes that are started or ended. Behind a trait, so
//! that a test decides what is out there and nothing real is looked at, asked or started.

use std::ffi::OsString;
use std::future::ready;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use mailcraft_link::lock::{self, Holder};
use mailcraft_link::{
    Capabilities, ControlClient, ControlError, DetectError, Install, KeyMark, Launch,
};

use super::Reach;
use super::engine::BoxFuture;

/// MailCraft writes its key file well within a second of starting.
const KEY_WAIT: Duration = Duration::from_secs(10);
pub(super) const OPEN_WAIT: Duration = Duration::from_secs(60);

/// The process that has the mailbox open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Held {
    pub pid: u32,
    /// Tells it from a later process with the same number.
    pub started: Option<u64>,
    pub who: Holder,
}

/// `look`, `end`, `open_window` and `hand_over` may block and run in the background; the futures
/// can be awaited anywhere.
pub trait World: Send + Sync {
    fn detect(&self, path: Option<PathBuf>) -> BoxFuture<Result<Install, DetectError>>;
    /// Who has the mailbox open. An error means that nobody can tell.
    fn look(&self, launch: &Launch) -> io::Result<Option<Held>>;
    /// Ends a MailCraft of ours by force, if it is still the one that was seen.
    fn end(&self, launch: &Launch, held: Held) -> io::Result<()>;
    /// Whether MailCraft's control channel can be asked something.
    fn answers(&self, client: ControlClient) -> BoxFuture<bool>;
    /// `Err` when MailCraft did not take the request to quit.
    fn quit(&self, client: ControlClient) -> BoxFuture<Result<(), ControlError>>;
    fn key_mark(&self, client: &ControlClient) -> KeyMark;
    /// Waits for a key written after `since` and then for the mailbox to open; `None` without a
    /// key.
    fn opened(
        &self,
        client: ControlClient,
        since: Arc<KeyMark>,
    ) -> BoxFuture<Option<Result<(), ControlError>>>;
    fn reach(
        &self,
        client: Option<ControlClient>,
        known: Option<Capabilities>,
        want_unread: bool,
        started_without_control: bool,
    ) -> BoxFuture<(Reach, Option<u32>)>;
    /// Starts MailCraft in a window of its own.
    fn open_window(
        &self,
        install: &Install,
        control_port: Option<u16>,
        links: &[String],
    ) -> io::Result<()>;
    /// Gives a link to the MailCraft that has the mailbox. Never opens a window.
    fn hand_over(&self, install: &Install, link: &str) -> io::Result<()>;
}

pub struct RealWorld;

/// Runs a call on the network runtime, where its socket or process lives.
fn on_runtime<T: Send + 'static>(
    call: impl Future<Output = T> + Send + 'static,
    cut_off: impl FnOnce() -> T + Send + 'static,
) -> BoxFuture<T> {
    let answer = crate::runtime::spawn(call);
    Box::pin(async move { answer.await.unwrap_or_else(|_| cut_off()) })
}

fn mailbox(launch: &Launch) -> io::Result<PathBuf> {
    lock::mailbox_path(launch)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no settings folder"))
}

fn held(mailbox: &Path) -> io::Result<Option<Held>> {
    Ok(lock::holder(mailbox)?.map(|pid| Held {
        pid,
        started: lock::started(pid),
        who: lock::who(pid),
    }))
}

impl World for RealWorld {
    fn detect(&self, path: Option<PathBuf>) -> BoxFuture<Result<Install, DetectError>> {
        on_runtime(
            async move { mailcraft_link::detect(path.as_deref()).await },
            || Err(DetectError::NotFound),
        )
    }

    fn look(&self, launch: &Launch) -> io::Result<Option<Held>> {
        held(&mailbox(launch)?)
    }

    #[cfg(target_os = "linux")]
    fn end(&self, launch: &Launch, seen: Held) -> io::Result<()> {
        // The handle first: whatever is found out after this is about that very process.
        let process = app_base::process_end::ProcessHandle::open(seen.pid)?;
        let now = held(&mailbox(launch)?)?;
        if seen.who != Holder::Ours || seen.started.is_none() || now != Some(seen) {
            return Err(io::Error::other("another program has the mailbox now"));
        }
        process.end()
    }

    #[cfg(not(target_os = "linux"))]
    fn end(&self, _: &Launch, _: Held) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn answers(&self, client: ControlClient) -> BoxFuture<bool> {
        // No key file, no connection.
        if !client.key_present() {
            return Box::pin(ready(false));
        }
        on_runtime(async move { client.status().await.is_ok() }, || false)
    }

    fn quit(&self, client: ControlClient) -> BoxFuture<Result<(), ControlError>> {
        // Cut off, it may have been sent.
        on_runtime(async move { client.quit().await }, || Ok(()))
    }

    fn key_mark(&self, client: &ControlClient) -> KeyMark {
        client.key_mark()
    }

    fn opened(
        &self,
        client: ControlClient,
        since: Arc<KeyMark>,
    ) -> BoxFuture<Option<Result<(), ControlError>>> {
        on_runtime(
            async move {
                if !client.wait_key(&since, KEY_WAIT).await {
                    return None;
                }
                // The control channel answers "still opening" until the mailbox is read.
                Some(client.wait_open(OPEN_WAIT).await)
            },
            || None,
        )
    }

    fn reach(
        &self,
        client: Option<ControlClient>,
        known: Option<Capabilities>,
        want_unread: bool,
        started_without_control: bool,
    ) -> BoxFuture<(Reach, Option<u32>)> {
        on_runtime(
            super::service::reach_now(client, known, want_unread, started_without_control),
            || (Reach::NotRunning, None),
        )
    }

    fn open_window(
        &self,
        install: &Install,
        control_port: Option<u16>,
        links: &[String],
    ) -> io::Result<()> {
        match links {
            [] => mailcraft_link::launch(install, control_port),
            links => links
                .iter()
                .try_for_each(|link| mailcraft_link::open_mailto(install, link, control_port)),
        }
    }

    fn hand_over(&self, install: &Install, link: &str) -> io::Result<()> {
        mailcraft_link::hand_over(install, link)
    }
}

/// The environment MailCraft gets in the tab: the one of a start in its own window, without what
/// Teams changed for itself.
pub fn environment() -> Vec<(OsString, OsString)> {
    let env = mailcraft_link::child_env(std::env::vars_os());
    #[cfg(target_os = "linux")]
    let env = without_ours(env);
    env
}

/// What Teams set for its own fonts and graphics is not for the programs it starts.
#[cfg(target_os = "linux")]
fn without_ours(mut env: Vec<(OsString, OsString)>) -> Vec<(OsString, OsString)> {
    // The two that know what that is speak to a command; what they take out of it goes here too.
    let mut command = std::process::Command::new("mailcraft");
    app_base::linux_gpu::keep_from(&mut command);
    app_base::linux_fonts::keep_from(&mut command);
    for (name, value) in command.get_envs() {
        if value.is_none() {
            env.retain(|(known, _)| known != name);
        }
    }
    env
}
