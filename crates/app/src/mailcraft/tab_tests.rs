//! The tab without a hidden desktop and without a MailCraft: a stand-in for each. Nothing here
//! looks at `/proc`, a mailbox or a port, and no thread of the network runtime is used, which must
//! never wake GPUI's test scheduler.

use std::future::ready;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ::surface::{Ended, Event, Frame, Input, Size};
use gpui_kit::{App, Entity, TestAppContext, VisualTestContext, WindowHandle};
use mailcraft_link::lock::Holder;
use mailcraft_link::{
    Capabilities, ControlClient, ControlError, DetectError, Install, KeyMark, Launch as Program,
    Version,
};
use store::Store;
use tokio::sync::{mpsc, oneshot};

use super::engine::{BoxFuture, Engine, Failure, Launch, Running, Started, Support};
use super::service::{MailCraft, Parts, install_with};
use super::tab::{Card, END_AFTER, Moving, View};
use super::world::{Held, World};
use super::{MailCraftPanel, MailCraftSettings, Reach};

const TICK: Duration = Duration::from_millis(1100);

/// What is out there, as a test sets it, and what was done to it.
#[derive(Default)]
pub(crate) struct Out {
    pub holder: Option<Held>,
    pub cannot_look: bool,
    pub looks: usize,
    /// The control channel of the MailCraft that has the mailbox answers.
    pub answers: bool,
    pub refuses_to_quit: bool,
    pub quits: usize,
    /// Starts of MailCraft in a window of its own: the control port and the links.
    pub windows: Vec<(Option<u16>, Vec<String>)>,
    pub handed_over: Vec<String>,
    pub ended: Vec<Held>,
    pub missing: bool,
    pub flatpak: bool,
}

#[derive(Default)]
pub(crate) struct FakeWorld(Mutex<Out>);

impl FakeWorld {
    pub fn set(&self, change: impl FnOnce(&mut Out)) {
        change(&mut self.0.lock().unwrap());
    }

    pub fn see<T>(&self, look: impl FnOnce(&Out) -> T) -> T {
        look(&self.0.lock().unwrap())
    }

    pub fn hold(&self, holder: Option<Held>) {
        self.set(|out| out.holder = holder);
    }
}

impl World for FakeWorld {
    fn detect(&self, _: Option<PathBuf>) -> BoxFuture<Result<Install, DetectError>> {
        let (missing, flatpak) = self.see(|out| (out.missing, out.flatpak));
        Box::pin(ready(match missing {
            true => Err(DetectError::NotFound),
            false => Ok(Install {
                launch: match flatpak {
                    true => Program::Flatpak {
                        app_id: "org.example.App".into(),
                    },
                    false => Program::Native(PathBuf::from("/opt/mc/mailcraft")),
                },
                cli: None,
                version: Version(0, 18, 0),
            }),
        }))
    }

    fn look(&self, _: &Program) -> io::Result<Option<Held>> {
        let mut out = self.0.lock().unwrap();
        out.looks += 1;
        match out.cannot_look {
            true => Err(io::ErrorKind::PermissionDenied.into()),
            false => Ok(out.holder),
        }
    }

    fn end(&self, _: &Program, held: Held) -> io::Result<()> {
        self.set(|out| out.ended.push(held));
        Ok(())
    }

    fn answers(&self, _: ControlClient) -> BoxFuture<bool> {
        Box::pin(ready(self.see(|out| out.answers)))
    }

    fn quit(&self, _: ControlClient) -> BoxFuture<Result<(), ControlError>> {
        self.set(|out| out.quits += 1);
        Box::pin(ready(match self.see(|out| out.refuses_to_quit) {
            true => Err(ControlError::StillOpening),
            false => Ok(()),
        }))
    }

    fn key_mark(&self, _: &ControlClient) -> KeyMark {
        ControlClient::new(1, std::path::Path::new("/nonexistent")).key_mark()
    }

    fn opened(
        &self,
        _: ControlClient,
        _: Arc<KeyMark>,
    ) -> BoxFuture<Option<Result<(), ControlError>>> {
        Box::pin(ready(Some(Ok(()))))
    }

    fn reach(
        &self,
        _: Option<ControlClient>,
        _: Option<Capabilities>,
        _: bool,
        _: bool,
    ) -> BoxFuture<(Reach, Option<u32>)> {
        Box::pin(ready((Reach::NotRunning, None)))
    }

    fn open_window(
        &self,
        _: &Install,
        control_port: Option<u16>,
        links: &[String],
    ) -> io::Result<()> {
        self.set(|out| out.windows.push((control_port, links.to_vec())));
        Ok(())
    }

    fn hand_over(&self, _: &Install, link: &str) -> io::Result<()> {
        self.set(|out| out.handed_over.push(link.to_owned()));
        Ok(())
    }
}

/// A program on the stand-in for the hidden desktop: what it was told, and its way to answer.
pub(crate) struct FakeProgram {
    calls: Mutex<Vec<&'static str>>,
    events: mpsc::Sender<Event>,
}

impl FakeProgram {
    pub fn says(&self, event: Event) {
        self.events.try_send(event).unwrap();
    }

    pub fn close_requests(&self) -> usize {
        let calls = self.calls.lock().unwrap();
        calls.iter().filter(|call| **call == "close").count()
    }

    fn last_visibility(&self) -> Option<&'static str> {
        let calls = self.calls.lock().unwrap();
        calls
            .iter()
            .rfind(|call| matches!(**call, "visible" | "hidden"))
            .copied()
    }
}

struct FakeRunning(Arc<FakeProgram>);

impl FakeRunning {
    fn note(&self, call: &'static str) {
        self.0.calls.lock().unwrap().push(call);
    }
}

impl Running for FakeRunning {
    fn resize(&self, _: Size) {
        self.note("resize");
    }
    fn send(&self, _: Input) {
        self.note("input");
    }
    fn set_visible(&self, visible: bool) {
        self.note(if visible { "visible" } else { "hidden" });
    }
    fn ask_to_close(&self) {
        self.note("close");
    }
    fn program_pid(&self) -> u32 {
        4242
    }
}

#[derive(Default)]
pub(crate) struct FakeEngine {
    pub starts: Mutex<Vec<Launch>>,
    programs: Mutex<Vec<Arc<FakeProgram>>>,
    fail: Mutex<Option<Failure>>,
    /// Holds the next start until the test lets it go.
    gate: Mutex<Option<oneshot::Receiver<()>>>,
}

impl FakeEngine {
    pub fn started(&self) -> usize {
        self.starts.lock().unwrap().len()
    }

    pub fn fail_from_now_on(&self) {
        *self.fail.lock().unwrap() = Some(Failure::Program(io::ErrorKind::PermissionDenied));
    }

    pub fn hold_next_start(&self, gate: oneshot::Receiver<()>) {
        *self.gate.lock().unwrap() = Some(gate);
    }

    pub fn program(&self) -> Arc<FakeProgram> {
        self.programs
            .lock()
            .unwrap()
            .last()
            .expect("a program runs")
            .clone()
    }
}

impl Engine for FakeEngine {
    fn start(&self, launch: Launch, size: Size) -> BoxFuture<Result<Started, Failure>> {
        assert!(size.width > 0 && size.height > 0);
        self.starts.lock().unwrap().push(launch);
        if let Some(failure) = *self.fail.lock().unwrap() {
            return Box::pin(ready(Err(failure)));
        }
        let (events, from_program) = mpsc::channel(8);
        let program = Arc::new(FakeProgram {
            calls: Mutex::default(),
            events,
        });
        self.programs.lock().unwrap().push(program.clone());
        let gate = self.gate.lock().unwrap().take();
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.await.ok();
            }
            Ok((
                Box::new(FakeRunning(program)) as Box<dyn Running>,
                from_program,
            ))
        })
    }
}

pub(crate) fn held(pid: u32, who: Holder) -> Held {
    Held {
        pid,
        started: Some(7),
        who,
    }
}

pub(crate) fn picture() -> Event {
    Event::Frame(Frame {
        width: 1,
        height: 1,
        scale: 1.,
        bgra: vec![0; 4],
    })
}

/// The service with its tab on stand-ins, installed as the app does it.
pub(crate) struct Bed {
    pub world: Arc<FakeWorld>,
    pub engine: Arc<FakeEngine>,
    pub mailcraft: Entity<MailCraft>,
}

fn parts(
    store: Arc<Store>,
    demo: bool,
    several_cards: bool,
    world: &Arc<FakeWorld>,
    engine: &Arc<FakeEngine>,
) -> Parts {
    Parts {
        store,
        demo,
        staging: None,
        sandboxed: false,
        support: Some(Support {
            engine: engine.clone(),
            several_cards,
        }),
        world: world.clone(),
    }
}

impl Bed {
    pub fn new(cx: &mut TestAppContext) -> Bed {
        Bed::with(cx, FakeWorld::default(), false, false)
    }

    /// In place of the service the app installed, before its window is made.
    pub fn install(store: Arc<Store>, change: impl FnOnce(&mut Out), cx: &mut App) -> Bed {
        let (world, engine) = (
            Arc::new(FakeWorld::default()),
            Arc::new(FakeEngine::default()),
        );
        world.set(change);
        let mailcraft = install_with(parts(store, false, false, &world, &engine), cx);
        Bed {
            world,
            engine,
            mailcraft,
        }
    }

    fn with(cx: &mut TestAppContext, world: FakeWorld, demo: bool, several_cards: bool) -> Bed {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::apply(cx);
        });
        let (world, engine) = (Arc::new(world), Arc::new(FakeEngine::default()));
        let store = Arc::new(Store::open_in_memory().unwrap());
        let parts = parts(store, demo, several_cards, &world, &engine);
        let mailcraft = cx.update(|cx| install_with(parts, cx));
        cx.run_until_parked();
        Bed {
            world,
            engine,
            mailcraft,
        }
    }

    /// A window with the tab in it, on screen or not.
    pub fn window(&self, shown: bool, cx: &mut TestAppContext) -> WindowHandle<MailCraftPanel> {
        let window = cx.add_window(|_, cx| MailCraftPanel::new(cx));
        self.show(&window, shown, cx);
        window
    }

    pub fn show(
        &self,
        window: &WindowHandle<MailCraftPanel>,
        shown: bool,
        cx: &mut TestAppContext,
    ) {
        window
            .update(cx, |panel, _, cx| {
                panel.set_shown(shown, cx);
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
    }

    pub fn act(
        &self,
        cx: &mut TestAppContext,
        act: impl FnOnce(&mut MailCraft, &mut gpui_kit::Context<MailCraft>),
    ) {
        self.mailcraft.update(cx, act);
        cx.run_until_parked();
    }

    /// The program says something and the tab hears it.
    pub fn program_says(&self, event: Event, cx: &mut TestAppContext) {
        self.engine.program().says(event);
        cx.run_until_parked();
    }

    fn card(&self, cx: &TestAppContext) -> Option<Card> {
        self.mailcraft
            .read_with(cx, |mailcraft, _| match mailcraft.view() {
                View::Card(card) => Some(card),
                _ => None,
            })
    }

    pub fn shows_page(&self, cx: &TestAppContext) -> bool {
        self.mailcraft
            .read_with(cx, |mailcraft, _| matches!(mailcraft.view(), View::Page(_)))
    }

    fn moving(&self, cx: &TestAppContext) -> Option<Moving> {
        match self.card(cx) {
            Some(Card::AlreadyOpen { moving, .. }) => Some(moving),
            _ => None,
        }
    }

    fn switch(&self, inside: bool, cx: &mut TestAppContext) {
        self.act(cx, |mailcraft, cx| {
            let settings = MailCraftSettings {
                inside,
                ..mailcraft.settings().clone()
            };
            mailcraft.set_settings(settings, cx);
        });
    }

    fn wait(&self, time: Duration, cx: &mut TestAppContext) {
        cx.executor().advance_clock(time);
        cx.run_until_parked();
    }
}

#[gpui_kit::test]
fn a_click_opens_the_tab_and_starts_one_program(cx: &mut TestAppContext) {
    let bed = Bed::new(cx);
    // Nothing starts by itself, also not with a window that does not show the tab.
    let first = bed.window(false, cx);
    assert_eq!(bed.engine.started(), 0);
    bed.act(cx, |mailcraft, cx| mailcraft.start(cx));
    assert!(
        bed.mailcraft
            .update(cx, |mailcraft, _| mailcraft.take_front())
    );
    bed.show(&first, true, cx);
    assert_eq!(bed.engine.started(), 1);
    assert!(bed.shows_page(cx));
    // Another click, a second window and a file to email find the same one.
    bed.act(cx, |mailcraft, cx| mailcraft.start(cx));
    let second = bed.window(true, cx);
    let launched = bed
        .mailcraft
        .update(cx, |mailcraft, cx| mailcraft.launch(cx));
    bed.act(cx, |mailcraft, cx| {
        mailcraft.open_link_inside("mailto:?subject=a".into(), cx)
    });
    bed.show(&second, false, cx);
    bed.show(&first, true, cx);
    assert_eq!(bed.engine.started(), 1);
    assert!(matches!(
        cx.foreground_executor().block_test(launched),
        super::service::Started::WithControl(Ok(()))
    ));
    // Nothing opened outside.
    assert!(bed.world.see(|out| out.windows.is_empty()));
}

#[gpui_kit::test]
fn a_file_to_email_and_a_click_before_the_tab_is_drawn_start_one_program(cx: &mut TestAppContext) {
    let bed = Bed::new(cx);
    let launched = bed.mailcraft.update(cx, |mailcraft, cx| {
        mailcraft.start(cx);
        let launched = mailcraft.launch(cx);
        mailcraft.open_link_inside("mailto:?subject=a".into(), cx);
        launched
    });
    cx.run_until_parked();
    assert_eq!(bed.engine.started(), 0);
    bed.window(true, cx);
    assert_eq!(bed.engine.started(), 1);
    // The link came before the start, so it is one of its arguments and needs no hand-over.
    assert_eq!(
        bed.engine.starts.lock().unwrap()[0].args,
        ["--control", "7991", "mailto:?subject=a"]
    );
    assert!(bed.world.see(|out| out.handed_over.is_empty()));
    assert!(matches!(
        cx.foreground_executor().block_test(launched),
        super::service::Started::WithControl(Ok(()))
    ));
}

/// A link that comes while MailCraft is starting waits until MailCraft can take it.
#[gpui_kit::test]
fn a_link_is_handed_over_once_mailcraft_shows_something(cx: &mut TestAppContext) {
    let bed = Bed::new(cx);
    bed.window(true, cx);
    bed.act(cx, |mailcraft, cx| {
        mailcraft.open_link_inside("mailto:?subject=a".into(), cx)
    });
    assert!(bed.world.see(|out| out.handed_over.is_empty()));
    bed.program_says(picture(), cx);
    assert_eq!(
        bed.world.see(|out| out.handed_over.clone()),
        ["mailto:?subject=a"]
    );
    bed.act(cx, |mailcraft, cx| {
        mailcraft.open_link_inside("mailto:?subject=b".into(), cx)
    });
    assert_eq!(
        bed.world.see(|out| out.handed_over.clone()),
        ["mailto:?subject=a", "mailto:?subject=b"]
    );
    assert_eq!(bed.engine.started(), 1);
    assert!(bed.world.see(|out| out.windows.is_empty()));
}

#[gpui_kit::test]
fn an_open_mailcraft_is_not_started_again(cx: &mut TestAppContext) {
    let bed = Bed::new(cx);
    bed.world.hold(Some(held(10, Holder::MailCraft)));
    bed.window(true, cx);
    assert!(matches!(bed.card(cx), Some(Card::AlreadyOpen { .. })));
    bed.act(cx, |mailcraft, cx| {
        mailcraft.start(cx);
        mailcraft.open_again(cx);
    });
    bed.wait(TICK, cx);
    assert_eq!(bed.engine.started(), 0);
    assert!(bed.world.see(|out| out.windows.is_empty()));
    // A file to email goes on with the one that is open; its link is handed to it.
    let launched = bed
        .mailcraft
        .update(cx, |mailcraft, cx| mailcraft.launch(cx));
    assert!(matches!(
        cx.foreground_executor().block_test(launched),
        super::service::Started::WithoutControl
    ));
    bed.act(cx, |mailcraft, cx| {
        mailcraft.open_link_inside("mailto:?subject=a".into(), cx)
    });
    assert_eq!(
        bed.world.see(|out| out.handed_over.clone()),
        ["mailto:?subject=a"]
    );
    assert_eq!(bed.engine.started(), 0);
}

#[gpui_kit::test]
fn move_it_here_asks_it_to_quit_and_starts_when_the_lock_is_free(cx: &mut TestAppContext) {
    let bed = Bed::new(cx);
    bed.world.set(|out| {
        out.holder = Some(held(10, Holder::MailCraft));
        out.answers = true;
        out.refuses_to_quit = true;
    });
    bed.window(true, cx);
    assert_eq!(bed.moving(cx), Some(Moving::Offered { again: false }));
    // It did not take the request: the button is there again.
    bed.act(cx, MailCraft::move_here);
    assert_eq!(bed.moving(cx), Some(Moving::Offered { again: true }));
    bed.world.set(|out| out.refuses_to_quit = false);
    bed.act(cx, |mailcraft, cx| {
        mailcraft.move_here(cx);
        // A second click changes nothing: one request too many could lose mail.
        mailcraft.move_here(cx);
    });
    assert_eq!(bed.moving(cx), Some(Moving::Asked));
    assert_eq!(bed.world.see(|out| out.quits), 2);
    // However long it takes, it is neither asked again nor ended.
    for _ in 0..5 {
        bed.wait(Duration::from_secs(120), cx);
        bed.act(cx, MailCraft::move_here);
    }
    assert_eq!(bed.moving(cx), Some(Moving::Asked));
    assert_eq!(bed.world.see(|out| (out.quits, out.ended.len())), (2, 0));
    assert_eq!(bed.engine.started(), 0);
    bed.world.hold(None);
    bed.wait(TICK, cx);
    assert_eq!(bed.engine.started(), 1);
    assert!(bed.shows_page(cx));
}

#[gpui_kit::test]
fn without_the_channel_there_is_no_button_and_it_starts_when_closed(cx: &mut TestAppContext) {
    let bed = Bed::new(cx);
    bed.world.hold(Some(held(10, Holder::MailCraft)));
    let window = bed.window(true, cx);
    assert_eq!(bed.moving(cx), Some(Moving::NotOffered));
    bed.act(cx, MailCraft::move_here);
    assert_eq!(bed.world.see(|out| out.quits), 0);
    // Out of sight nothing is looked at and nothing starts.
    bed.show(&window, false, cx);
    let looks = bed.world.see(|out| out.looks);
    bed.world.hold(None);
    bed.wait(Duration::from_secs(10), cx);
    assert_eq!(bed.world.see(|out| out.looks), looks);
    assert_eq!(bed.engine.started(), 0);
    bed.show(&window, true, cx);
    assert_eq!(bed.engine.started(), 1);
}

#[gpui_kit::test]
fn one_of_ours_is_waited_for_and_can_be_ended_after_two_minutes(cx: &mut TestAppContext) {
    let bed = Bed::new(cx);
    let ours = held(10, Holder::Ours);
    bed.world.hold(Some(ours));
    bed.window(true, cx);
    let offered = |bed: &Bed, cx: &mut TestAppContext| {
        let now = cx.executor().now();
        bed.card(cx).is_some_and(|card| card.end_offered(now))
    };
    assert!(matches!(bed.card(cx), Some(Card::Busy { .. })));
    assert!(!offered(&bed, cx));
    bed.act(cx, |mailcraft, cx| mailcraft.end_by_force(ours, cx));
    assert!(bed.world.see(|out| out.ended.is_empty()), "ended too early");
    bed.wait(END_AFTER - Duration::from_secs(1), cx);
    assert!(!offered(&bed, cx));
    bed.wait(Duration::from_secs(2), cx);
    assert!(offered(&bed, cx));
    // The question was about another one than the one that has the mailbox now.
    bed.act(cx, |mailcraft, cx| {
        mailcraft.end_by_force(held(9, Holder::Ours), cx)
    });
    assert!(bed.world.see(|out| out.ended.is_empty()));
    bed.act(cx, |mailcraft, cx| {
        mailcraft.end_by_force(ours, cx);
        mailcraft.end_by_force(ours, cx);
    });
    assert_eq!(bed.world.see(|out| out.ended.clone()), [ours]);
    bed.world.hold(None);
    bed.wait(TICK, cx);
    assert_eq!(bed.engine.started(), 1);
}

/// The two minutes belong to one process: another one that takes the mailbox gets its own.
#[gpui_kit::test]
fn a_new_holder_gets_a_card_of_its_own(cx: &mut TestAppContext) {
    let bed = Bed::new(cx);
    bed.world.hold(Some(held(10, Holder::Ours)));
    bed.window(true, cx);
    bed.wait(END_AFTER, cx);
    let next = held(11, Holder::Ours);
    bed.world.hold(Some(next));
    bed.wait(TICK, cx);
    let now = cx.executor().now();
    assert!(!bed.card(cx).unwrap().end_offered(now));
    bed.act(cx, |mailcraft, cx| mailcraft.end_by_force(next, cx));
    assert!(bed.world.see(|out| out.ended.is_empty()));
    bed.world.hold(Some(held(12, Holder::MailCraft)));
    bed.wait(TICK, cx);
    assert!(matches!(bed.card(cx), Some(Card::AlreadyOpen { .. })));
}

#[gpui_kit::test]
fn another_program_with_the_mailbox_is_named_as_such(cx: &mut TestAppContext) {
    let bed = Bed::new(cx);
    bed.world.set(|out| {
        out.holder = Some(held(10, Holder::Other));
        out.answers = true;
    });
    bed.window(true, cx);
    assert_eq!(
        bed.card(cx),
        Some(Card::Other {
            held: held(10, Holder::Other)
        })
    );
    bed.wait(END_AFTER * 2, cx);
    bed.act(cx, |mailcraft, cx| {
        mailcraft.move_here(cx);
        mailcraft.end_by_force(held(10, Holder::Other), cx);
        // It cannot take a link; the MailCraft that starts here will.
        mailcraft.open_link_inside("mailto:?subject=a".into(), cx);
    });
    assert_eq!(
        bed.world
            .see(|out| (out.quits, out.ended.len(), out.handed_over.len())),
        (0, 0, 0)
    );
    bed.world.hold(None);
    bed.wait(TICK, cx);
    assert_eq!(
        bed.engine.starts.lock().unwrap()[0].args,
        ["--control", "7991", "mailto:?subject=a"]
    );
}

/// Not knowing who has the mailbox is not the same as nobody.
#[gpui_kit::test]
fn a_mailbox_nobody_can_look_at_starts_nothing(cx: &mut TestAppContext) {
    let bed = Bed::new(cx);
    bed.world.set(|out| out.cannot_look = true);
    bed.window(true, cx);
    assert!(matches!(bed.card(cx), Some(Card::Failed(_))));
    bed.act(cx, MailCraft::open_again);
    assert_eq!(bed.engine.started(), 0);
    // While a card waits, it goes on waiting.
    bed.world.set(|out| {
        out.cannot_look = false;
        out.holder = Some(held(10, Holder::Ours));
    });
    bed.act(cx, MailCraft::open_again);
    bed.world.set(|out| {
        out.cannot_look = true;
        out.holder = None;
    });
    bed.wait(TICK, cx);
    assert!(matches!(bed.card(cx), Some(Card::Busy { .. })));
    assert_eq!(bed.engine.started(), 0);
}

#[gpui_kit::test]
fn switching_off_while_it_runs_asks_and_keeps_the_tab_until_it_is_gone(cx: &mut TestAppContext) {
    let bed = Bed::new(cx);
    bed.window(true, cx);
    bed.program_says(picture(), cx);
    bed.switch(false, cx);
    let offered = |cx: &mut TestAppContext| {
        bed.mailcraft
            .read_with(cx, |mailcraft, _| mailcraft.tab_offered())
    };
    assert_eq!(bed.engine.program().close_requests(), 1);
    assert!(offered(cx) && bed.shows_page(cx));
    // The icon still leads to it, and nothing opens outside meanwhile.
    bed.act(cx, |mailcraft, cx| mailcraft.start(cx));
    assert!(bed.world.see(|out| out.windows.is_empty()));
    bed.program_says(Event::Gone(Ended::Closed), cx);
    assert!(!offered(cx) && !bed.shows_page(cx));
    assert_eq!(bed.card(cx), None);
    bed.act(cx, |mailcraft, cx| mailcraft.start(cx));
    assert_eq!(bed.world.see(|out| out.windows.len()), 1);
    assert_eq!(bed.engine.started(), 1);
}

#[gpui_kit::test]
fn two_graphics_cards_start_switched_off(cx: &mut TestAppContext) {
    let bed = Bed::with(cx, FakeWorld::default(), false, true);
    bed.window(true, cx);
    bed.act(cx, |mailcraft, cx| mailcraft.start(cx));
    assert_eq!(bed.engine.started(), 0);
    assert_eq!(bed.world.see(|out| out.windows.len()), 1);
    // The user can switch it on, and that is remembered.
    let store = Arc::new(Store::open_in_memory().unwrap());
    MailCraftSettings::default().save(&store);
    let parts = parts(store, false, true, &bed.world, &bed.engine);
    let again = cx.update(|cx| install_with(parts, cx));
    assert!(again.read_with(cx, |mailcraft, _| mailcraft.settings().inside));
}

#[gpui_kit::test]
fn the_program_gets_the_same_arguments_as_before(cx: &mut TestAppContext) {
    let bed = Bed::new(cx);
    bed.window(true, cx);
    {
        let starts = bed.engine.starts.lock().unwrap();
        assert_eq!(starts[0].path, PathBuf::from("/opt/mc/mailcraft"));
        assert_eq!(starts[0].args, ["--control", "7991"]);
        let has = |name: &str| starts[0].env.iter().any(|(known, _)| known == name);
        assert!(has("PATH"));
        assert!(
            !starts[0]
                .env
                .iter()
                .any(|(name, _)| name.to_string_lossy().starts_with("TEAMS_"))
        );
    }
    bed.program_says(Event::Gone(Ended::Closed), cx);
    bed.act(cx, |mailcraft, cx| {
        let settings = MailCraftSettings {
            launch_with_control: false,
            ..mailcraft.settings().clone()
        };
        mailcraft.set_settings(settings, cx);
        mailcraft.open_again(cx);
    });
    assert!(bed.engine.starts.lock().unwrap()[1].args.is_empty());
}

#[gpui_kit::test]
fn attention_opens_the_tab_only_while_teams_is_not_in_front(cx: &mut TestAppContext) {
    let bed = Bed::new(cx);
    let window = bed.window(true, cx);
    bed.act(cx, |mailcraft, _| {
        mailcraft.take_front();
    });
    let asks = |bed: &Bed, cx: &mut TestAppContext| {
        bed.program_says(Event::Attention, cx);
        bed.mailcraft.update(cx, |mailcraft, _| {
            (mailcraft.take_front(), mailcraft.wants_attention())
        })
    };
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    visual.update(|window, _| window.activate_window());
    visual.run_until_parked();
    // In front with the tab open: the user is looking at it.
    assert_eq!(asks(&bed, cx), (false, false));
    // In front with another tab: a dot, gone when the tab is opened.
    bed.show(&window, false, cx);
    assert_eq!(asks(&bed, cx), (false, true));
    bed.show(&window, true, cx);
    assert!(
        !bed.mailcraft
            .read_with(cx, |mailcraft, _| mailcraft.wants_attention())
    );
    bed.show(&window, false, cx);
    // Behind another program.
    visual.deactivate_window();
    assert_eq!(asks(&bed, cx), (true, false));
}

#[gpui_kit::test]
fn closed_by_itself_offers_open_again(cx: &mut TestAppContext) {
    let bed = Bed::new(cx);
    let window = bed.window(true, cx);
    for (how, card) in [
        (Ended::Closed, Card::Closed),
        (Ended::Crashed, Card::Crashed),
        (Ended::Stopped, Card::Stopped),
    ] {
        let before = bed.engine.started();
        bed.program_says(picture(), cx);
        bed.program_says(Event::Gone(how), cx);
        assert_eq!(bed.card(cx), Some(card));
        // Coming back to the tab does not start it, the button does.
        bed.show(&window, false, cx);
        bed.show(&window, true, cx);
        assert_eq!(bed.engine.started(), before);
        bed.act(cx, MailCraft::open_again);
        assert_eq!(bed.engine.started(), before + 1);
        assert!(bed.shows_page(cx));
    }
}

/// A crash that nobody saw is told first; a click on the icon after that starts MailCraft again.
#[gpui_kit::test]
fn an_end_in_the_background_is_told_before_the_icon_starts_it_again(cx: &mut TestAppContext) {
    let bed = Bed::new(cx);
    let window = bed.window(true, cx);
    bed.show(&window, false, cx);
    bed.program_says(picture(), cx);
    bed.program_says(Event::Gone(Ended::Crashed), cx);
    bed.act(cx, |mailcraft, cx| mailcraft.start(cx));
    bed.show(&window, true, cx);
    assert_eq!(bed.card(cx), Some(Card::Crashed));
    assert_eq!(bed.engine.started(), 1);
    bed.act(cx, |mailcraft, cx| mailcraft.start(cx));
    assert_eq!(bed.engine.started(), 2);
}

/// Nothing can be drawn any more, and MailCraft is still saving on the hidden desktop that gave up:
/// "Open again" waits for that one instead of starting a second.
#[gpui_kit::test]
fn open_again_after_it_stopped_waits_for_the_one_still_saving(cx: &mut TestAppContext) {
    let bed = Bed::new(cx);
    bed.window(true, cx);
    bed.program_says(picture(), cx);
    bed.world.hold(Some(held(10, Holder::Ours)));
    bed.program_says(Event::Gone(Ended::Stopped), cx);
    assert_eq!(bed.card(cx), Some(Card::Stopped));
    bed.act(cx, MailCraft::open_again);
    assert!(matches!(bed.card(cx), Some(Card::Busy { .. })));
    bed.wait(TICK, cx);
    assert_eq!(bed.engine.started(), 1);
    bed.world.hold(None);
    bed.wait(TICK, cx);
    assert_eq!(bed.engine.started(), 2);
    assert!(bed.shows_page(cx));
}

/// Somebody else took the mailbox between the look and the start: MailCraft ends at once without a
/// picture, and the card says who has it instead of "closed".
#[gpui_kit::test]
fn a_start_that_loses_the_race_says_who_won(cx: &mut TestAppContext) {
    let bed = Bed::new(cx);
    bed.window(true, cx);
    bed.world.hold(Some(held(10, Holder::MailCraft)));
    bed.program_says(Event::Gone(Ended::Closed), cx);
    assert!(matches!(bed.card(cx), Some(Card::AlreadyOpen { .. })));
}

#[gpui_kit::test]
fn a_failed_start_says_why_and_offers_the_own_window(cx: &mut TestAppContext) {
    let bed = Bed::new(cx);
    *bed.engine.fail.lock().unwrap() = Some(Failure::NoGraphics);
    let launched = bed.mailcraft.update(cx, |mailcraft, cx| {
        mailcraft.open_link_inside("mailto:?subject=a".into(), cx);
        mailcraft.launch(cx)
    });
    bed.window(true, cx);
    assert!(matches!(bed.card(cx), Some(Card::Failed(_))));
    assert!(matches!(
        cx.foreground_executor().block_test(launched),
        super::service::Started::Failed
    ));
    assert!(bed.world.see(|out| out.windows.is_empty()));
    // The link of the failed start is still there for the next one, ahead of a later link.
    bed.act(cx, |mailcraft, cx| {
        mailcraft.open_link_inside("mailto:?subject=b".into(), cx)
    });
    let links = ["mailto:?subject=a", "mailto:?subject=b"];
    assert_eq!(
        bed.engine.starts.lock().unwrap()[1].args,
        ["--control", "7991", links[0], links[1]]
    );
    bed.act(cx, MailCraft::open_in_its_own_window);
    assert_eq!(
        bed.world.see(|out| out.windows.clone()),
        [(Some(7991), links.map(str::to_owned).to_vec())]
    );
    // They were taken, so the next start here has none.
    *bed.engine.fail.lock().unwrap() = None;
    bed.act(cx, MailCraft::open_again);
    assert!(bed.shows_page(cx));
    assert_eq!(
        bed.engine.starts.lock().unwrap()[2].args,
        ["--control", "7991"]
    );
}

/// Brings the tab on screen up to the look at the lock, and stops before its answer arrives.
fn show_up_to_the_look(bed: &Bed, window: &WindowHandle<MailCraftPanel>, cx: &mut TestAppContext) {
    let looks = bed.world.see(|out| out.looks);
    window
        .update(cx, |panel, _, cx| {
            panel.set_shown(true, cx);
            cx.notify();
        })
        .unwrap();
    while bed.world.see(|out| out.looks) == looks {
        assert!(cx.executor().tick(), "nobody looked at the lock");
    }
}

/// Between the look and the start MailCraft turns out to be gone: the tab says so instead of
/// staying empty, and starts it once it is back.
#[gpui_kit::test]
fn mailcraft_gone_right_before_its_start_leaves_no_empty_page(cx: &mut TestAppContext) {
    let bed = Bed::new(cx);
    let window = bed.window(false, cx);
    show_up_to_the_look(&bed, &window, cx);
    bed.act(cx, |mailcraft, cx| mailcraft.lose_install(cx));
    assert_eq!(bed.engine.started(), 0);
    assert!(
        bed.mailcraft
            .read_with(cx, |mailcraft, _| matches!(mailcraft.view(), View::Setup))
    );
    bed.act(cx, |mailcraft, cx| mailcraft.check_again(cx));
    assert_eq!(bed.engine.started(), 1);
}

/// The same while a card waits: it goes on waiting instead of standing there for good.
#[gpui_kit::test]
fn a_waiting_card_outlives_a_mailcraft_that_is_gone_for_a_while(cx: &mut TestAppContext) {
    let bed = Bed::new(cx);
    bed.world.hold(Some(held(10, Holder::Ours)));
    let window = bed.window(true, cx);
    bed.show(&window, false, cx);
    bed.world.hold(None);
    show_up_to_the_look(&bed, &window, cx);
    bed.act(cx, |mailcraft, cx| mailcraft.lose_install(cx));
    assert_eq!(bed.engine.started(), 0);
    bed.act(cx, |mailcraft, cx| mailcraft.check_again(cx));
    bed.wait(TICK, cx);
    assert_eq!(bed.engine.started(), 1);
}

#[gpui_kit::test]
fn switched_off_everything_is_as_before(cx: &mut TestAppContext) {
    let bed = Bed::new(cx);
    bed.switch(false, cx);
    bed.window(true, cx);
    bed.act(cx, |mailcraft, cx| mailcraft.start(cx));
    bed.act(cx, |mailcraft, cx| mailcraft.launch(cx).detach());
    assert_eq!(
        bed.world.see(|out| out.windows.clone()),
        [(Some(7991), Vec::new()), (Some(7991), Vec::new())]
    );
    assert_eq!(bed.engine.started(), 0);
    assert_eq!(bed.world.see(|out| out.looks), 0);
    let (front, offered) = bed.mailcraft.update(cx, |mailcraft, _| {
        (mailcraft.take_front(), mailcraft.tab_offered())
    });
    assert!(!front && !offered);
    assert!(!cx.update(|cx| super::quit_would_ask(cx)));
}

#[gpui_kit::test]
fn a_flatpak_mailcraft_keeps_its_own_window(cx: &mut TestAppContext) {
    let world = FakeWorld::default();
    world.set(|out| out.flatpak = true);
    let bed = Bed::with(cx, world, false, false);
    bed.window(true, cx);
    bed.act(cx, |mailcraft, cx| mailcraft.start(cx));
    assert_eq!(bed.engine.started(), 0);
    assert_eq!(bed.world.see(|out| out.windows.len()), 1);
}

/// The tab was open when Teams started, before MailCraft was found.
#[gpui_kit::test]
fn a_tab_that_is_open_already_starts_it_once_it_is_found(cx: &mut TestAppContext) {
    let world = FakeWorld::default();
    world.set(|out| out.missing = true);
    let bed = Bed::with(cx, world, false, false);
    bed.window(true, cx);
    let setup = |cx: &mut TestAppContext| {
        bed.mailcraft
            .read_with(cx, |mailcraft, _| matches!(mailcraft.view(), View::Setup))
    };
    assert!(setup(cx));
    bed.world.set(|out| out.missing = false);
    bed.act(cx, |mailcraft, cx| mailcraft.check_again(cx));
    assert!(!setup(cx));
    assert_eq!(bed.engine.started(), 1);
}

/// Out of sight MailCraft goes on, without pictures; the page of a closed window is not lost.
#[gpui_kit::test]
fn a_hidden_tab_keeps_mailcraft_running(cx: &mut TestAppContext) {
    let bed = Bed::new(cx);
    let window = bed.window(true, cx);
    bed.show(&window, false, cx);
    assert_eq!(bed.engine.program().last_visibility(), Some("hidden"));
    window
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
    cx.run_until_parked();
    assert_eq!(bed.engine.program().close_requests(), 0);
    bed.window(true, cx);
    assert_eq!(bed.engine.program().last_visibility(), Some("visible"));
    assert_eq!(bed.engine.started(), 1);
}

#[gpui_kit::test]
fn the_demo_shows_the_sample_mailbox_and_looks_at_no_lock(cx: &mut TestAppContext) {
    let world = FakeWorld::default();
    world.hold(Some(held(10, Holder::MailCraft)));
    let bed = Bed::with(cx, world, true, false);
    bed.window(true, cx);
    assert_eq!(bed.engine.starts.lock().unwrap()[0].args, ["--sample"]);
    assert_eq!(bed.world.see(|out| out.looks), 0);
    let home = bed.engine.starts.lock().unwrap()[0]
        .env
        .iter()
        .find(|(name, _)| name == "HOME")
        .map(|(_, home)| PathBuf::from(home))
        .unwrap();
    assert!(home.starts_with(std::env::temp_dir()) && home.exists());
    // Without MailCraft the setup card stands there.
    bed.program_says(Event::Gone(Ended::Closed), cx);
    bed.world.set(|out| out.missing = true);
    bed.act(cx, MailCraft::open_again);
    assert!(
        bed.mailcraft
            .read_with(cx, |mailcraft, _| matches!(mailcraft.view(), View::Setup))
    );
    bed.act(cx, |mailcraft, _| {
        mailcraft.tab.as_mut().unwrap().remove_demo_home()
    });
    assert!(!home.exists());
}
