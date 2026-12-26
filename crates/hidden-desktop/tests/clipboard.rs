//! Clipboards and dropped files between Teams and a program on a hidden desktop. The clipboard
//! here is that of the hidden desktop: nothing touches the one of the user.
#![cfg(target_os = "linux")]

// Public, because this file does not use all of it.
pub mod support;

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use support::clipboard::letters;
use support::{Stage, colour, size};
use surface::{Clip, Event, Input, Secret};

const ALL_TYPES: &str = "clipboard: text/plain;charset=utf-8 UTF8_STRING text/plain STRING TEXT \
                         text/html image/png";
const TEXT_TYPES: &str = "clipboard: text/plain;charset=utf-8 UTF8_STRING text/plain STRING TEXT";

/// Not a test of its own but the program the hidden desktop runs, see `support::puppet`.
#[test]
fn puppet() {
    if let Some(strings) = std::env::var_os(support::puppet::STRINGS) {
        support::puppet::run(strings.as_ref());
    }
}

/// A main window that has the keyboard.
async fn focused() -> Option<Stage> {
    let (mut stage, _) = Stage::with_main(size(640, 480, 1.), "0000ff").await?;
    stage.send(Input::Focused);
    stage.hears("main has the keyboard").await;
    Some(stage)
}

fn text(text: &str) -> Clip {
    Clip {
        text: Some(text.into()),
        ..Clip::default()
    }
}

/// The next thing the program copied, as Teams hears of it.
async fn copied(stage: &mut Stage) -> Event {
    loop {
        let event = stage.event("a copy").await;
        if matches!(event, Event::Copied(_) | Event::Copy(_)) {
            return event;
        }
    }
}

/// Compared without printing: the content of these is long.
async fn hears_of(stage: &mut Stage, clip: Clip) {
    let event = copied(stage).await;
    let same = event == Event::Copied(clip.clone());
    assert!(same, "{event:?} instead of {clip:?}");
}

async fn pastes(stage: &mut Stage, kind: &str, expected: &str) {
    stage.tell(&format!("paste {kind}")).await;
    let line = stage.hears("pasted ").await;
    assert_eq!(line, format!("pasted {kind} {expected}"));
}

#[tokio::test(flavor = "multi_thread")]
async fn text_html_and_png_are_offered_and_pasted() {
    let Some(mut stage) = focused().await else {
        return;
    };
    // More than a pipe holds, and less than fits into one message.
    stage.send(Input::Clipboard(Clip {
        text: Some("Grüße 👋".into()),
        html: Some("<b>Grüße</b>".into()),
        png: Some(letters(3_000_000)),
    }));
    assert_eq!(stage.hears("clipboard: ").await, ALL_TYPES);
    for kind in [
        "text/plain;charset=utf-8",
        "UTF8_STRING",
        "text/plain",
        "STRING",
        "TEXT",
    ] {
        pastes(&mut stage, kind, "\"Grüße 👋\"").await;
    }
    pastes(&mut stage, "text/html", "\"<b>Grüße</b>\"").await;
    pastes(&mut stage, "image/png", "*3000000").await;
    // And without the window.
    stage.tell("control-types").await;
    let types = "control: STRING TEXT UTF8_STRING image/png text/html text/plain \
                 text/plain;charset=utf-8";
    assert_eq!(stage.hears("control: ").await, types);
    stage.tell("control-paste image/png").await;
    let line = stage.hears("control pasted").await;
    assert_eq!(line, "control pasted image/png *3000000");
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_not_there_is_not_offered() {
    let Some(mut stage) = focused().await else {
        return;
    };
    stage.send(Input::Clipboard(text("only text")));
    assert_eq!(stage.hears("clipboard: ").await, TEXT_TYPES);
    // Who asks for it all the same gets nothing.
    pastes(&mut stage, "image/png", "\"\"").await;
    pastes(&mut stage, "text/plain", "\"only text\"").await;
    // What is too large is left out, not cut.
    stage.send(Input::Clipboard(Clip {
        text: Some("beside it".into()),
        html: Some("x".repeat(8 * 1024 * 1024 + 1)),
        png: Some(letters(32 * 1024 * 1024 + 1)),
    }));
    assert_eq!(stage.hears("clipboard: ").await, TEXT_TYPES);
    pastes(&mut stage, "text/plain", "\"beside it\"").await;
    stage.send(Input::Clipboard(Clip {
        png: Some(b"a picture".into()),
        ..Clip::default()
    }));
    assert_eq!(stage.hears("clipboard: ").await, "clipboard: image/png");
    // Nothing at all takes the offer away.
    stage.send(Input::Clipboard(Clip::default()));
    assert_eq!(stage.hears("clipboard: ").await, "clipboard: nothing");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_through_the_window_and_through_data_control_both_arrive() {
    let Some(mut stage) = focused().await else {
        return;
    };
    // What Teams hands over is no copy: it never comes back.
    stage.send(Input::Clipboard(text("from Teams")));
    stage.hears("clipboard: text").await;
    let first = "copy text/plain;charset=utf-8=window text/html=<b>window</b> \
                 image/png=*3000000 application/x-own=!";
    let whole = Clip {
        text: Some("window".into()),
        html: Some("<b>window</b>".into()),
        png: Some(letters(3_000_000)),
    };
    // The same once more is a copy once more.
    for _ in 0..2 {
        stage.tell(first).await;
        hears_of(&mut stage, whole.clone()).await;
    }
    stage
        .tell("control-copy text/plain=control text/html;charset=utf-8=<i>control</i>")
        .await;
    let expected = Clip {
        text: Some("control".into()),
        html: Some("<i>control</i>".into()),
        png: None,
    };
    hears_of(&mut stage, expected).await;
    stage.tell("control-copy image/png=*3000000").await;
    let expected = Clip {
        png: Some(letters(3_000_000)),
        ..Clip::default()
    };
    hears_of(&mut stage, expected).await;
    // The window pastes what came through data-control.
    stage
        .hears_that("the picture", |line| line == "clipboard: image/png")
        .await;
    pastes(&mut stage, "image/png", "*3000000").await;
    // What Teams has now is newer than what the program copied.
    stage.send(Input::Clipboard(text("newer")));
    stage
        .hears("clipboard: text/plain;charset=utf-8 UTF8")
        .await;
    pastes(&mut stage, "text/plain", "\"newer\"").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_clipboard_is_forgotten_with_the_focus() {
    let Some(mut stage) = focused().await else {
        return;
    };
    for hidden in [false, true] {
        stage.send(Input::Clipboard(text("from Teams")));
        stage.hears("clipboard: text").await;
        if hidden {
            stage.session().set_visible(false);
        } else {
            stage.send(Input::FocusLost);
        }
        assert_eq!(stage.hears("clipboard: ").await, "clipboard: nothing");
        stage.hears("main lost the keyboard").await;
        stage.tell("control-types").await;
        assert_eq!(stage.hears("control: ").await, "control: nothing");
        // Not even over the offer the program still knows.
        stage.tell("paste-old text/plain").await;
        assert_eq!(stage.hears("pasted ").await, "pasted text/plain \"\"");
        // It may have been on its way when the keyboard went.
        stage.send(Input::Clipboard(text("too late")));
        stage.session().set_visible(true);
        stage.send(Input::Focused);
        assert_eq!(stage.hears("clipboard: ").await, "clipboard: nothing");
        stage.hears("main has the keyboard").await;
    }
    // What the program copied itself is its own.
    stage.tell("copy text/plain=own").await;
    hears_of(&mut stage, text("own")).await;
    stage.send(Input::Clipboard(Clip::default()));
    stage.send(Input::FocusLost);
    stage.hears("main lost the keyboard").await;
    stage.tell("control-paste text/plain").await;
    let line = stage.hears("control pasted").await;
    assert_eq!(line, "control pasted text/plain \"own\"");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_just_before_the_tab_is_left_still_arrives() {
    let Some(mut stage) = focused().await else {
        return;
    };
    // The program answers the key when the keyboard has gone already.
    stage.send(Input::FocusLost);
    stage.hears("main lost the keyboard").await;
    stage.tell("control-copy text/plain=quick").await;
    hears_of(&mut stage, text("quick")).await;
    // Also when the tab is not shown any more.
    stage.send(Input::Focused);
    stage.hears("main has the keyboard").await;
    stage.session().set_visible(false);
    stage.hears("main lost the keyboard").await;
    stage.tell("control-copy text/plain=hidden").await;
    hears_of(&mut stage, text("hidden")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_nobody_made_stays_inside() {
    let Some((mut stage, _)) = Stage::with_main(size(640, 480, 1.), "0000ff").await else {
        return;
    };
    // The tab has never had the keyboard.
    stage.tell("control-copy text/plain=before").await;
    stage.settle().await;
    stage.send(Input::Focused);
    stage.hears("main has the keyboard").await;
    stage.send(Input::FocusLost);
    // It does not get it back by losing it twice.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    stage.send(Input::FocusLost);
    tokio::time::sleep(Duration::from_millis(1000)).await;
    stage.tell("control-copy text/plain=background").await;
    stage.settle().await;
    // Inside it is a copy like any other.
    stage.tell("control-paste text/plain").await;
    let line = stage.hears("control pasted").await;
    assert_eq!(line, "control pasted text/plain \"background\"");
    stage.send(Input::Focused);
    stage.hears("main has the keyboard").await;
    pastes(&mut stage, "text/plain", "\"background\"").await;
    // And it is not told later: the next that arrives is the next that is made.
    stage.tell("copy text/plain=own").await;
    hears_of(&mut stage, text("own")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paste_nobody_reads_blocks_nothing() {
    let Some(mut stage) = focused().await else {
        return;
    };
    stage.send(Input::Clipboard(Clip {
        text: Some("text".into()),
        html: None,
        png: Some(letters(8_000_000)),
    }));
    stage.hears("clipboard: text").await;
    for _ in 0..3 {
        stage.tell("hold image/png").await;
    }
    pastes(&mut stage, "text/plain", "\"text\"").await;
    pastes(&mut stage, "image/png", "*8000000").await;
    stage.send(Input::Text("a".into()));
    stage.hears("main key 30 down \"a\"").await;
    stage.tell("paint main 00ff00").await;
    let green = |frame: &surface::Frame| colour(frame, 5, 5) == 0x00ff00;
    stage.picture("the program goes on", green).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_overtaken_by_another_never_arrives() {
    let Some(mut stage) = focused().await else {
        return;
    };
    stage.tell("copy text/plain=!").await;
    stage.tell("copy text/plain=second").await;
    hears_of(&mut stage, text("second")).await;
    // Overtaken while it is being read.
    stage.tell("copy text/plain=slow text/html=!").await;
    stage.hears("clipboard: text/plain text/html").await;
    stage.settle().await;
    stage.tell("copy text/plain=third").await;
    hears_of(&mut stage, text("third")).await;
    // By Teams, and by the program that takes it back.
    stage.tell("copy text/plain=slow text/html=!").await;
    stage.settle().await;
    stage.send(Input::Clipboard(text("from Teams")));
    stage.hears("clipboard: text/plain;charset=utf-8").await;
    stage.tell("copy text/plain=slow text/html=!").await;
    stage.settle().await;
    stage.tell("uncopy").await;
    stage.settle().await;
    // Longer than a slow one is waited for.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    stage.tell("copy text/plain=last").await;
    hears_of(&mut stage, text("last")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_source_that_never_answers_loses_only_that_part() {
    let Some(mut stage) = focused().await else {
        return;
    };
    let asked = Instant::now();
    stage.tell("copy text/plain=there text/html=!").await;
    hears_of(&mut stage, text("there")).await;
    let waited = asked.elapsed();
    assert!(waited >= Duration::from_millis(1900), "{waited:?}");
    // One that says more than anybody can want.
    stage
        .tell("copy text/plain=there text/html=*8388609 image/png=*33554433")
        .await;
    hears_of(&mut stage, text("there")).await;
    stage.tell("copy text/plain=*8388608 text/html=").await;
    hears_of(
        &mut stage,
        text(std::str::from_utf8(&letters(8_388_608)).unwrap()),
    )
    .await;
    // Nothing of these is anything, and the desktop goes on.
    stage.tell("copy text/plain=!").await;
    stage.settle().await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    stage.tell("copy application/x-own=there").await;
    stage.settle().await;
    stage.tell("copy text/plain=last").await;
    hears_of(&mut stage, text("last")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_password_is_copied_as_one() {
    let Some(mut stage) = focused().await else {
        return;
    };
    let hint = "x-kde-passwordManagerHint";
    stage
        .tell(&format!("copy text/plain=hunter2 {hint}=secret"))
        .await;
    let event = copied(&mut stage).await;
    assert!(event == Event::Copy(Secret::new("hunter2".into())));
    // It cannot say that it is none, so it may be one.
    stage
        .tell(&format!("copy text/plain=hunter3 {hint}=!"))
        .await;
    let event = copied(&mut stage).await;
    assert!(event == Event::Copy(Secret::new("hunter3".into())));
    // A picture has no way to be secret.
    stage
        .tell(&format!("copy image/png=picture {hint}=secret"))
        .await;
    stage.settle().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    stage
        .tell(&format!("copy text/plain=ordinary {hint}=public"))
        .await;
    hears_of(&mut stage, text("ordinary")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn marked_text_stays_inside() {
    let Some(mut stage) = focused().await else {
        return;
    };
    stage.tell("mark text/plain=marked").await;
    stage
        .hears_that("the marked text", |line| line == "marked: text/plain")
        .await;
    stage.send(Input::FocusLost);
    stage.hears("main lost the keyboard").await;
    stage.send(Input::Focused);
    stage.hears("marked: text/plain").await;
    stage.tell("paste-marked text/plain").await;
    assert_eq!(stage.hears("pasted ").await, "pasted text/plain \"marked\"");
    // The next thing Teams hears of is a copy.
    stage.tell("copy text/plain=copied").await;
    hears_of(&mut stage, text("copied")).await;
}

fn drop_at(stage: &Stage, x: f32, y: f32, paths: Vec<PathBuf>) {
    stage.send(Input::Drop { x, y, paths });
}

#[tokio::test(flavor = "multi_thread")]
async fn dropped_files_arrive_as_uri_list() {
    let Some((mut stage, _)) = Stage::with_main(size(1000, 750, 1.25), "0000ff").await else {
        return;
    };
    stage.tell("open second 300 200 00ff00").await;
    let green = |frame: &surface::Frame| colour(frame, 500, 375) == 0x00ff00;
    stage.picture("both", green).await;
    stage.point(5., 5.);
    stage.hears("main entered 5 5").await;
    // The window that is there gets them: this one begins at pixel 312,250.
    drop_at(
        &stage,
        260.,
        220.,
        vec![
            "/home/x/a report (1).pdf".into(),
            "/home/x/Grüße #1 50%.txt".into(),
            OsString::from_vec(b"/home/x/odd\xff\nname".to_vec()).into(),
        ],
    );
    let list = [
        "file:///home/x/a%20report%20%281%29.pdf\r\n",
        "file:///home/x/Gr%C3%BC%C3%9Fe%20%231%2050%25.txt\r\n",
        "file:///home/x/odd%FF%0Aname\r\n",
    ];
    assert_eq!(
        stage.hears("second dragged").await,
        "second dragged 10.3984375 20 text/uri-list"
    );
    let dropped = stage.hears("dropped ").await;
    assert_eq!(dropped, format!("dropped {:?}", list.concat()));
    // The pointer is where it was.
    stage.hears("main entered 5 5").await;
    stage.click(6., 6.);
    stage.hears("main button 0x110 down 6 6").await;
    // Two at once, and without a pointer in the tab.
    stage.send(Input::Leave);
    stage.hears("main left").await;
    drop_at(&stage, 10., 10., vec!["/first".into()]);
    drop_at(&stage, 10., 10., vec!["/second".into()]);
    for name in ["first", "second"] {
        stage.hears("main dragged 10 10").await;
        let line = stage.hears("dropped ").await;
        assert_eq!(line, format!("dropped \"file:///{name}\\r\\n\""));
    }
    stage.settle().await;
    let last = stage
        .past()
        .filter(|line| line.starts_with("main ") && !line.starts_with("main dragged"))
        .last();
    assert_eq!(last, Some("main left"));
}

#[tokio::test(flavor = "multi_thread")]
async fn files_nobody_takes_are_not_dropped() {
    let Some(mut stage) = focused().await else {
        return;
    };
    stage.point(5., 5.);
    stage.hears("main entered 5 5").await;
    for answer in ["no", "silent"] {
        stage.tell(&format!("drops {answer}")).await;
        stage.settle().await;
        let asked = Instant::now();
        drop_at(&stage, 10., 10., vec!["/a".into()]);
        stage.hears("main dragged 10 10").await;
        // Nothing waits for the answer.
        stage.send(Input::Text("a".into()));
        stage.hears("main key 30 down").await;
        stage.point(20., 20.);
        stage.hears("drag left").await;
        let waited = asked.elapsed();
        assert!(waited >= Duration::from_millis(1900), "{waited:?}");
        // Where it is by now.
        stage
            .hears_that("the pointer", |line| {
                line == "main entered 20 20" || line == "main moved 20 20"
            })
            .await;
    }
    // A click ends the waiting.
    drop_at(&stage, 10., 10., vec!["/a".into()]);
    stage.hears("main dragged 10 10").await;
    let clicked = Instant::now();
    stage.click(30., 30.);
    stage.hears("drag left").await;
    stage.hears("main button 0x110 down 30 30").await;
    assert!(clicked.elapsed() < Duration::from_millis(1500));
    stage.hears("main button 0x110 up 30 30").await;
    // And no paths: nothing to drag.
    stage.tell("drops yes").await;
    stage.settle().await;
    drop_at(&stage, 10., 10., Vec::new());
    drop_at(&stage, 10., 10., vec!["/b".into()]);
    assert_eq!(stage.hears("dropped ").await, "dropped \"file:///b\\r\\n\"");
    assert_eq!(stage.count("dropped "), 1);
}
