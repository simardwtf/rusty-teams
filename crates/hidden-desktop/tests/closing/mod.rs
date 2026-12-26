//! How a program on a hidden desktop ends: it is asked, once, and waited for, whatever becomes of
//! Teams. The user's mail hangs on this.

mod mailcraft;

use std::io::Write as _;
use std::os::fd::AsRawFd as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use hidden_desktop::{Session, StartError};
use surface::{Ended, Input, Modifiers};
use tokio::io::AsyncWriteExt as _;
use tokio::sync::mpsc;

use crate::gone;
use crate::support::{LIMIT, Stage, Strings, config, ended, parent, size, vanished};

/// Names the socket for the puppet in the environment of [`teams`].
const TEAMS: &str = "HIDDEN_DESKTOP_TEAMS";
/// Ends [`teams`] on a machine that cannot draw.
const NO_GRAPHICS: i32 = 77;
/// What the helper takes for a minute.
const MINUTE: Duration = Duration::from_millis(400);
/// Never reached.
const LONG: Duration = Duration::from_secs(600);

/// Not a test of its own but a Teams that can be killed. It does what its standard input says.
#[test]
fn teams() {
    let Some(strings) = std::env::var_os(TEAMS) else {
        return;
    };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let config = match mailcraft::config() {
        Some(config) => config,
        None => config(strings.as_ref(), size(640, 480, 1.)),
    };
    let (session, mut events) = match runtime.block_on(Session::start(config)) {
        Ok(started) => started,
        Err(StartError::NoGraphics) => std::process::exit(NO_GRAPHICS),
        Err(error) => panic!("{error}"),
    };
    runtime.spawn(async move { while events.recv().await.is_some() {} });
    for line in std::io::stdin().lines() {
        match line.unwrap().as_str() {
            "lose graphics" => session.lose_graphics(false),
            "ask to close" => session.ask_to_close(),
            "type" => {
                session.send(Input::Focused);
                session.send(Input::Text("x".into()));
            }
            other => panic!("Teams does not know {other}"),
        }
    }
}

struct Teams {
    process: tokio::process::Child,
    words: tokio::process::ChildStdin,
}

impl Teams {
    async fn told(&mut self, words: &str) {
        self.words.write_all(words.as_bytes()).await.unwrap();
        self.words.write_all(b"\n").await.unwrap();
    }

    async fn is_killed(&mut self) {
        self.process.kill().await.unwrap();
    }
}

/// A puppet that belongs to another Teams.
async fn with_teams() -> Option<(Teams, Stage)> {
    // As when the terminal goes in which it was started.
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    with_teams_that(writer.into(), &[]).await
}

/// One that prints its errors, and those of its helper, there and has these variables as well.
async fn with_teams_that(errors: Stdio, env: &[(&str, &str)]) -> Option<(Teams, Stage)> {
    let strings = Strings::new();
    let mut process = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["closing::teams", "--exact", "--nocapture"])
        .env(TEAMS, strings.path())
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(errors)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let words = process.stdin.take().unwrap();
    let mut stage = tokio::select! {
        stage = Stage::with(None, mpsc::channel(1).1, strings) => stage,
        status = process.wait() => {
            assert_eq!(status.unwrap().code(), Some(NO_GRAPHICS));
            println!("SKIPPED: there is no EGL device on this machine");
            return None;
        }
    };
    stage.tell("open main 320 240 0000ff").await;
    stage.settle().await;
    Some((Teams { process, words }, stage))
}

async fn with_main() -> Option<Stage> {
    let (stage, _) = Stage::with_main(size(640, 480, 1.), "0000ff").await?;
    Some(stage)
}

fn folder(stage: &Stage) -> PathBuf {
    stage.display.parent().expect("a folder").to_owned()
}

fn signal(pid: u32, signal: libc::c_int) {
    // SAFETY: a process of this test that runs, so its number is nobody else's.
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, signal) }, 0);
}

/// Long enough for a request that must not come.
async fn a_while(stage: &mut Stage) {
    stage.settle().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    stage.settle().await;
}

fn asked(stage: &Stage) -> usize {
    stage
        .past()
        .filter(|line| line.ends_with("asked to close"))
        .count()
}

#[tokio::test(flavor = "multi_thread")]
async fn asking_to_close_asks_the_main_window_and_kills_nothing() {
    let Some(mut stage) = with_main().await else {
        return;
    };
    stage.tell("open second 200 100 00ff00").await;
    stage.hears("second configured").await;
    let (helper, program) = (stage.helper(), stage.session().program_pid());
    stage.session().shorten_waits(MINUTE, MINUTE, MINUTE);
    stage.session().ask_to_close();
    stage.hears("main asked to close").await;
    a_while(&mut stage).await;
    tokio::time::sleep(MINUTE * 2).await;
    assert_eq!(asked(&stage), 1);
    assert_eq!(
        parent(program),
        Some(helper),
        "Teams is there, so nothing ends it"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_no_keeps_the_program() {
    let Some(mut stage) = with_main().await else {
        return;
    };
    stage.send(Input::Focused);
    stage.session().ask_to_close();
    stage.hears("main asked to close").await;
    stage.tell("open question 200 100 00ff00").await;
    stage.hears("question configured").await;
    stage.hears("question has the keyboard").await;
    stage.click(320., 240.);
    stage.hears("question button 0x110 down").await;
    stage.tell("destroy question").await;
    stage.click(5., 5.);
    stage.hears("main button 0x110 down").await;
    stage.tell("paint main 00ff00").await;
    let green = |frame: &surface::Frame| crate::colour(frame, 5, 5) == 0x00ff00;
    stage.picture("it goes on", green).await;
    assert_eq!(asked(&stage), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_request_is_not_sent_while_the_first_is_open() {
    let Some(mut stage) = with_main().await else {
        return;
    };
    let helper = stage.helper();
    stage.session().ask_to_close();
    stage.hears("main asked to close").await;
    // None of this is work in the program.
    stage.send(Input::Focused);
    stage.point(20., 20.);
    stage.send(Input::Scroll {
        x: 20.,
        y: 20.,
        dx: 0.,
        dy: 60.,
        modifiers: Modifiers::default(),
    });
    stage.button(20., 20., false);
    stage.send(Input::FocusLost);
    stage.session().resize(size(600, 400, 1.));
    stage.session().set_visible(false);
    stage.session().ask_to_close();
    a_while(&mut stage).await;
    stage.session = None;
    a_while(&mut stage).await;
    signal(helper, libc::SIGTERM);
    a_while(&mut stage).await;
    assert_eq!(asked(&stage), 1);
    stage.tell("exit 0").await;
    ended(helper).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn after_the_user_went_on_a_new_quit_asks_again() {
    let Some(mut stage) = with_main().await else {
        return;
    };
    let helper = stage.helper();
    stage.send(Input::Focused);
    stage.session().ask_to_close();
    stage.hears("main asked to close").await;
    stage.click(20., 20.);
    stage.session().ask_to_close();
    stage.hears("main asked to close").await;
    stage.send(Input::Text("a".into()));
    stage.session().ask_to_close();
    stage.hears("main asked to close").await;
    stage.send(Input::Key {
        name: "Enter".into(),
        modifiers: Modifiers::default(),
        down: true,
    });
    stage.session = None;
    stage.hears("main asked to close").await;
    a_while(&mut stage).await;
    assert_eq!(asked(&stage), 4);
    stage.tell("exit 0").await;
    ended(helper).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn when_teams_goes_the_program_is_asked_and_waited_for() {
    let Some(mut stage) = with_main().await else {
        return;
    };
    let (helper, folder) = (stage.helper(), folder(&stage));
    stage.tell("paint main changing").await;
    stage.tell("busy main on").await;
    stage.tell("leave 5000").await;
    stage.settle().await;
    let before = stage.count("main turn");
    stage.session = None;
    stage.hears("main asked to close").await;
    stage.hears("left").await;
    // It could draw while it took its time.
    assert!(stage.count("main turn") >= before + 3);
    assert_eq!(asked(&stage), 1);
    ended(helper).await;
    vanished(&folder).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_killed_teams_is_the_same() {
    let Some((mut teams, mut stage)) = with_teams().await else {
        return;
    };
    let program = stage.program().await;
    let (helper, folder) = (parent(program).unwrap(), folder(&stage));
    stage.tell("leave 1500").await;
    stage.settle().await;
    teams.is_killed().await;
    stage.hears("main asked to close").await;
    stage.hears("left").await;
    assert_eq!(asked(&stage), 1);
    ended(helper).await;
    vanished(&folder).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_killed_teams_that_had_asked_asks_no_second_time() {
    let Some((mut teams, mut stage)) = with_teams().await else {
        return;
    };
    let helper = parent(stage.program().await).unwrap();
    teams.told("ask to close").await;
    stage.hears("main asked to close").await;
    teams.is_killed().await;
    a_while(&mut stage).await;
    assert_eq!(asked(&stage), 1);
    stage.tell("exit 0").await;
    ended(helper).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_signal_to_the_helper_is_the_same() {
    for told in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
        let Some(mut stage) = with_main().await else {
            return;
        };
        let (helper, folder) = (stage.helper(), folder(&stage));
        let program = stage.session().program_pid();
        stage.tell("leave 1000").await;
        stage.settle().await;
        signal(helper, told);
        assert_eq!(gone(&mut stage).await, Ended::Stopped);
        assert_eq!(parent(program), Some(helper), "Teams hears of it at once");
        stage.hears("main asked to close").await;
        signal(helper, told);
        stage.hears("left").await;
        assert_eq!(asked(&stage), 1);
        ended(helper).await;
        vanished(&folder).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_that_will_not_close_loses_the_display_after_the_wait() {
    let Some(mut stage) = with_main().await else {
        return;
    };
    let (helper, program) = (stage.helper(), stage.session().program_pid());
    let folder = folder(&stage);
    let wait = Duration::from_millis(1500);
    stage.session().shorten_waits(MINUTE, wait, LONG);
    let start = Instant::now();
    stage.session = None;
    stage.hears("main asked to close").await;
    stage.hears("the desktop has gone").await;
    assert!(start.elapsed() >= wait);
    ended(program).await;
    ended(helper).await;
    vanished(&folder).await;
    assert_eq!(asked(&stage), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn with_teams_there_the_wait_is_the_same() {
    let Some(mut stage) = with_main().await else {
        return;
    };
    let helper = stage.helper();
    let wait = Duration::from_millis(1500);
    stage.session().shorten_waits(MINUTE, wait, LONG);
    let start = Instant::now();
    stage.session().lose_graphics(true);
    assert_eq!(gone(&mut stage).await, Ended::Stopped);
    // As after a Teams that has gone, the helper keeps nothing of this one.
    stage.hears("main asked to close").await;
    stage.settle().await;
    let output = std::fs::read_link(format!("/proc/{helper}/fd/2")).unwrap();
    assert_eq!(output, Path::new("/dev/null"));
    stage.hears("the desktop has gone").await;
    assert!(start.elapsed() >= wait);
    ended(helper).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_without_a_window_is_waited_for_too() {
    // One that never had one: it is asked as soon as it has one.
    let Some(mut stage) = Stage::open(size(640, 480, 1.)).await else {
        return;
    };
    let helper = stage.helper();
    stage.session = None;
    a_while(&mut stage).await;
    stage.tell("open main 320 240 0000ff").await;
    stage.hears("main asked to close").await;
    stage.tell("exit 0").await;
    ended(helper).await;

    // One that has closed it and still saves: there is nothing to ask.
    let mut stage = with_main().await.expect("as before");
    let helper = stage.helper();
    stage.tell("destroy main").await;
    stage.settle().await;
    let wait = Duration::from_millis(1500);
    stage.session().shorten_waits(MINUTE, wait, LONG);
    let start = Instant::now();
    stage.session = None;
    stage.hears("the desktop has gone").await;
    assert!(start.elapsed() >= wait);
    assert_eq!(asked(&stage), 0);
    ended(helper).await;
}

/// Has the program write for a time, as fast as it can but not faster than it is heard.
async fn write_for(stage: &mut Stage, time: Duration, file: &Path) {
    let end = Instant::now() + time;
    while Instant::now() < end {
        stage.tell(&format!("write 2 {}", file.display())).await;
        stage.tell("pid").await;
        stage.hears("pid ").await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_that_still_writes_is_waited_for() {
    // On a real disk: writing to memory does not count.
    let disk = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let file = disk.path().join("mailbox");
    let Some(mut stage) = with_main().await else {
        return;
    };
    let helper = stage.helper();
    let wait = Duration::from_millis(1200);
    stage.session().shorten_waits(MINUTE, wait, LONG);
    stage.session = None;
    stage.hears("main asked to close").await;
    write_for(&mut stage, wait * 3, &file).await;
    let start = Instant::now();
    stage.hears("the desktop has gone").await;
    assert!(start.elapsed() >= wait - MINUTE, "{:?}", start.elapsed());
    ended(helper).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn even_one_that_writes_for_ever_is_not_waited_for_that_long() {
    let disk = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let file = disk.path().join("mailbox");
    let Some(mut stage) = with_main().await else {
        return;
    };
    let (helper, program) = (stage.helper(), stage.session().program_pid());
    let limit = Duration::from_millis(2500);
    stage.session().shorten_waits(MINUTE, MINUTE * 3, limit);
    let start = Instant::now();
    stage.session = None;
    let writing = async {
        loop {
            stage.tell(&format!("write 2 {}", file.display())).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::select! {
        () = writing => {}
        () = ended(program) => {}
    }
    assert!(start.elapsed() >= limit);
    ended(helper).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_opened_after_teams_has_gone_opens_in_the_real_browser() {
    last_page(|stage| stage.session = None).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn and_so_does_one_after_teams_has_heard_the_last_word() {
    last_page(|stage| stage.session().lose_graphics(true)).await;
}

/// Opens a page once `end` has made the desktop end.
async fn last_page(end: impl FnOnce(&mut Stage)) {
    let place = tempfile::tempdir().unwrap();
    let opened = place.path().join("opened");
    let script = place.path().join("browser");
    std::fs::write(
        &script,
        "printf %s \"$2\" >\"$1.part\"; mv \"$1.part\" \"$1\"",
    )
    .unwrap();
    let strings = Strings::new();
    let mut config = config(&strings.path(), size(640, 480, 1.));
    let browser = format!("/bin/sh {} {}", script.display(), opened.display());
    config.program.env.push(("BROWSER".into(), browser.into()));
    let (session, events) = match Session::start(config).await {
        Ok(started) => started,
        Err(StartError::NoGraphics) => return println!("SKIPPED: there is no EGL device"),
        Err(error) => panic!("{error}"),
    };
    let mut stage = Stage::with(Some(session), events, strings).await;
    let helper = stage.helper();
    stage.tell("open main 320 240 0000ff").await;
    stage.settle().await;
    end(&mut stage);
    stage.hears("main asked to close").await;
    // The last thing it does.
    stage.tell("browse https://example.org/last").await;
    stage.tell("exit 0").await;
    ended(helper).await;
    let start = Instant::now();
    while !opened.exists() {
        assert!(start.elapsed() < LIMIT, "it was not opened");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        std::fs::read_to_string(opened).unwrap(),
        "https://example.org/last"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn no_title_and_no_key_is_printed_when_teams_is_debugged() {
    let printed = tempfile::NamedTempFile::new().unwrap();
    let errors = printed.reopen().unwrap().into();
    // It makes the Wayland library print everything it hears and says.
    let debug = [("WAYLAND_DEBUG", "1")];
    let Some((mut teams, mut stage)) = with_teams_that(errors, &debug).await else {
        return;
    };
    let helper = parent(stage.program().await).unwrap();
    teams.told("type").await;
    stage.hears("main key 45 down").await;
    // The program has it, as in a window of its own.
    stage.tell("variable WAYLAND_DEBUG").await;
    stage.hears("WAYLAND_DEBUG is \"1\"").await;
    stage.tell("exit 0").await;
    ended(helper).await;
    let printed = std::fs::read_to_string(printed.path()).unwrap();
    for word in ["title", "wl_keyboard", "->"] {
        assert!(!printed.contains(word), "{word}");
    }
}

/// What the files are that a process has open.
fn open_files(pid: u32) -> Vec<PathBuf> {
    let list = std::fs::read_dir(format!("/proc/{pid}/fd")).unwrap();
    // One may be closed meanwhile.
    list.filter_map(|file| std::fs::read_link(file.unwrap().path()).ok())
        .collect()
}

fn session_of(pid: u32) -> u32 {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let (_, rest) = stat.rsplit_once(')').unwrap();
    rest.split_whitespace().nth(3).unwrap().parse().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_helper_keeps_nothing_of_teams() {
    // Things Teams has open and did not mean to hand on.
    let mut lock = tempfile::NamedTempFile::new().unwrap();
    lock.write_all(b"lock").unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    for fd in [lock.as_file().as_raw_fd(), port.as_raw_fd()] {
        // SAFETY: only a flag of a file of this test.
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFD, 0) }, 0);
    }
    let port = std::fs::read_link(format!("/proc/self/fd/{}", port.as_raw_fd())).unwrap();
    let Some(mut stage) = with_main().await else {
        return;
    };
    let (helper, program) = (stage.helper(), stage.session().program_pid());
    for pid in [helper, program] {
        let files = open_files(pid);
        assert!(!files.iter().any(|file| file == lock.path()), "{files:?}");
        assert!(!files.contains(&port), "{files:?}");
        assert_eq!(session_of(pid), helper);
    }
    let folder_of = |pid| std::fs::read_link(format!("/proc/{pid}/cwd")).unwrap();
    assert_eq!(folder_of(helper), Path::new("/"));
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    assert_eq!(folder_of(program), home.canonicalize().unwrap());

    // Whoever reads what Teams prints is not kept waiting for its end.
    stage.session = None;
    stage.hears("main asked to close").await;
    stage.settle().await;
    for output in [1, 2] {
        let file = std::fs::read_link(format!("/proc/{helper}/fd/{output}")).unwrap();
        assert_eq!(file, Path::new("/dev/null"));
    }
    stage.tell("exit 0").await;
    ended(helper).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_terminal_that_has_gone_ends_nothing() {
    let Some((mut teams, mut stage)) = with_teams().await else {
        return;
    };
    let helper = parent(stage.program().await).unwrap();
    // The helper has a warning about this and nowhere to say it.
    teams.told("lose graphics").await;
    stage.hears("main configured").await;
    stage.settle().await;
    assert!(parent(helper).is_some());
    teams.is_killed().await;
    stage.hears("main asked to close").await;
    stage.tell("exit 0").await;
    ended(helper).await;
}
