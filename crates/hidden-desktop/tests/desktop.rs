//! A program on a hidden desktop as Teams sees it: a real helper process, a real Wayland program
//! (the puppet in `support`), and the pictures that come out.
#![cfg(target_os = "linux")]

mod closing;
mod support;

use std::os::unix::fs::PermissionsExt as _;
use std::time::Duration;

use hidden_desktop::{Config, Helper, Program, Session, StartError};
use support::puppet::BAR;
use support::{Stage, colour, ended, helper, size, vanished};
use surface::{Cursor, Ended, Event, Frame, Input, Modifiers};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// Not a test of its own but the program the hidden desktop runs, see `support::puppet`.
#[test]
fn puppet() {
    if let Some(strings) = std::env::var_os(support::puppet::STRINGS) {
        support::puppet::run(strings.as_ref());
    }
}

/// Which window a pixel of the picture belongs to and which pixel of the window it is.
fn at(frame: &Frame, x: u32, y: u32) -> (u32, u32, u32) {
    let colour = colour(frame, x, y);
    (colour >> 20, colour & 0x3ff, colour >> 10 & 0x3ff)
}

/// Whether every pixel of every window is shown as it was drawn, one beside the other: nothing is
/// scaled or shifted by a part of a pixel. All windows have to be painted with `map`.
fn sharp(frame: &Frame) -> bool {
    let mut above: Vec<(u32, u32, u32)> = Vec::new();
    (0..frame.height).all(|y| {
        let row: Vec<_> = (0..frame.width).map(|x| at(frame, x, y)).collect();
        let along = row
            .windows(2)
            .all(|pair| pair[0].0 != pair[1].0 || pair[1] == (pair[0].0, pair[0].1 + 1, pair[0].2));
        let down = above
            .iter()
            .zip(&row)
            .all(|(up, here)| up.0 != here.0 || *here == (up.0, up.1, up.2 + 1));
        above = row;
        along && down && above.iter().all(|here| here.0 > 0)
    })
}

fn focused(stage: &Stage) {
    stage.send(Input::Focused);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_window_fills_the_tab_and_is_told_it_is_full_screen() {
    // The scale does not divide the size, and still nothing may be left empty at the right or at
    // the bottom.
    let Some(mut stage) = Stage::open(size(1000, 701, 1.5)).await else {
        return;
    };
    stage.tell("open main 320 240 map").await;
    let told = stage.hears("main configured").await;
    assert_eq!(told, "main configured 667 468 fullscreen");
    let whole = |frame: &Frame| {
        let (right, bottom) = (frame.width - 1, frame.height - 1);
        assert!(sharp(frame));
        assert_eq!(at(frame, 0, 0), (1, 0, 0));
        assert_eq!(at(frame, right, bottom), (1, right, bottom));
    };
    let first = stage.picture("the window", |_| true).await;
    assert_eq!((first.width, first.height, first.scale), (1000, 701, 1.5));
    whole(&first);

    // Every picture on the way is a whole one too: none shows the window in a wrong size.
    for step in 1..=20 {
        stage
            .session()
            .resize(size(1000 - 9 * step, 701 - 7 * step, 1.5));
    }
    loop {
        let frame = stage.picture("the last size", |_| true).await;
        whole(&frame);
        if (frame.width, frame.height) == (820, 561) {
            break;
        }
    }
    stage.session().resize(size(820, 561, 2.));
    let doubled = stage
        .picture("the new scale", |frame| frame.scale == 2.)
        .await;
    assert_eq!((doubled.width, doubled.height), (820, 561));
    whole(&doubled);
    stage.settle().await;
    assert!(stage.said("main scale 240") && stage.said("main configured 410 281 fullscreen"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_picture_arrives_top_row_first_blue_first() {
    let Some((_stage, frame)) = Stage::with_main(size(400, 300, 1.), "corners").await else {
        return;
    };
    assert_eq!(frame.bgra.len(), 400 * 300 * 4);
    assert_eq!(frame.bgra[..4], [0, 0, 255, 255], "red, at the top left");
    let corners = [(0, 0), (399, 0), (0, 299), (399, 299)].map(|(x, y)| colour(&frame, x, y));
    assert_eq!(corners, [0xff0000, 0x00ff00, 0x0000ff, 0xffffff]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_window_floats_with_its_own_title_bar() {
    let Some((mut stage, _)) = Stage::with_main(size(800, 600, 1.), "map").await else {
        return;
    };
    stage.tell("open second 300 200 map").await;
    let in_the_middle = |frame: &Frame| at(frame, 250, 200) == (2, 0, 0);
    let frame = stage.picture("it in the middle", in_the_middle).await;
    assert!(sharp(&frame));
    assert_eq!(at(&frame, 249, 200), (1, 249, 200));
    assert_eq!(at(&frame, 549, 399), (2, 299, 199));
    assert_eq!(at(&frame, 550, 399), (1, 550, 399));
    stage.settle().await;
    for line in [
        "main decorated ServerSide",
        "second decorated ClientSide",
        "second bounds 800 600",
        "second configured 0 0",
        // No minimise: there is nothing it could be minimised to.
        "second able fullscreen maximize",
    ] {
        assert!(stage.said(line), "{line}");
    }

    // Its title bar moves it.
    stage.button(260., 210., true);
    stage.hears("second button 0x110 down 10 10").await;
    stage.tell("move second").await;
    stage.settle().await;
    stage.point(310., 240.);
    let moved = |frame: &Frame| at(frame, 300, 230) == (2, 0, 0);
    stage.picture("it moved", moved).await;
    stage.button(310., 240., false);
    stage.point(500., 400.);
    stage
        .hears_that("it stays there", |line| line.ends_with(" 200 170"))
        .await;

    // Maximised it covers everything, and goes back to where it was.
    stage.tell("maximize second").await;
    stage.hears("second configured 800 600 maximized").await;
    let covers = |frame: &Frame| at(frame, 0, 0).0 == 2;
    let frame = stage.picture("it over everything", covers).await;
    assert_eq!(at(&frame, 799, 599), (2, 799, 599));
    stage.tell("minimize second").await;
    stage.tell("unmaximize second").await;
    stage.hears("second configured 300 200").await;
    let frame = stage.picture("it where it was", moved).await;
    assert!(sharp(&frame));

    // One that wants to be larger than the tab is not.
    stage.tell("open big 900 1000 map").await;
    stage.hears("big configured 800 600").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_window_with_a_title_bar_is_resized_at_the_edge_that_is_dragged() {
    let Some((mut stage, _)) = Stage::with_main(size(800, 600, 1.), "map").await else {
        return;
    };
    stage
        .tell(&format!("open second 300 {} map bar", 200 - BAR))
        .await;
    let bar = 2 + 8;
    let there = |frame: &Frame| at(frame, 250, 200) == (bar, 0, 0);
    let frame = stage.picture("both parts of it", there).await;
    assert!(sharp(&frame));
    assert_eq!(at(&frame, 250, 200 + BAR as u32), (2, 0, 0));
    assert_eq!(at(&frame, 549, 399), (2, 299, 199 - BAR as u32));

    stage.button(251., 300., true);
    stage.hears("second button 0x110 down").await;
    stage.tell("resize second left").await;
    stage.settle().await;
    stage.point(201., 300.);
    stage.hears("second configured 350 200 resizing").await;
    // The right edge stays: 50 more on the left.
    let wider = |frame: &Frame| at(frame, 200, 200) == (bar, 0, 0);
    let frame = stage.picture("it wider", wider).await;
    assert_eq!(at(&frame, 549, 399), (2, 349, 199 - BAR as u32));
    stage.button(201., 300., false);
    stage
        .hears_that("the end of it", |line| line == "second configured 350 200")
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_smaller_tab_moves_windows_back_into_sight() {
    let Some((mut stage, _)) = Stage::with_main(size(900, 700, 1.), "map").await else {
        return;
    };
    stage.tell("open wide 600 100 map").await;
    let there = |frame: &Frame| at(frame, 150, 300) == (2, 0, 0);
    stage.picture("it in the middle", there).await;
    // Moved until it hangs over the right and the bottom edge.
    stage.button(160., 310., true);
    stage.hears("wide button 0x110 down 10 10").await;
    stage.tell("move wide").await;
    stage.settle().await;
    stage.point(460., 650.);
    let hanging = |frame: &Frame| at(frame, 450, 640) == (2, 0, 0);
    stage.picture("it over the edges", hanging).await;
    stage.button(460., 650., false);

    stage.session().resize(size(400, 250, 1.));
    stage.hears("wide configured 400 100").await;
    let frame = stage
        .picture("both in the small tab", |frame| {
            frame.width == 400 && at(frame, 0, 249) == (2, 0, 99) && at(frame, 399, 249).1 == 399
        })
        .await;
    assert!(sharp(&frame));
    assert_eq!(
        at(&frame, 0, 150),
        (2, 0, 0),
        "its title bar can be reached"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn clicks_land_where_things_are_drawn() {
    let Some((mut stage, _)) = Stage::with_main(size(1000, 700, 1.), "map").await else {
        return;
    };
    stage.tell("open second 200 120 map bar").await;
    let mut frame = stage
        .picture("both", |frame| at(frame, 500, 350).0 == 2)
        .await;
    for scale in [1., 1.25, 1.5, 2.] {
        // The change comes while both windows are open.
        if scale != 1. {
            stage.session().resize(size(1000, 700, scale));
            let ready = |frame: &Frame| frame.scale == scale && sharp(frame);
            frame = stage.picture("both at the new scale", ready).await;
        }
        assert!(sharp(&frame), "at {scale}");
        let mut windows = Vec::new();
        for (x, y) in [(3, 5), (500, 350), (999, 699), (420, 290), (640, 430)] {
            let (window, inside_x, inside_y) = at(&frame, x, y);
            windows.push(window);
            // The middle of the pixel the user sees.
            let middle = |pixel: u32| (pixel as f32 + 0.5) / scale;
            stage.click(middle(x), middle(y));
            let line = stage
                .hears_that("a click", |line| line.contains(" button 0x110 down "))
                .await;
            let words: Vec<&str> = line.split(' ').collect();
            let expected = ["main", "second", "second-bar"][match window {
                1 => 0,
                2 => 1,
                _ => 2,
            }];
            assert_eq!(words[0], expected, "at {scale}: {x},{y}");
            let landed = |word: &str| (word.parse::<f32>().unwrap() * scale).floor() as u32;
            let landed = (landed(words[4]), landed(words[5]));
            assert_eq!(landed, (inside_x, inside_y), "at {scale}: {x},{y}");
        }
        assert!(windows.contains(&1) && windows.contains(&2), "{windows:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_changes_send_pictures() {
    let Some((mut stage, _)) = Stage::with_main(size(640, 480, 1.), "0000ff").await else {
        return;
    };
    stage.settle().await;
    // Time for a picture nobody needs.
    tokio::time::sleep(Duration::from_secs(1)).await;
    stage.drain();
    tokio::time::sleep(Duration::from_secs(1)).await;
    stage.tell("paint main 00ff00").await;
    let next = stage.picture("the change", |_| true).await;
    assert_eq!(colour(&next, 5, 5), 0x00ff00, "the first one after it");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hidden_tab_gets_one_turn_a_second_and_no_keyboard() {
    let Some((mut stage, _)) = Stage::with_main(size(640, 480, 1.), "changing").await else {
        return;
    };
    focused(&stage);
    stage.hears("main has the keyboard").await;
    stage.tell("busy main on").await;
    for _ in 0..5 {
        stage.picture("a busy program", |_| true).await;
    }
    stage.session().set_visible(false);
    stage.hears("main lost the keyboard").await;
    let mut turns = Vec::new();
    for _ in 0..4 {
        let line = stage.hears("main turn").await;
        turns.push(line.split(' ').nth(2).unwrap().parse::<u64>().unwrap());
        if turns.len() == 2 {
            // What was on its way when the tab went out of sight.
            stage.drain();
        }
    }
    // The first one may have been on its way as well.
    for pair in turns[1..].windows(2) {
        assert!(pair[1] - pair[0] >= 900, "{turns:?}");
    }
    assert!(stage.drain().is_empty(), "a picture nobody sees");

    stage.session().set_visible(true);
    for _ in 0..5 {
        stage.picture("a busy program again", |_| true).await;
    }
    // The keyboard comes back only when the page says so.
    stage.settle().await;
    assert_eq!(stage.count("main has the keyboard"), 1);
    focused(&stage);
    stage.hears("main has the keyboard").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_first_picture_after_showing_is_the_current_one() {
    let Some((mut stage, _)) = Stage::with_main(size(640, 480, 1.), "0000ff").await else {
        return;
    };
    stage.session().set_visible(false);
    // What follows is heard only after that.
    stage.point(5., 5.);
    stage.hears("main entered").await;
    stage.tell("paint main 00ff00").await;
    stage.settle().await;
    stage.drain();
    stage.session().set_visible(true);
    let first = stage.picture("a picture", |_| true).await;
    assert_eq!(colour(&first, 5, 5), 0x00ff00);

    // Also when nothing changed meanwhile: the page may have nothing any more.
    stage.session().set_visible(false);
    stage.session().set_visible(true);
    let same = stage.picture("it again", |_| true).await;
    assert_eq!(colour(&same, 5, 5), 0x00ff00);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stranger_cannot_connect() {
    let Some(mut stage) = Stage::open(size(640, 480, 1.)).await else {
        return;
    };
    let folder = stage.display.parent().expect("a folder").to_owned();
    let mode = std::fs::metadata(&folder).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    // This process started the hidden desktop, but is not a part of its program.
    let mut stranger = tokio::net::UnixStream::connect(&stage.display)
        .await
        .unwrap();
    // wl_display.get_registry, which every program begins with.
    let hello: Vec<u8> = [1_u32, 12 << 16 | 1, 2]
        .iter()
        .flat_map(|word| word.to_ne_bytes())
        .collect();
    let _ = stranger.write_all(&hello).await;
    let mut answer = [0; 16];
    let heard = tokio::time::timeout(support::LIMIT, stranger.read(&mut answer))
        .await
        .expect("an end");
    assert!(matches!(heard, Ok(0) | Err(_)), "it was let in: {heard:?}");

    stage.tell("child").await;
    assert_eq!(stage.hears("child").await, "child let in");
    // Its parent has ended, but it was started by the program all the same.
    stage.tell("orphan").await;
    assert_eq!(stage.hears("orphan").await, "orphan let in");

    let helper = stage.helper();
    stage.tell("exit 0").await;
    ended(helper).await;
    vanished(&folder).await;
}

/// The last event, after which there is none.
async fn gone(stage: &mut Stage) -> Ended {
    let last = loop {
        if let Event::Gone(ended) = stage.event("the end").await {
            break ended;
        }
    };
    let after = tokio::time::timeout(support::LIMIT, stage.events.recv()).await;
    assert!(matches!(after, Ok(None)), "something after it");
    last
}

#[tokio::test(flavor = "multi_thread")]
async fn the_program_ending_is_closed_and_a_signal_is_crashed() {
    for (how, expected) in [
        ("exit 0", Ended::Closed),
        ("exit 3", Ended::Crashed),
        ("die", Ended::Crashed),
    ] {
        let Some((mut stage, _)) = Stage::with_main(size(320, 240, 1.), "0000ff").await else {
            return;
        };
        let helper = stage.helper();
        let folder = stage.display.parent().expect("a folder").to_owned();
        stage.tell(how).await;
        assert_eq!(gone(&mut stage).await, expected, "{how}");
        assert!(!folder.exists(), "Teams hears of it when all is done");
        ended(helper).await;
    }
    // The hidden desktop itself ends without a word.
    let Some((mut stage, _)) = Stage::with_main(size(320, 240, 1.), "0000ff").await else {
        return;
    };
    let helper = stage.helper() as libc::pid_t;
    // SAFETY: a process this test started, which cannot have been reaped by anybody else.
    unsafe { libc::kill(helper, libc::SIGKILL) };
    assert_eq!(gone(&mut stage).await, Ended::Stopped);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_graphics_context_is_rebuilt_with_the_same_windows() {
    let Some((mut stage, _)) = Stage::with_main(size(800, 600, 1.25), "map").await else {
        return;
    };
    stage.tell("open second 200 120 map").await;
    let both = |frame: &Frame| at(frame, 400, 300).0 == 2 && at(frame, 0, 0) == (1, 0, 0);
    stage.picture("both windows", both).await;
    for _ in 0..3 {
        stage.settle().await;
        stage.drain();
        stage.session().lose_graphics(false);
        // The windows are asked to draw again; these do not, and are there all the same.
        stage.hears("main configured").await;
        let frame = stage.picture("a picture", |_| true).await;
        assert!(both(&frame) && sharp(&frame));
    }
    // And new pictures come as before.
    stage.tell("paint second 00ff00").await;
    let green = |frame: &Frame| colour(frame, 400, 300) == 0x00ff00;
    stage.picture("a new one", green).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hidden_tab_is_kept_however_often_its_graphics_are_rebuilt() {
    let Some((mut stage, _)) = Stage::with_main(size(640, 480, 1.), "0000ff").await else {
        return;
    };
    stage.session().set_visible(false);
    // As each time the computer has slept. No picture follows that would say all is well.
    for _ in 0..15 {
        stage.settle().await;
        stage.session().lose_graphics(false);
        stage.hears("main configured").await;
    }
    stage.settle().await;
    assert_eq!(stage.count("main asked to close"), 0);
    stage.drain();
    stage.session().set_visible(true);
    let blue = |frame: &Frame| colour(frame, 320, 240) == 0x0000ff;
    stage.picture("the window again", blue).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn one_that_cannot_be_rebuilt_asks_the_program_to_close_and_ends_as_stopped() {
    let Some((mut stage, _)) = Stage::with_main(size(640, 480, 1.), "0000ff").await else {
        return;
    };
    let helper = stage.helper();
    stage.session().lose_graphics(true);
    // At once: a picture that stands still helps nobody.
    assert_eq!(gone(&mut stage).await, Ended::Stopped);
    stage.hears("main asked to close").await;
    // The program takes its time to save, and the user cannot see what a click would do. It is
    // not asked again when Teams lets go.
    stage.click(5., 5.);
    stage.session().ask_to_close();
    stage.settle().await;
    stage.session = None;
    tokio::time::sleep(Duration::from_millis(300)).await;
    stage.settle().await;
    assert_eq!(stage.count("main asked to close"), 1);
    assert_eq!(stage.count("main button"), 0);
    assert!(support::parent(helper).is_some(), "it waits");
    stage.tell("exit 0").await;
    ended(helper).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_that_fails_says_why() {
    let config = |helper, path: &str| Config {
        helper,
        program: Program {
            path: path.into(),
            args: Vec::new(),
            env: std::env::vars_os().collect(),
        },
        size: size(640, 480, 1.),
    };
    let start = async |config| Session::start(config).await.err().expect("it cannot start");
    let nothing = "/nonexistent/program";
    match start(config(helper(), nothing)).await {
        StartError::NoGraphics => println!("SKIPPED: there is no EGL device on this machine"),
        error => assert_eq!(error, StartError::Program(std::io::ErrorKind::NotFound)),
    }
    let error = start(config(Helper::At(nothing.into()), "/bin/true")).await;
    assert_eq!(error, StartError::Helper(std::io::ErrorKind::NotFound));
    // One that ends without an answer.
    let error = start(config(Helper::At("/bin/true".into()), "/bin/true")).await;
    assert!(matches!(error, StartError::Helper(_)), "{error}");
}

fn key(name: &str, down: bool, modifiers: Modifiers) -> Input {
    Input::Key {
        name: name.into(),
        modifiers,
        down,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn typed_text_arrives_once_and_in_order() {
    let Some((mut stage, _)) = Stage::with_main(size(640, 480, 1.), "0000ff").await else {
        return;
    };
    focused(&stage);
    stage.hears("main has the keyboard").await;
    let none = Modifiers::default();
    let ctrl = Modifiers { ctrl: true, ..none };
    for input in [
        key("a", true, none),
        Input::Text("a".into()),
        key("a", false, none),
        // Not on any keyboard, one of them in no keymap yet.
        Input::Text("é👍".into()),
        key("n", true, ctrl),
        key("n", false, ctrl),
        Input::Modifiers(none),
        key("Enter", true, none),
        key("Enter", false, none),
    ] {
        stage.send(input);
    }
    stage.hears("main key 28 up").await;
    let downs: Vec<String> = stage
        .past()
        .filter(|line| line.contains(" key ") && line.contains(" down "))
        .map(|line| line.rsplit(' ').next().unwrap().to_owned())
        .collect();
    // Control, and with it N: a control character.
    assert_eq!(
        downs,
        ["\"a\"", "\"é\"", "\"👍\"", "\"\"", "\"\\u{e}\"", "\"\\r\""]
    );
    stage.settle().await;
    assert!(stage.said("repeats 0"), "Teams repeats, not the program");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_program_keeps_its_display_while_the_mouse_moves() {
    let Some((mut stage, _)) = Stage::with_main(size(640, 480, 1.), "0000ff").await else {
        return;
    };
    stage.tell("sleep 4000").await;
    // One by one, as they come from a mouse.
    for step in 0..2000 {
        stage.point((step % 600) as f32, 10.);
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    stage.point(601., 20.);
    // All of it arrives, although the program says nothing in between that would wake the desktop.
    stage
        .hears_that("the last place", |line| line.ends_with(" 601 20"))
        .await;
    stage.settle().await;
    stage.click(5., 5.);
    stage.hears("main button 0x110 down 5 5").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_text_arrives_whole_also_in_a_busy_program() {
    let Some((mut stage, _)) = Stage::with_main(size(640, 480, 1.), "0000ff").await else {
        return;
    };
    focused(&stage);
    stage.hears("main has the keyboard").await;
    let text: String = "Grüße, Ann! ".chars().cycle().take(20_000).collect();
    stage.tell("sleep 2000").await;
    stage.send(Input::Text(text.clone()));
    let mut typed = String::new();
    while typed.chars().count() < 20_000 {
        let line = stage
            .hears_that("a key", |line| line.contains(" down "))
            .await;
        typed.push_str(line.split('"').nth(1).unwrap());
    }
    assert!(typed == text);
}

#[tokio::test(flavor = "multi_thread")]
async fn losing_the_focus_lets_everything_go() {
    let Some((mut stage, _)) = Stage::with_main(size(640, 480, 1.), "0000ff").await else {
        return;
    };
    let shift = Modifiers {
        shift: true,
        ..Modifiers::default()
    };
    focused(&stage);
    stage.send(key("ArrowLeft", true, shift));
    stage.button(20., 30., true);
    stage.hears("main button 0x110 down 20 30").await;
    stage.send(Input::FocusLost);
    stage.hears("main lost the keyboard").await;
    let past: Vec<String> = stage.past().map(str::to_owned).collect();
    let place = |what: &str| past.iter().position(|line| line.starts_with(what));
    let lost = place("main lost the keyboard");
    for up in ["main key 105 up", "main key 42 up", "main button 0x110 up"] {
        assert!(place(up).is_some() && place(up) < lost, "{up}: {past:#?}");
    }
    // It gets the keyboard back with nothing held.
    focused(&stage);
    stage.hears("main has the keyboard 0").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_keyboard_goes_to_the_window_used_last() {
    let Some((mut stage, _)) = Stage::with_main(size(800, 600, 1.), "map").await else {
        return;
    };
    // A click into a page that has no focus yet comes before the focus does.
    stage.click(5., 5.);
    focused(&stage);
    stage.hears("main has the keyboard").await;
    stage
        .hears_that("it is shown as active", |line| {
            line == "main configured 800 600 activated fullscreen"
        })
        .await;
    // A new window gets it.
    stage.tell("open second 300 200 map").await;
    stage.hears("main lost the keyboard").await;
    stage.hears("second has the keyboard").await;
    stage.tell("open third 100 100 map").await;
    stage.hears("third has the keyboard").await;
    // A click brings a window to the front and gives it the keyboard.
    stage.click(255., 205.);
    stage.hears("second has the keyboard").await;
    let in_front = |frame: &Frame| at(frame, 400, 300).0 == 2;
    stage.picture("it in front", in_front).await;
    // The main window gets it too, but stays behind.
    stage.click(5., 5.);
    stage.hears("main has the keyboard").await;
    stage.tell("paint main map").await;
    let frame = stage.picture("the same order", |_| true).await;
    assert!(in_front(&frame));
    // Coming back to the tab is coming back to that window.
    stage.send(Input::FocusLost);
    stage.hears("main lost the keyboard").await;
    focused(&stage);
    stage.hears("main has the keyboard").await;
    // When one closes, the one below gets it.
    stage.click(255., 205.);
    stage.hears("second has the keyboard").await;
    stage.tell("destroy second").await;
    stage.hears("third has the keyboard").await;
    stage.tell("destroy third").await;
    stage.hears("main has the keyboard").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn when_the_main_window_closes_the_oldest_other_one_takes_its_place() {
    let Some((mut stage, _)) = Stage::with_main(size(640, 480, 1.), "map").await else {
        return;
    };
    stage.tell("open second 300 200 map").await;
    stage.hears("second configured").await;
    stage.tell("open third 200 100 map").await;
    stage
        .picture("both", |frame| at(frame, 320, 240).0 == 3)
        .await;
    stage.tell("destroy main").await;
    stage.hears("second configured 640 480 fullscreen").await;
    let frame = stage
        .picture("it everywhere", |frame| at(frame, 0, 0) == (2, 0, 0))
        .await;
    assert_eq!(at(&frame, 639, 479), (2, 639, 479));
    assert_eq!(at(&frame, 320, 240).0, 3, "the other one stays in front");
    stage.settle().await;
    assert!(stage.said("second decorated ServerSide"));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_oldest_one_takes_the_place_also_from_behind_the_others() {
    let Some((mut stage, _)) = Stage::with_main(size(640, 480, 1.), "map").await else {
        return;
    };
    stage.tell("open second 300 200 map").await;
    stage.hears("second configured").await;
    stage.tell("open third 200 100 map").await;
    stage
        .picture("third in front", |frame| at(frame, 320, 240).0 == 3)
        .await;
    // Where only the second one is.
    stage.click(180., 150.);
    stage
        .picture("second in front", |frame| at(frame, 320, 240).0 == 2)
        .await;
    stage.tell("destroy main").await;
    stage.hears("second configured 640 480 fullscreen").await;
    let frame = stage
        .picture("it everywhere", |frame| at(frame, 0, 0) == (2, 0, 0))
        .await;
    assert_eq!(at(&frame, 639, 479), (2, 639, 479));
    assert_eq!(at(&frame, 320, 240).0, 3, "the other one floats in front");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_drag_goes_on_outside_the_tab() {
    let Some((mut stage, _)) = Stage::with_main(size(640, 480, 1.), "0000ff").await else {
        return;
    };
    stage.button(10., 10., true);
    stage.point(-50., -20.5);
    stage.hears("main moved -50 -20.5").await;
    stage.button(-50., -20.5, false);
    stage.send(Input::Leave);
    stage.hears("main left").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_window_under_a_resting_pointer_is_found_again() {
    let Some((mut stage, _)) = Stage::with_main(size(800, 600, 1.), "map").await else {
        return;
    };
    stage.point(400., 300.);
    stage.hears("main entered 400 300").await;
    stage.tell("open second 300 200 map").await;
    stage.hears("second entered 150 100").await;
    stage.session().resize(size(700, 500, 1.));
    stage.hears("second moved 200 150").await;
    stage.tell("destroy second").await;
    stage.hears("main entered 400 300").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wheel_turns_in_steps_and_a_touchpad_does_not() {
    let Some((mut stage, _)) = Stage::with_main(size(640, 480, 1.), "0000ff").await else {
        return;
    };
    let scroll = |stage: &Stage, dx: f32, dy: f32| {
        stage.send(Input::Scroll {
            x: 9.,
            y: 9.,
            dx,
            dy,
            modifiers: Modifiers::default(),
        });
    };
    // One notch of a wheel, and two to the left.
    scroll(&stage, 0., 60.);
    let line = stage.hears("main scrolled").await;
    assert_eq!(line, "main scrolled 0 60 steps 0 1 Some(Wheel)");
    scroll(&stage, -120., 0.);
    let line = stage.hears("main scrolled").await;
    assert_eq!(line, "main scrolled -120 0 steps -2 0 Some(Wheel)");
    // A program takes the steps or the distance, never both: ten small moves are no step more.
    for _ in 0..20 {
        scroll(&stage, 0., 7.5);
        let line = stage.hears("main scrolled").await;
        assert_eq!(line, "main scrolled 0 7.5 steps 0 0 Some(Continuous)");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_menu_stays_inside_the_tab_and_goes_with_a_click_elsewhere() {
    let Some((mut stage, _)) = Stage::with_main(size(640, 480, 1.25), "map").await else {
        return;
    };
    focused(&stage);
    stage.button(500., 370., true);
    stage.hears("main button 0x110 down 500 370").await;
    stage.button(500., 370., false);
    // 512 by 384 logical pixels: it would hang over the right and the bottom edge.
    stage.tell("popup menu main 500 370 100 80 map").await;
    stage.hears("menu has the keyboard").await;
    stage.hears("menu placed 412 304 100 80").await;
    let open = |frame: &Frame| at(frame, 515, 380) == (2, 0, 0);
    let frame = stage.picture("the menu", open).await;
    assert!(sharp(&frame));
    stage.click(420., 310.);
    stage.hears("menu button 0x110 down 8 6").await;
    // Outside the program's windows nothing is left to click on, so into the main window.
    stage.click(10., 10.);
    stage.hears("main button 0x110 down 10 10").await;

    // Losing the focus closes a menu.
    stage.send(Input::FocusLost);
    stage.hears("menu dismissed").await;
    let closed = |frame: &Frame| at(frame, 515, 380).0 == 1;
    stage.picture("no menu", closed).await;
    focused(&stage);
    stage.hears("main has the keyboard").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_pointer_has_the_shape_the_program_wants() {
    let Some((mut stage, _)) = Stage::with_main(size(640, 480, 1.), "0000ff").await else {
        return;
    };
    stage.point(5., 5.);
    stage.hears("main entered").await;
    for (told, expected) in [
        ("text", Cursor::Text),
        ("ew-resize", Cursor::ResizeHorizontal),
        ("none", Cursor::None),
        ("drawn", Cursor::Default),
        ("pointer", Cursor::Pointer),
    ] {
        // The second time says nothing new.
        stage.tell(&format!("cursor {told}")).await;
        stage.tell(&format!("cursor {told}")).await;
        let shape = loop {
            if let Event::Cursor(shape) = stage.event("a shape").await {
                break shape;
            }
        };
        assert_eq!(shape, expected, "{told}");
    }
    stage.send(Input::Leave);
    let shape = loop {
        if let Event::Cursor(shape) = stage.event("a shape").await {
            break shape;
        }
    };
    assert_eq!(shape, Cursor::Default);
}

#[tokio::test(flavor = "multi_thread")]
async fn attention_is_passed_on_unless_a_window_has_just_opened() {
    let Some((mut stage, _)) = Stage::with_main(size(640, 480, 1.), "0000ff").await else {
        return;
    };
    stage.tell("open reminder 200 100 00ff00").await;
    stage.tell("attention main").await;
    stage.hears("asked for attention").await;
    stage.settle().await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let events = stage.drain();
    assert!(
        !events.contains(&Event::Attention),
        "the window says it already"
    );
    stage.tell("attention main").await;
    while stage.event("attention").await != Event::Attention {}
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_the_program_opens_goes_to_teams() {
    let Some((mut stage, _)) = Stage::with_main(size(640, 480, 1.), "0000ff").await else {
        return;
    };
    let address = format!("https://example.org/{}?a=b&c='d'", "long".repeat(2000));
    stage.tell(&format!("browse {address}")).await;
    let opened = loop {
        if let Event::OpenUrl(opened) = stage.event("the page").await {
            break opened;
        }
    };
    assert_eq!(opened, address);
    stage.hears("browsed true").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn every_question_when_a_picture_was_shown_is_answered() {
    let Some((mut stage, _)) = Stage::with_main(size(640, 480, 1.), "changing").await else {
        return;
    };
    stage.tell("feedback main").await;
    assert_eq!(
        stage.hears("main answered").await,
        "main answered presented"
    );
    // Two at once: the first one was never seen.
    stage.session().set_visible(false);
    stage.point(5., 5.);
    stage.hears("main entered").await;
    stage.tell("feedback main").await;
    stage.settle().await;
    stage.tell("feedback main").await;
    for _ in 0..2 {
        assert_eq!(
            stage.hears("main answered").await,
            "main answered discarded"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fence_that_never_comes_holds_up_nobody_else() {
    let Some((mut stage, _)) = Stage::with_main(size(640, 480, 1.), "ff0000").await else {
        return;
    };
    stage.tell("open second 300 200 00ff00").await;
    let green = |frame: &Frame| colour(frame, 320, 240) == 0x00ff00;
    stage.picture("both", green).await;
    stage.tell("fence main").await;
    if stage.hears("main fence").await == "main fence impossible" {
        println!("SKIPPED: no explicit sync on this machine");
        return;
    }
    // The other window goes on, the pointer and the size too.
    for paint in ["0000ff", "00ff00", "ffffff"] {
        stage.tell(&format!("paint second {paint}")).await;
        let expected = u32::from_str_radix(paint, 16).unwrap();
        let next = |frame: &Frame| colour(frame, 320, 240) == expected;
        let frame = stage.picture("the other window", next).await;
        assert_eq!(
            colour(&frame, 5, 5),
            0xff0000,
            "what is not finished is not shown"
        );
    }
    stage.point(5., 5.);
    stage.hears("main entered 5 5").await;
    stage.tell("signal").await;
    let blue = |frame: &Frame| colour(frame, 5, 5) == 0x0000ff;
    stage.picture("the finished one", blue).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn who_listens_slowly_misses_pictures_and_nothing_else() {
    let Some((mut stage, _)) = Stage::with_main(size(640, 480, 1.), "changing").await else {
        return;
    };
    stage.tell("busy main on").await;
    let pages: Vec<String> = (0..5).map(|n| format!("https://example.org/{n}")).collect();
    for page in &pages {
        stage.tell(&format!("browse {page}")).await;
        stage.hears("browsed true").await;
    }
    // Nobody has taken anything yet, and the program goes on drawing.
    for _ in 0..10 {
        stage.hears("main turn").await;
    }
    let (mut opened, mut pictures) = (Vec::new(), 0);
    while opened.len() < pages.len() {
        match stage.event("the pages").await {
            Event::OpenUrl(page) => opened.push(page),
            Event::Frame(_) => pictures += 1,
            _ => {}
        }
    }
    assert_eq!(opened, pages);
    assert!(pictures <= 2, "{pictures} old pictures were kept");
    stage.picture("and pictures again", |_| true).await;
    stage.tell("exit 0").await;
    assert_eq!(gone(&mut stage).await, Ended::Closed);
}

#[tokio::test(flavor = "multi_thread")]
async fn letting_go_of_the_session_asks_the_program_to_close_and_waits_for_it() {
    let Some((mut stage, _)) = Stage::with_main(size(640, 480, 1.), "0000ff").await else {
        return;
    };
    let (helper, program) = (stage.helper(), stage.session().program_pid());
    let folder = stage.display.parent().expect("a folder").to_owned();
    stage.session().ask_to_close();
    stage.hears("main asked to close").await;
    // One quit is one request: a second one would make some programs leave without saving.
    stage.session().ask_to_close();
    stage.session = None;
    while let Some(event) = stage.events.recv().await {
        assert!(
            matches!(event, Event::Frame(_)),
            "nobody listens: {event:?}"
        );
    }
    stage.settle().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    stage.settle().await;
    assert_eq!(stage.count("main asked to close"), 1);
    assert_eq!(
        support::parent(program),
        Some(helper),
        "both are still there"
    );
    stage.tell("exit 0").await;
    ended(helper).await;
    vanished(&folder).await;
}
