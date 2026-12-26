//! Teams' side of a hidden desktop.
//!
//! The page calls [`Session`] on the user interface's thread, so nothing there waits: what it says
//! goes into a queue. Two tasks do the waiting, one for each direction of the socket.

use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsFd as _, OwnedFd};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rustix::net::{Shutdown, shutdown};
use surface::{Ended, Event, Frame, Input, Size};
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::wire::{self, Order, Packet, Picture, Report, Waits};
use crate::{Config, HELPER_FLAG, Helper, StartError};

/// Longer than any graphics driver takes to get ready on a busy computer.
const START_LIMIT: Duration = Duration::from_secs(30);

/// A program running on a hidden desktop. Dropping it closes the socket and nothing else: the
/// hidden desktop then asks the program to close and waits for it by itself.
pub struct Session {
    orders: mpsc::UnboundedSender<Order>,
    program: u32,
}

impl Session {
    /// Starts the helper and the program. The receiver gets `Frame`, `Cursor`, `Attention`,
    /// `Copied`, `Copy` and `OpenUrl`, and one last `Gone(Closed | Crashed | Stopped)`.
    /// `Closed` and `Crashed` come when the program has ended. `Stopped` comes at once: the program may
    /// still be saving, and is looked after without Teams.
    pub async fn start(config: Config) -> Result<(Session, mpsc::Receiver<Event>), StartError> {
        let failed = |error: io::Error| StartError::Helper(error.kind());
        let (ours, theirs) = wire::pair().map_err(failed)?;
        let helper = start_helper(config.helper, theirs).map_err(failed)?;
        // SAFETY: the descriptor is owned by the `OwnedFd` that goes in, which stays there.
        let socket = unsafe { AsyncFd::register(ours) };
        let socket = socket.map_err(|error| failed(error.into()))?;
        let socket = Socket(Arc::new(socket));
        let start = Order::Start {
            program: config.program,
            size: config.size,
        };
        let program = timeout(START_LIMIT, begin(&socket, &start))
            .await
            .unwrap_or(Err(StartError::Helper(io::ErrorKind::TimedOut)))?;

        let (orders, said) = mpsc::unbounded_channel();
        // One picture can wait here until the page takes it. A newer one replaces the next.
        let (events, receiver) = mpsc::channel(1);
        let dropped = Arc::new(AtomicBool::new(false));
        tokio::spawn(speak(socket.clone(), said, dropped.clone()));
        tokio::spawn(listen(socket, helper, events, dropped));
        Ok((Session { orders, program }, receiver))
    }

    pub fn resize(&self, size: Size) {
        self.say(Order::Resize(size));
    }

    pub fn send(&self, input: Input) {
        self.say(Order::Input(input));
    }

    /// Whether the tab is in sight. Out of sight no pictures come and the program has no keyboard,
    /// but it still gets one picture turn a second. Back in sight it gets the keyboard with
    /// `Input::Focused`.
    pub fn set_visible(&self, visible: bool) {
        self.say(Order::Visible(visible));
    }

    /// Asks the program to close, as with the X of its window. It may refuse, or ask the user.
    pub fn ask_to_close(&self) {
        self.say(Order::Close);
    }

    pub fn program_pid(&self) -> u32 {
        self.program
    }

    /// Makes the desktop act as if its graphics were lost, for good or not. Only a helper that
    /// runs [`crate::run_child_for_tests`] listens to this.
    #[doc(hidden)]
    pub fn lose_graphics(&self, for_good: bool) {
        self.say(Order::Lose { for_good });
    }

    /// Other times than [`crate::CLOSE_WAIT`] and [`crate::CLOSE_LIMIT`], and what counts as a
    /// minute. Again only for [`crate::run_child_for_tests`].
    #[doc(hidden)]
    pub fn shorten_waits(&self, minute: Duration, wait: Duration, limit: Duration) {
        self.say(Order::Hurry(Waits {
            minute,
            wait,
            limit,
        }));
    }

    fn say(&self, order: Order) {
        // The hidden desktop may have gone; then the last event says so.
        let _ = self.orders.send(order);
    }
}

fn start_helper(helper: Helper, socket: OwnedFd) -> io::Result<Child> {
    let mut command = match helper {
        Helper::ThisProgram => {
            let mut command = Command::new("/proc/self/exe");
            // What lists of processes show.
            command.arg0("teams");
            command
        }
        Helper::At(path) => Command::new(path),
    };
    command
        .arg(HELPER_FLAG)
        .stdin(socket)
        .stdout(Stdio::null())
        // The Wayland library would print all it says to the program: titles and keys. The program
        // itself gets the variable with its own environment.
        .env_remove("WAYLAND_DEBUG")
        // Its few warnings go where those of Teams go.
        .stderr(Stdio::inherit());
    // The command holds a copy of the socket, which goes with it: the helper's end has to be
    // nowhere but in the helper, so that its end is noticed.
    command.spawn()
}

/// Has the program started and learns its process id.
async fn begin(socket: &Socket, start: &Order) -> Result<u32, StartError> {
    let failed = |error: io::Error| StartError::Helper(error.kind());
    let start = start.pack().map_err(failed)?;
    let start = start.ok_or(StartError::Helper(io::ErrorKind::InvalidInput))?;
    socket.send(&start).await.map_err(failed)?;
    loop {
        let answer = socket.receive().await.map_err(failed)?;
        let answer = answer.ok_or(StartError::Helper(io::ErrorKind::UnexpectedEof))?;
        match Report::unpack(answer) {
            Some(Report::Started(program)) => return Ok(program),
            Some(Report::Failed(error)) => return Err(error),
            _ => {}
        }
    }
}

/// Teams' end of the connection.
#[derive(Clone)]
struct Socket(Arc<AsyncFd<OwnedFd>>);

impl Socket {
    async fn send(&self, packet: &Packet) -> io::Result<()> {
        let send = |socket: &OwnedFd| packet.send(socket.as_fd());
        self.0.async_io(Interest::WRITABLE, send).await
    }

    /// The next message, `None` when the hidden desktop has gone. Nothing is lost when the caller
    /// stops waiting.
    async fn receive(&self) -> io::Result<Option<Packet>> {
        let receive = |socket: &OwnedFd| Packet::receive(socket.as_fd());
        self.0.async_io(Interest::READABLE, receive).await
    }

    /// Ends the connection for both tasks. Dropping one end of it would leave the other's.
    fn close(&self) {
        // An error means that the hidden desktop was faster.
        let _ = shutdown(self.0.as_fd(), Shutdown::Both);
    }
}

/// Passes on what the page says, until it lets go of the [`Session`].
async fn speak(
    socket: Socket,
    mut orders: mpsc::UnboundedReceiver<Order>,
    dropped: Arc<AtomicBool>,
) {
    while let Some(order) = orders.recv().await {
        let sent = match order.pack() {
            Ok(Some(packet)) => socket.send(&packet).await,
            Ok(None) => Ok(()),
            Err(error) => {
                log::warn!("hidden desktop: something was not sent: {}", error.kind());
                Ok(())
            }
        };
        if sent.is_err() {
            // It has gone, which `listen` notices.
            return;
        }
    }
    dropped.store(true, Ordering::Release);
    socket.close();
}

/// What waits for the page to take it.
#[derive(Default)]
struct Waiting {
    /// Everything but pictures, in the order it came. Nothing of it gets lost.
    events: VecDeque<Event>,
    /// Only the newest one: an older one that nobody took yet is worth nothing.
    picture: Option<Picture>,
}

impl Waiting {
    fn is_empty(&self) -> bool {
        self.events.is_empty() && self.picture.is_none()
    }

    fn add(&mut self, event: Event) {
        // Of these the last one says it all.
        let same = |known: &&mut Event| match event {
            Event::Cursor(_) => matches!(known, Event::Cursor(_)),
            Event::Attention => matches!(known, Event::Attention),
            // There is one clipboard for both.
            Event::Copied(_) | Event::Copy(_) => {
                matches!(known, Event::Copied(_) | Event::Copy(_))
            }
            _ => false,
        };
        match self.events.iter_mut().find(same) {
            Some(known) => *known = event,
            None => self.events.push_back(event),
        }
    }
}

/// Passes on what the hidden desktop says, until it ends. The last event is `Gone`, unless the
/// page let go of the [`Session`] and so knows already.
async fn listen(
    socket: Socket,
    mut helper: Child,
    events: mpsc::Sender<Event>,
    dropped: Arc<AtomicBool>,
) {
    let mut waiting = Waiting::default();
    let mut gone = None;
    // A page that let go of the session may have stopped listening, too.
    while gone.is_none() || !(waiting.is_empty() || dropped.load(Ordering::Acquire)) {
        tokio::select! {
            place = events.reserve(), if !waiting.is_empty() => {
                let event = match waiting.events.pop_front() {
                    Some(event) => Some(event),
                    None => match waiting.picture.take() {
                        Some(picture) => take(&socket, picture).await.map(Event::Frame),
                        None => None,
                    },
                };
                // Otherwise nobody listens any more, or the picture was no picture.
                if let (Ok(place), Some(event)) = (place, event) {
                    place.send(event);
                }
            }
            report = socket.receive(), if gone.is_none() => {
                match report.ok().flatten().map(Report::unpack) {
                    Some(Some(Report::Picture(picture))) => {
                        if let Some(old) = waiting.picture.replace(picture) {
                            give_back(&socket, &old).await;
                        }
                    }
                    Some(Some(Report::Cursor(cursor))) => waiting.add(Event::Cursor(cursor)),
                    Some(Some(Report::Attention)) => waiting.add(Event::Attention),
                    Some(Some(Report::OpenUrl(address))) => waiting.add(Event::OpenUrl(address)),
                    Some(Some(Report::Copied(clip))) => waiting.add(Event::Copied(clip)),
                    Some(Some(Report::Secret(text))) => waiting.add(Event::Copy(text)),
                    Some(Some(Report::Gone(ended))) => gone = Some(ended),
                    Some(Some(Report::Started(_) | Report::Failed(_)) | None) => {}
                    // Without a word.
                    None => gone = Some(Ended::Stopped),
                }
            }
        }
    }
    if let Some(ended) = gone
        && !dropped.load(Ordering::Acquire)
    {
        let _ = events.send(Event::Gone(ended)).await;
    }
    drop(events);
    // It may still wait for the program. Only so that it does not stay as a zombie.
    let _ = helper.wait().await;
}

/// Copies a picture and gives its memory back.
async fn take(socket: &Socket, picture: Picture) -> Option<Frame> {
    // Many megabytes: too long for a thread that others wait for.
    let copied = tokio::task::spawn_blocking(move || (picture.frame(), picture)).await;
    let (frame, picture) = copied.ok()?;
    give_back(socket, &picture).await;
    if let Err(error) = &frame {
        log::warn!("hidden desktop: a picture was not read: {}", error.kind());
    }
    frame.ok()
}

/// The hidden desktop may draw into this memory again.
async fn give_back(socket: &Socket, picture: &Picture) {
    if let Ok(Some(packet)) = Order::Copied(picture.buffer).pack() {
        // Or it has gone.
        let _ = socket.send(&packet).await;
    }
}
