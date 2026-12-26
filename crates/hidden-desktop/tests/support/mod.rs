//! A hidden desktop with a puppet on it, and the two things a test can wait for: a picture and a
//! line the puppet says. Every wait has a limit that only a stuck desktop reaches, so no test
//! depends on how fast the machine is.

pub mod clipboard;
mod fences;
pub mod puppet;

use std::path::{Path, PathBuf};
use std::time::Duration;

use hidden_desktop::{Config, Helper, Program, Session, StartError};
use surface::{Button, Event, Frame, Input, Modifiers, Size};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::UnixListener;
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::mpsc;
use tokio::time::timeout;

/// Only something that never comes takes this long.
pub const LIMIT: Duration = Duration::from_secs(40);

pub struct Stage {
    /// `None` once the test let go of it.
    pub session: Option<Session>,
    pub events: mpsc::Receiver<Event>,
    puppet: OwnedWriteHalf,
    lines: mpsc::UnboundedReceiver<String>,
    /// What was said and seen, for a test that fails.
    past: Vec<String>,
    /// Where the hidden desktop's socket is.
    pub display: PathBuf,
    /// The names of what the desktop offers to programs.
    pub offered: String,
    _strings: tempfile::TempDir,
}

pub fn size(width: u32, height: u32, scale: f32) -> Size {
    Size {
        width,
        height,
        scale,
    }
}

/// The helper of this crate's own tests.
pub fn helper() -> Helper {
    Helper::At(env!("CARGO_BIN_EXE_hidden-desktop").into())
}

/// The socket a puppet reports to.
pub struct Strings {
    listener: UnixListener,
    folder: tempfile::TempDir,
}

impl Strings {
    pub(crate) fn new() -> Strings {
        let folder = tempfile::tempdir().expect("a folder");
        let listener = UnixListener::bind(folder.path().join("strings")).expect("a socket");
        Strings { listener, folder }
    }

    pub fn path(&self) -> PathBuf {
        self.folder.path().join("strings")
    }
}

/// A puppet on a hidden desktop that reports to this socket.
pub fn config(strings: &Path, size: Size) -> Config {
    let mut env: Vec<_> = std::env::vars_os().collect();
    env.push((puppet::STRINGS.into(), strings.into()));
    Config {
        helper: helper(),
        program: Program {
            path: std::env::current_exe().expect("this program"),
            args: ["puppet", "--exact", "--nocapture"].map(Into::into).into(),
            env,
        },
        size,
    }
}

impl Stage {
    /// `None` when this machine cannot draw at all, which is said on the test's output.
    pub async fn open(size: Size) -> Option<Stage> {
        let strings = Strings::new();
        let (session, events) = match Session::start(config(&strings.path(), size)).await {
            Ok(started) => started,
            Err(StartError::NoGraphics) => {
                println!("SKIPPED: there is no EGL device on this machine");
                return None;
            }
            Err(error) => panic!("{error}"),
        };
        Some(Stage::with(Some(session), events, strings).await)
    }

    /// Waits for a puppet that was started with [`config`], here or by another process.
    pub async fn with(
        session: Option<Session>,
        events: mpsc::Receiver<Event>,
        strings: Strings,
    ) -> Stage {
        let Strings { listener, folder } = strings;
        let (puppet, _) = timeout(LIMIT, listener.accept())
            .await
            .expect("the puppet starts")
            .expect("a connection");
        let (reader, writer) = puppet.into_split();
        let (lines, received) = mpsc::unbounded_channel();
        // Children of the puppet have a line of their own.
        tokio::spawn({
            let lines = lines.clone();
            async move {
                while let Ok((child, _)) = listener.accept().await {
                    tokio::spawn(pass_on(child, lines.clone()));
                }
            }
        });
        tokio::spawn(pass_on(reader, lines));
        let mut stage = Stage {
            session,
            events,
            puppet: writer,
            lines: received,
            past: Vec::new(),
            display: PathBuf::new(),
            offered: String::new(),
            _strings: folder,
        };
        stage.display = stage.hears("display ").await["display ".len()..].into();
        stage.offered = stage.hears("offered ").await["offered ".len()..].into();
        stage
    }

    /// The usual beginning: a main window over the whole desktop.
    pub async fn with_main(size: Size, paint: &str) -> Option<(Stage, Frame)> {
        let mut stage = Stage::open(size).await?;
        stage.tell(&format!("open main 320 240 {paint}")).await;
        let frame = stage.picture("the first picture", |_| true).await;
        Some((stage, frame))
    }

    pub fn session(&self) -> &Session {
        self.session.as_ref().expect("still there")
    }

    pub fn send(&self, input: Input) {
        self.session().send(input);
    }

    pub async fn tell(&mut self, command: &str) {
        self.past.push(format!("> {command}"));
        let line = format!("{command}\n");
        let told = self.puppet.write_all(line.as_bytes()).await;
        // It may just have ended, and then the wait that follows says what is missing.
        if let Err(error) = told {
            self.past.push(format!("! not told: {error}"));
        }
    }

    /// Waits until the puppet has heard everything the desktop said so far and the desktop has
    /// everything the puppet drew.
    pub async fn settle(&mut self) {
        self.tell("sync").await;
        self.hears("synced").await;
    }

    /// The next line that starts like this.
    pub async fn hears(&mut self, start: &str) -> String {
        self.hears_that(start, |line| line.starts_with(start)).await
    }

    pub async fn hears_that(&mut self, what: &str, is_it: impl Fn(&str) -> bool) -> String {
        let found = timeout(LIMIT, async {
            loop {
                let line = self.lines.recv().await?;
                self.past.push(line.clone());
                assert!(!line.starts_with("panic "), "the puppet: {line}");
                if is_it(&line) {
                    return Some(line);
                }
            }
        })
        .await;
        match found {
            Ok(Some(line)) => line,
            Ok(None) => self.missing(what, "the puppet has gone"),
            Err(_) => self.missing(what, "it never came"),
        }
    }

    /// Whether exactly this was said so far.
    pub fn said(&self, line: &str) -> bool {
        self.past().any(|past| past == line)
    }

    /// How often something that starts like this was said so far.
    pub fn count(&self, start: &str) -> usize {
        self.past().filter(|past| past.starts_with(start)).count()
    }

    pub fn past(&self) -> impl Iterator<Item = &str> {
        self.past.iter().map(String::as_str)
    }

    /// Takes the events there are by now.
    pub fn drain(&mut self) -> Vec<Event> {
        std::iter::from_fn(|| self.events.try_recv().ok()).collect()
    }

    /// The lines said by now.
    pub fn heard(&mut self) -> Vec<String> {
        let mut lines = Vec::new();
        while let Ok(line) = self.lines.try_recv() {
            self.past.push(line.clone());
            lines.push(line);
        }
        lines
    }

    /// The next picture that is right. Older ones may come before it.
    pub async fn picture(&mut self, what: &str, is_it: impl Fn(&Frame) -> bool) -> Frame {
        loop {
            if let Event::Frame(frame) = self.event(what).await
                && is_it(&frame)
            {
                return frame;
            }
        }
    }

    /// The next event of any kind.
    pub async fn event(&mut self, what: &str) -> Event {
        match timeout(LIMIT, self.events.recv()).await {
            Ok(Some(event)) => {
                let seen = match &event {
                    Event::Frame(frame) => {
                        let middle = colour(frame, frame.width / 2, frame.height / 2);
                        format!("< {event:?}, {middle:06x} in the middle")
                    }
                    other => format!("< {other:?}"),
                };
                self.past.push(seen);
                event
            }
            Ok(None) => self.missing(what, "the events ended"),
            Err(_) => self.missing(what, "it never came"),
        }
    }

    fn missing(&mut self, what: &str, why: &str) -> ! {
        self.heard();
        let from = self.past.len().saturating_sub(60);
        panic!(
            "waited for {what:?}: {why}. Before that:\n{}",
            self.past[from..].join("\n")
        );
    }

    /// Moves the pointer, presses the left button and lets go.
    pub fn click(&self, x: f32, y: f32) {
        self.button(x, y, true);
        self.button(x, y, false);
    }

    pub fn button(&self, x: f32, y: f32, down: bool) {
        self.send(Input::Button {
            x,
            y,
            button: Button::Left,
            down,
            modifiers: Modifiers::default(),
        });
    }

    pub fn point(&self, x: f32, y: f32) {
        self.send(Input::Move {
            x,
            y,
            modifiers: Modifiers::default(),
        });
    }

    /// The process of the program, also when another process started it.
    pub async fn program(&mut self) -> u32 {
        self.tell("pid").await;
        self.hears("pid ").await["pid ".len()..]
            .parse()
            .expect("a number")
    }

    /// The process of the hidden desktop: the parent of its program.
    pub fn helper(&self) -> u32 {
        parent(self.session().program_pid()).expect("the program runs")
    }
}

async fn pass_on(from: impl tokio::io::AsyncRead + Unpin, lines: mpsc::UnboundedSender<String>) {
    let mut from = BufReader::new(from).lines();
    while let Ok(Some(line)) = from.next_line().await {
        if lines.send(line).is_err() {
            break;
        }
    }
}

/// The colour at a place of the picture, without the alpha byte, which has to say opaque.
pub fn colour(frame: &Frame, x: u32, y: u32) -> u32 {
    let at = ((y * frame.width + x) * 4) as usize;
    let pixel = u32::from_le_bytes(frame.bgra[at..at + 4].try_into().expect("four bytes"));
    assert_eq!(pixel >> 24, 0xff, "opaque at {x},{y}");
    pixel & 0xff_ffff
}

pub fn parent(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.rsplit_once(')')?;
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// Waits until a process has ended, whoever reaps it.
pub async fn ended(pid: u32) {
    let gone = || {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"));
        stat.is_err() || stat.is_ok_and(|stat| stat.contains(") Z "))
    };
    let waited = timeout(LIMIT, async {
        while !gone() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    waited.await.expect("the process ends");
}

pub async fn vanished(path: &Path) {
    let waited = timeout(LIMIT, async {
        while path.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    waited.await.expect("it is removed");
}
