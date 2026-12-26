//! The same with the real MailCraft, only when `MAILCRAFT_BIN` names it. What counts is what is in
//! the mailbox afterwards, read with the `mailcraft-cli` beside it.
//!
//! Another MailCraft may be running on this machine. This one shares nothing with it: it has a
//! mailbox, a home, settings, a session bus and a port of its own. It has no account, so nothing is
//! sent anywhere.

use std::ffi::{OsStr, OsString};
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use hidden_desktop::{Config, Program, Session, StartError};
use surface::{Ended, Event, Input, Modifiers};
use tokio::sync::mpsc;

use super::{LONG, NO_GRAPHICS, TEAMS, signal};
use crate::support::{LIMIT, ended, helper, parent, size, vanished};

const MAILCRAFT: &str = "MAILCRAFT_BIN";
/// Names the mailbox and the port in the environment of [`super::teams`].
const MAILBOX: &str = "HIDDEN_DESKTOP_MAILBOX";
const PORT: &str = "HIDDEN_DESKTOP_PORT";
/// So many that writing them is no matter of a moment.
const MESSAGES: usize = 400;

/// What [`super::teams`] shows when it is started for a test in here.
pub fn config() -> Option<Config> {
    let (mailbox, port) = (std::env::var_os(MAILBOX)?, std::env::var_os(PORT)?);
    Some(showing(mailbox, port, std::env::vars_os().collect()))
}

fn showing(mailbox: OsString, port: OsString, env: Vec<(OsString, OsString)>) -> Config {
    Config {
        helper: helper(),
        program: Program {
            path: std::env::var_os(MAILCRAFT).expect("MailCraft").into(),
            args: vec!["--mailbox".into(), mailbox, "--control".into(), port],
            env,
        },
        size: size(1280, 800, 1.),
    }
}

/// A home with a mailbox in it, and a session bus.
struct Home {
    root: tempfile::TempDir,
    bus: Child,
    env: Vec<(OsString, OsString)>,
    port: u16,
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = self.bus.kill();
        let _ = self.bus.wait();
    }
}

impl Home {
    fn new() -> Option<Home> {
        let Some(program) = std::env::var_os(MAILCRAFT) else {
            println!("SKIPPED: {MAILCRAFT} is not set");
            return None;
        };
        let root = tempfile::tempdir().unwrap();
        let mut env = vec![
            ("PATH".into(), std::env::var_os("PATH").unwrap()),
            (MAILCRAFT.into(), program),
        ];
        for (name, folder) in [
            ("HOME", "home"),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_DATA_HOME", "data"),
            ("XDG_CACHE_HOME", "cache"),
            ("XDG_STATE_HOME", "state"),
            ("XDG_RUNTIME_DIR", "run"),
        ] {
            let folder = root.path().join(folder);
            std::fs::create_dir(&folder).unwrap();
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
            env.push((name.into(), folder.into()));
        }
        let mut bus = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .env_clear()
            .envs(env.clone())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut address = String::new();
        let said = bus.stdout.take().unwrap();
        BufReader::new(said).read_line(&mut address).unwrap();
        env.push(("DBUS_SESSION_BUS_ADDRESS".into(), address.trim().into()));
        let port = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = port.local_addr().unwrap().port();
        let home = Home {
            root,
            bus,
            env,
            port,
        };
        let mail: String = (0..MESSAGES)
            .map(|number| {
                format!(
                    "From ann@example.org Mon Dec  1 10:00:00 2026\n\
                     From: Ann <ann@example.org>\nTo: Bob <bob@example.org>\n\
                     Subject: Message {number}\nDate: Mon, 1 Dec 2026 10:00:00 +0000\n\
                     Message-ID: <{number}@example.org>\n\n{}\n\n",
                    format!("Line of message {number}.\n").repeat(500)
                )
            })
            .collect();
        let old = home.root.path().join("old.mbox");
        std::fs::write(&old, mail).unwrap();
        home.cli([
            "import".as_ref(),
            home.mailbox().as_os_str(),
            old.as_os_str(),
        ]);
        Some(home)
    }

    fn mailbox(&self) -> PathBuf {
        self.root.path().join("mailbox.mailcraft")
    }

    fn command(&self, program: impl AsRef<OsStr>) -> Command {
        let mut command = Command::new(program);
        command.env_clear().envs(self.env.clone());
        command
    }

    /// What `mailcraft-cli` prints. It takes the lock MailCraft has, so this also says that
    /// MailCraft has let go of the mailbox.
    fn cli<'a>(&self, args: impl IntoIterator<Item = &'a OsStr>) -> String {
        let program = PathBuf::from(std::env::var_os(MAILCRAFT).unwrap());
        let mut command = self.command(program.with_file_name("mailcraft-cli"));
        let output = command.args(args).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    /// Every message of a folder as text. All of the mail there was has to be there, too.
    fn read(&self, folder: &str) -> String {
        let mailbox = self.mailbox();
        let out = self.root.path().join("read.mbox");
        let export = |folder: &str| {
            let _ = std::fs::remove_file(&out);
            let args = ["export".as_ref(), mailbox.as_os_str(), out.as_os_str()];
            self.cli(args.into_iter().chain(["--folder", folder].map(OsStr::new)));
            std::fs::read_to_string(&out).unwrap_or_default()
        };
        let inbox = export("inbox");
        for number in 0..MESSAGES {
            let line = format!("Line of message {number}.");
            assert_eq!(inbox.matches(&line).count(), 500, "message {number}");
        }
        export(folder)
    }

    fn calendar(&self) -> String {
        let list = "calendar.list={\"from\":\"2026-01-01\",\"to\":\"2028-01-01\"}";
        let mailbox = self.mailbox();
        let args = ["run".as_ref(), "--file".as_ref(), mailbox.as_os_str()];
        self.cli(
            args.into_iter()
                .chain(["--cmd", list, "--print"].map(OsStr::new)),
        )
    }

    fn key(&self) -> PathBuf {
        let key = format!("config/mailcraft/control-key.local-{}", self.port);
        self.root.path().join(key)
    }

    /// Whether MailCraft came to its own end: the last it does is to remove this file.
    fn is_left_tidy(&self) -> bool {
        !self.key().exists()
    }

    async fn show(&self) -> Option<(Session, mpsc::Receiver<Event>)> {
        let port = self.port.to_string();
        let config = showing(self.mailbox().into(), port.into(), self.env.clone());
        match Session::start(config).await {
            Ok(started) => Some(started),
            Err(StartError::NoGraphics) => {
                println!("SKIPPED: there is no EGL device on this machine");
                None
            }
            Err(error) => panic!("{error}"),
        }
    }

    /// Waits until the mailbox is open.
    fn control(&self) -> Control {
        let key = self.key();
        let start = Instant::now();
        loop {
            assert!(
                start.elapsed() < LIMIT,
                "MailCraft does not open its mailbox"
            );
            std::thread::sleep(Duration::from_millis(50));
            let Ok(text) = std::fs::read_to_string(&key) else {
                continue;
            };
            let Ok(stream) = TcpStream::connect(("127.0.0.1", self.port)) else {
                continue;
            };
            stream.set_read_timeout(Some(LIMIT)).unwrap();
            let mut control = Control {
                key: text.trim().to_owned(),
                stream: BufReader::new(stream),
            };
            if text.trim().len() == 64
                && control
                    .ask("app.status", "{}")
                    .contains(r#""mailbox":"open""#)
            {
                return control;
            }
        }
    }
}

/// MailCraft's own control channel.
struct Control {
    key: String,
    stream: BufReader<TcpStream>,
}

impl Control {
    fn ask(&mut self, method: &str, params: &str) -> String {
        let key = &self.key;
        let line = format!(r#"{{"id":1,"key":"{key}","method":"{method}","params":{params}}}"#);
        writeln!(self.stream.get_mut(), "{line}").unwrap();
        let mut answer = String::new();
        self.stream.read_line(&mut answer).unwrap();
        answer
    }

    fn run(&mut self, method: &str, params: &str) -> String {
        let answer = self.ask(method, params);
        assert!(answer.contains(r#""ok":true"#), "{method}: {answer}");
        answer
    }

    /// Starts a message and changes it: MailCraft does not save one that nobody has changed.
    fn write_message(&mut self, subject: &str, body: &str) {
        let start = format!(r#"{{"to":"bob@example.org","subject":"{subject}"}}"#);
        self.run("mail.new", &start);
        self.run("compose.set", &format!(r#"{{"body":"{body}"}}"#));
    }

    /// Whether a window of its own says this about itself.
    fn window_says(&mut self, what: &str) -> bool {
        let answer = self.run("ui.inspect", "{}");
        let windows = answer.split_once(r#""windows":["#).expect(&answer).1;
        windows.contains(what)
    }

    fn wait_for_window(&mut self, what: &str) {
        let start = Instant::now();
        while !self.window_says(what) {
            assert!(start.elapsed() < LIMIT, "no window says {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Types into the title of a new appointment, as the user does.
    async fn open_unsaved_appointment(&mut self, session: &Session) {
        session.send(Input::Focused);
        self.run("ui.openWindow", r#"{"new":"appointment"}"#);
        self.wait_for_window(r#""kind":"newEvent""#);
        let start = Instant::now();
        while !self.window_says(r#""dirty":true"#) {
            assert!(start.elapsed() < LIMIT, "nothing was typed");
            session.send(Input::Text("Dentist".into()));
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

/// The pictures would fill up what waits for the page.
fn look_at(mut events: mpsc::Receiver<Event>) -> tokio::task::JoinHandle<Option<Ended>> {
    tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            if let Event::Gone(ended) = event {
                return Some(ended);
            }
        }
        None
    })
}

/// The MailCraft with this mailbox.
fn running_with(mailbox: &Path) -> Option<u32> {
    let processes = std::fs::read_dir("/proc").unwrap();
    let mut processes =
        processes.filter_map(|process| process.ok()?.file_name().into_string().ok());
    let found = processes.find(|process| {
        let line = std::fs::read(format!("/proc/{process}/cmdline")).unwrap_or_default();
        let mut words = line.split(|byte| *byte == 0);
        words.nth(1) == Some(b"--mailbox")
            && words.next() == Some(mailbox.as_os_str().as_encoded_bytes())
    });
    found?.parse().ok()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_being_written_is_in_drafts_after_teams_was_killed() {
    let Some(home) = Home::new() else {
        return;
    };
    let mut teams = home
        .command(std::env::current_exe().unwrap())
        .args(["closing::teams", "--exact", "--nocapture"])
        .env(TEAMS, "")
        .env(MAILBOX, home.mailbox())
        .env(PORT, home.port.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_secs(1));
    if let Some(status) = teams.try_wait().unwrap() {
        assert_eq!(status.code(), Some(NO_GRAPHICS));
        return println!("SKIPPED: there is no EGL device on this machine");
    }
    let mut control = home.control();
    control.write_message("Unfinished", "What was typed last.");
    // A second one: the first is put aside.
    control.write_message("Also unfinished", "In front.");
    let mailcraft = running_with(&home.mailbox()).expect("it runs");
    let desktop = parent(mailcraft).unwrap();
    let start = Instant::now();
    teams.kill().unwrap();
    teams.wait().unwrap();
    ended(mailcraft).await;
    println!(
        "MailCraft had ended {:?} after Teams was killed",
        start.elapsed()
    );
    ended(desktop).await;
    let drafts = home.read("drafts");
    for text in [
        "Unfinished",
        "What was typed last.",
        "Also unfinished",
        "In front.",
    ] {
        assert!(drafts.contains(text), "{text}: {drafts}");
    }
    assert!(home.is_left_tidy());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_appointment_nobody_answers_about_is_all_that_is_lost() {
    let Some(home) = Home::new() else {
        return;
    };
    let Some((session, events)) = home.show().await else {
        return;
    };
    let mailcraft = session.program_pid();
    let desktop = parent(mailcraft).unwrap();
    let wait = Duration::from_secs(4);
    session.shorten_waits(Duration::from_secs(60), wait, LONG);
    look_at(events);
    let mut control = home.control();
    control.run(
        "calendar.new",
        r#"{"title":"Saved before","start":"2027-01-10T10:00"}"#,
    );
    control.write_message("Unfinished", "What was typed last.");
    control.open_unsaved_appointment(&session).await;
    let start = Instant::now();
    drop(session);
    control.wait_for_window(r#""asking":true"#);
    ended(mailcraft).await;
    assert!(start.elapsed() >= wait, "it waited for an answer");
    println!(
        "without an answer MailCraft had ended after {:?}",
        start.elapsed()
    );
    ended(desktop).await;
    let drafts = home.read("drafts");
    assert!(drafts.contains("What was typed last."), "{drafts}");
    let calendar = home.calendar();
    assert!(calendar.contains("Saved before"), "{calendar}");
    assert!(
        !calendar.contains("Dentist"),
        "MailCraft saves it after all: {calendar}"
    );
    assert!(home.is_left_tidy());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_mailbox_is_whole_after_the_display_was_taken_away() {
    let Some(home) = Home::new() else {
        return;
    };
    let Some((session, events)) = home.show().await else {
        return;
    };
    let mailcraft = session.program_pid();
    let end = look_at(events);
    let mut control = home.control();
    control.write_message("Unfinished", "As it was last saved.");
    control.run("compose.saveDraft", "{}");
    control.run("compose.set", r#"{"body":"What was typed after that."}"#);
    // Not on the disk yet.
    control.run(
        "calendar.new",
        r#"{"title":"A moment before","start":"2027-01-10T10:00"}"#,
    );
    let start = Instant::now();
    signal(parent(mailcraft).unwrap(), libc::SIGKILL);
    assert_eq!(end.await.unwrap(), Some(Ended::Stopped));
    ended(mailcraft).await;
    println!(
        "without its display MailCraft had ended after {:?}",
        start.elapsed()
    );
    let calendar = home.calendar();
    assert!(calendar.contains("A moment before"), "{calendar}");
    let drafts = home.read("drafts");
    assert!(drafts.contains("As it was last saved."), "{drafts}");
    assert!(
        !drafts.contains("What was typed after that."),
        "even that is saved"
    );
    assert!(home.is_left_tidy());
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_keeps_mailcraft_and_the_next_quit_asks_again() {
    let Some(home) = Home::new() else {
        return;
    };
    let Some((session, events)) = home.show().await else {
        return;
    };
    let mailcraft = session.program_pid();
    let desktop = parent(mailcraft).unwrap();
    let folder = home.root.path().join("run");
    let end = look_at(events);
    let press = |name: &str| {
        for down in [true, false] {
            session.send(Input::Key {
                name: name.into(),
                modifiers: Modifiers::default(),
                down,
            });
        }
    };
    let mut control = home.control();
    control.open_unsaved_appointment(&session).await;
    session.ask_to_close();
    control.wait_for_window(r#""asking":true"#);
    // Cancel.
    press("Escape");
    control.wait_for_window(r#""asking":false"#);
    assert!(control.window_says(r#""dirty":true"#), "it is still there");

    session.ask_to_close();
    control.wait_for_window(r#""asking":true"#);
    // Save.
    press("Enter");
    assert_eq!(end.await.unwrap(), Some(Ended::Closed));
    ended(mailcraft).await;
    ended(desktop).await;
    for entry in std::fs::read_dir(folder).unwrap() {
        let entry = entry.unwrap();
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with("rusty-teams")
        {
            vanished(&entry.path()).await;
        }
    }
    assert!(home.calendar().contains("Dentist"));
    home.read("drafts");
}
