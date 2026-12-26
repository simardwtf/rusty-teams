//! The MailCraft tab: one MailCraft on a hidden desktop for all windows of Teams, and the cards
//! that stand in its place while there is none.
//!
//! What must not happen is that mail gets lost, so whenever it is not certain that the mailbox is
//! free, the tab waits and says so. Nothing starts before a look at the mailbox's lock, and nothing
//! ends MailCraft by force except the user, for a MailCraft of ours that no longer comes to an end.
//!
//! The page starts the program when it is first drawn, because the hidden desktop needs its size.
//! Everything that happens here is on the UI thread; what may block or connect is in [`World`].
//!
//! [`World`]: super::world::World

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ::surface::{Ended, Event, Input, Size};
use gpui_kit::*;
use mailcraft_link::lock::Holder;
use mailcraft_link::{ControlClient, KeyMark, Launch as Program};
use tokio::sync::{mpsc, oneshot};

use super::engine::{Engine, Failure, Launch, Running, Support};
use super::quit::Quitting;
use super::service::{MailCraft, Started};
use super::world::{Held, environment};
use super::{Availability, demo};
use crate::i18n::{tr, tr_with};
use crate::notice::short_error;
use crate::surface::{Kind, Source, SurfacePage, SurfacePageEvent};

/// How often the lock is looked at while a card waits for it.
const LOOK_EVERY: Duration = Duration::from_secs(1);
/// A MailCraft that is still saving gets this long before the user may end it.
pub(super) const END_AFTER: Duration = Duration::from_secs(120);
/// Pictures on their way to the page; it takes the newest one anyway.
const EVENT_QUEUE: usize = 2;

/// What the tab shows while MailCraft is not in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Card {
    /// In a window of its own.
    AlreadyOpen {
        held: Held,
        moving: Moving,
    },
    /// A MailCraft of ours from before, or of another Rusty Teams.
    Busy {
        held: Held,
        since: Instant,
        ending: bool,
    },
    /// Another program has the mailbox.
    Other {
        held: Held,
    },
    Closed,
    Crashed,
    /// The hidden desktop is gone; MailCraft saves by itself.
    Stopped,
    /// It could not start, and why.
    Failed(String),
    /// The demo found no MailCraft to show.
    Missing,
}

/// Where "Move it here" stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Moving {
    /// MailCraft cannot be asked, or that is not known yet.
    NotOffered,
    /// `again`: it did not take the last request.
    Offered { again: bool },
    /// Asked to quit, once: a second request could make it leave without saving.
    Asked,
}

impl Card {
    /// The process the card waits for.
    fn waits_for(&self) -> Option<Held> {
        match self {
            Card::AlreadyOpen { held, .. } | Card::Busy { held, .. } | Card::Other { held } => {
                Some(*held)
            }
            _ => None,
        }
    }

    /// "End MailCraft" is only for one of ours, and only after a while.
    pub fn end_offered(&self, now: Instant) -> bool {
        matches!(self, Card::Busy { since, .. } if now.duration_since(*since) >= END_AFTER)
    }
}

/// What the panel draws.
pub enum View {
    Page(Entity<SurfacePage>),
    Card(Card),
    /// MailCraft is missing or too old.
    Setup,
    /// Not known yet.
    Nothing,
}

enum Phase {
    /// Nothing was started and nothing is said.
    Idle,
    Program(Shown),
    Card(Card),
}

/// MailCraft in the tab, or on its way there.
struct Shown {
    page: Entity<SurfacePage>,
    hands: Rc<Hands>,
    /// The hidden desktop was asked for it: from here on it counts as running.
    begun: bool,
    /// The links it was started with, until it runs: a start that fails gives them back.
    links: Vec<String>,
    /// Set once it runs: how to reach it, when it was started with its control channel.
    up: Option<Option<Channel>>,
    _attention: Subscription,
    _run: Task<()>,
}

/// The control channel of a start, and the key that was there before it.
#[derive(Clone)]
pub(super) struct Channel {
    client: ControlClient,
    before: Arc<KeyMark>,
}

/// What came of asking for MailCraft.
#[derive(Clone)]
enum Outcome {
    Here(Option<Channel>),
    /// It is open in its own window.
    Elsewhere,
    No,
}

pub(super) struct Tab {
    engine: Arc<dyn Engine>,
    pub(super) several_cards: bool,
    phase: Phase,
    /// The window that has the tab on screen.
    shown_by: Option<EntityId>,
    /// The card was on screen, so a click on the icon is about what comes after it.
    seen: bool,
    /// The main window is to open the tab.
    front: bool,
    /// MailCraft asked to be looked at while the user was elsewhere in Teams.
    attention: bool,
    /// `mailto:` links that no MailCraft has taken yet.
    links: Vec<String>,
    waiting: Vec<oneshot::Sender<Outcome>>,
    watch: Option<Task<()>>,
    pub(super) quitting: Quitting,
    /// Goes on with a quit that waited.
    pub(super) go_on: fn(&mut App),
    demo_home: Option<PathBuf>,
}

impl Tab {
    pub(super) fn new(support: Support) -> Tab {
        Tab {
            engine: support.engine,
            several_cards: support.several_cards,
            phase: Phase::Idle,
            shown_by: None,
            seen: false,
            front: false,
            attention: false,
            links: Vec::new(),
            waiting: Vec::new(),
            watch: None,
            quitting: Quitting::No,
            go_on: crate::quit::go_on,
            demo_home: None,
        }
    }

    /// MailCraft runs in the tab, or may already.
    pub(super) fn live(&self) -> bool {
        matches!(&self.phase, Phase::Program(shown) if shown.begun)
    }

    /// The user has used the running MailCraft since [`Tab::watch_for_use`].
    pub(super) fn used(&self) -> bool {
        matches!(&self.phase, Phase::Program(shown) if shown.hands.used.get())
    }

    pub(super) fn watch_for_use(&self) {
        if let Phase::Program(shown) = &self.phase {
            shown.hands.used.set(false);
        }
    }

    /// Asks the running MailCraft to close, unless that request is still open.
    pub(super) fn ask_to_close(&self) {
        if let Phase::Program(shown) = &self.phase {
            shown.hands.ask_to_close();
        }
    }

    fn answer(&mut self, outcome: &Outcome) {
        for waiting in self.waiting.drain(..) {
            waiting.send(outcome.clone()).ok();
        }
    }

    /// Back to nothing: the tab is not used any more.
    fn reset(&mut self) {
        self.phase = Phase::Idle;
        self.links.clear();
        self.watch = None;
        self.attention = false;
        self.answer(&Outcome::No);
    }

    pub(super) fn remove_demo_home(&mut self) {
        if let Some(home) = self.demo_home.take()
            && let Err(error) = std::fs::remove_dir_all(&home)
        {
            log::debug!("the demo's MailCraft home was not removed: {error}");
        }
    }
}

/// What the page's input goes through: kept until the program runs, and watched for whether the
/// user went on using it after it was asked to close.
struct Hands {
    running: RefCell<Option<Box<dyn Running>>>,
    /// Input from before the program ran, in order.
    early: RefCell<Vec<Input>>,
    size: Cell<Option<Size>>,
    visible: Cell<bool>,
    /// Tells the start that the page has a size.
    sized: RefCell<Option<oneshot::Sender<()>>>,
    /// A request to close is out and the program was not used since.
    asked: Cell<bool>,
    /// The program was used since "Quit now".
    used: Cell<bool>,
    /// The program has shown something.
    pictured: Cell<bool>,
}

impl Hands {
    fn new(sized: oneshot::Sender<()>) -> Hands {
        Hands {
            running: RefCell::new(None),
            early: RefCell::default(),
            size: Cell::new(None),
            visible: Cell::new(true),
            sized: RefCell::new(Some(sized)),
            asked: Cell::new(false),
            used: Cell::new(false),
            pictured: Cell::new(false),
        }
    }

    /// The program runs, started for `size`: it gets what happened meanwhile.
    fn hold(&self, running: Box<dyn Running>, size: Size) {
        if let Some(latest) = self.size.get().filter(|latest| *latest != size) {
            running.resize(latest);
        }
        if !self.visible.get() {
            running.set_visible(false);
        }
        for input in self.early.take() {
            running.send(input);
        }
        if self.asked.get() {
            running.ask_to_close();
        }
        *self.running.borrow_mut() = Some(running);
    }

    fn ask_to_close(&self) {
        if !self.asked.replace(true)
            && let Some(running) = &*self.running.borrow()
        {
            running.ask_to_close();
        }
    }
}

/// Whether this input means that the user goes on working in the program. The pointer passing over
/// it, the keyboard coming and going and the clipboard that comes along do not: after a save that
/// failed, one request to close too many would lose mail.
fn is_use(input: &Input) -> bool {
    match input {
        Input::Button { down, .. } | Input::Key { down, .. } => *down,
        Input::Scroll { .. }
        | Input::Text(_)
        | Input::Preedit(_)
        | Input::Paste(_)
        | Input::Drop { .. } => true,
        Input::Move { .. }
        | Input::Leave
        | Input::Focused
        | Input::FocusLost
        | Input::Modifiers(_)
        | Input::Clipboard(_) => false,
    }
}

/// The page's end of [`Hands`].
struct PageSource(Rc<Hands>);

impl Source for PageSource {
    fn resize(&mut self, size: Size) {
        self.0.size.set(Some(size));
        if let Some(running) = &*self.0.running.borrow() {
            running.resize(size);
        }
        if let Some(sized) = self.0.sized.take() {
            sized.send(()).ok();
        }
    }

    fn send(&mut self, input: Input) {
        match &*self.0.running.borrow() {
            Some(running) => {
                if is_use(&input) {
                    self.0.asked.set(false);
                    self.0.used.set(true);
                }
                running.send(input);
            }
            None => self.0.early.borrow_mut().push(input),
        }
    }

    // A desktop program has the desktop's own file dialogs and draws its own lists.
    fn files_picked(&mut self, _: u64, _: Vec<PathBuf>) {}
    fn selected(&mut self, _: u64, _: Option<usize>) {}

    fn set_visible(&mut self, visible: bool) {
        self.0.visible.set(visible);
        if let Some(running) = &*self.0.running.borrow() {
            running.set_visible(visible);
        }
    }
}

/// What a start needs once the mailbox is known to be free.
struct Free {
    channel: Option<Channel>,
    /// The demo's program, found just now.
    demo: Option<PathBuf>,
}

/// The life of one MailCraft in the tab, from the page's first size to its end.
async fn run(
    this: WeakEntity<MailCraft>,
    hands: Rc<Hands>,
    sized: oneshot::Receiver<()>,
    out: mpsc::Sender<Event>,
    cx: &mut AsyncApp,
) {
    if sized.await.is_err() {
        return;
    }
    let Ok(free) = this.update(cx, |mailcraft, cx| mailcraft.look_before_start(cx)) else {
        return;
    };
    let Some(free) = free.await else {
        return;
    };
    let channel = free.channel.clone();
    let Some(size) = hands.size.get() else {
        return;
    };
    let started = this.update(cx, |mailcraft, cx| mailcraft.start_program(free, size, cx));
    let Ok(Some(started)) = started else {
        return;
    };
    let mut events = match started.await {
        Ok((running, events)) => {
            log::info!(
                "MailCraft runs in the tab as process {}",
                running.program_pid()
            );
            hands.hold(running, size);
            events
        }
        Err(failure) => {
            this.update(cx, |mailcraft, cx| mailcraft.did_not_start(failure, cx))
                .ok();
            return;
        }
    };
    if this
        .update(cx, |mailcraft, cx| mailcraft.program_runs(channel, cx))
        .is_err()
    {
        return;
    }
    let how = loop {
        match events.recv().await {
            // The hidden desktop went without a word.
            None => break Ended::Stopped,
            Some(Event::Gone(how)) => break how,
            Some(event) => {
                let first = matches!(event, Event::Frame(_)) && !hands.pictured.replace(true);
                // The page lives as long as this does.
                out.send(event).await.ok();
                if first {
                    this.update(cx, |mailcraft, cx| mailcraft.hand_links_over(cx))
                        .ok();
                }
            }
        }
    };
    let pictured = hands.pictured.get();
    this.update(cx, |mailcraft, cx| {
        mailcraft.program_ended(how, pictured, cx)
    })
    .ok();
}

impl MailCraft {
    /// MailCraft can be shown in the tab: a native install, or the demo, which looks when it
    /// starts.
    fn fits_in_the_tab(&self) -> bool {
        self.demo()
            || self
                .install()
                .is_some_and(|install| matches!(install.launch, Program::Native(_)))
    }

    /// Whoever asks for MailCraft gets the tab.
    pub(crate) fn opens_inside(&self) -> bool {
        self.tab
            .as_ref()
            .is_some_and(|tab| tab.live() || (self.settings().inside && self.fits_in_the_tab()))
    }

    /// The tab can be open. It is also while MailCraft is not found yet or missing, which the tab
    /// says itself, and it stays after the switch went off until MailCraft has closed.
    pub(crate) fn tab_offered(&self) -> bool {
        self.tab.as_ref().is_some_and(|tab| {
            let elsewhere = match &self.model().availability {
                Availability::Unavailable => true,
                Availability::Installed { flatpak, .. } => *flatpak,
                _ => false,
            };
            tab.live() || (self.settings().inside && !elsewhere)
        })
    }

    /// The switch in Settings has something to switch.
    pub(super) fn tab(&self) -> Option<&Tab> {
        self.tab.as_ref()
    }

    pub(crate) fn wants_attention(&self) -> bool {
        self.tab.as_ref().is_some_and(|tab| tab.attention)
    }

    /// Whether the main window has to open the tab; answered once.
    pub(crate) fn take_front(&mut self) -> bool {
        self.tab
            .as_mut()
            .is_some_and(|tab| std::mem::take(&mut tab.front))
    }

    pub(super) fn bring_tab_to_front(&mut self, cx: &mut Context<Self>) {
        if let Some(tab) = &mut self.tab {
            tab.front = true;
            cx.notify();
        }
    }

    pub fn view(&self) -> View {
        let Some(tab) = &self.tab else {
            return View::Nothing;
        };
        match &tab.phase {
            Phase::Program(shown) => View::Page(shown.page.clone()),
            Phase::Card(Card::Missing) => View::Setup,
            _ if self.needs_setup() => View::Setup,
            Phase::Card(card) => View::Card(card.clone()),
            Phase::Idle => View::Nothing,
        }
    }

    // ---- asked for ---------------------------------------------------------------------------

    /// The icon and the shortcut: opens the tab, and starts MailCraft unless it runs, is waited
    /// for, or ended in a way the user has not been told yet.
    pub(super) fn open_inside(&mut self, cx: &mut Context<Self>) {
        self.bring_tab_to_front(cx);
        let start = self.tab.as_ref().is_some_and(|tab| match &tab.phase {
            Phase::Idle => true,
            Phase::Program(_) => false,
            Phase::Card(card) => card.waits_for().is_none() && tab.seen,
        });
        if start {
            self.begin(cx);
        }
    }

    /// "Open again" and "Try again".
    pub fn open_again(&mut self, cx: &mut Context<Self>) {
        let waits = self.tab.as_ref().is_some_and(
            |tab| matches!(&tab.phase, Phase::Card(card) if card.waits_for().is_some()),
        );
        if !waits {
            self.begin(cx);
        }
    }

    /// For "Email this file": opens the tab and says how far MailCraft got there. While the
    /// mailbox is still busy it goes on waiting.
    pub(super) fn launch_inside(&mut self, cx: &mut Context<Self>) -> Task<Started> {
        self.bring_tab_to_front(cx);
        let (answer, outcome) = oneshot::channel();
        let Some(tab) = &mut self.tab else {
            return Task::ready(Started::Failed);
        };
        tab.waiting.push(answer);
        match &tab.phase {
            Phase::Program(Shown {
                up: Some(channel), ..
            }) => {
                let here = Outcome::Here(channel.clone());
                tab.answer(&here);
            }
            Phase::Card(Card::AlreadyOpen { .. }) => tab.answer(&Outcome::Elsewhere),
            _ => self.open_again(cx),
        }
        let world = self.world.clone();
        cx.background_spawn(async move {
            match outcome.await {
                Ok(Outcome::Here(Some(channel))) => {
                    match world.opened(channel.client, channel.before).await {
                        Some(open) => Started::WithControl(open),
                        None => Started::WithoutControl,
                    }
                }
                Ok(Outcome::Here(None) | Outcome::Elsewhere) => Started::WithoutControl,
                Ok(Outcome::No) | Err(_) => Started::Failed,
            }
        })
    }

    /// A message for this `mailto:` link: in the MailCraft that has the mailbox, or in the one
    /// that starts in the tab, now or when the mailbox is free.
    pub(super) fn open_link_inside(&mut self, link: String, cx: &mut Context<Self>) {
        self.bring_tab_to_front(cx);
        let Some(tab) = &mut self.tab else {
            return;
        };
        tab.links.push(link);
        let taken_now = match &tab.phase {
            Phase::Program(shown) => shown.hands.pictured.get(),
            Phase::Card(card) => matches!(card, Card::AlreadyOpen { .. }),
            Phase::Idle => false,
        };
        if taken_now {
            self.hand_links_over(cx);
        } else {
            self.open_again(cx);
        }
    }

    /// Gives the waiting links to the MailCraft that has the mailbox now. The start of a process
    /// for that never opens a window.
    fn hand_links_over(&mut self, cx: &mut Context<Self>) {
        let Some(install) = self.install().cloned() else {
            return;
        };
        let links = self
            .tab
            .as_mut()
            .map(|tab| std::mem::take(&mut tab.links))
            .unwrap_or_default();
        if links.is_empty() {
            return;
        }
        let world = self.world.clone();
        let handed = cx.background_spawn(async move {
            links
                .iter()
                .try_for_each(|link| world.hand_over(&install, link))
        });
        cx.spawn(async move |this, cx| {
            if let Err(error) = handed.await {
                this.update(cx, |this, cx| this.did_not_open(&error, cx))
                    .ok();
            }
        })
        .detach();
    }

    // ---- a start -----------------------------------------------------------------------------

    /// Puts a page into the tab. It starts MailCraft once it has a size and the mailbox is free.
    fn begin(&mut self, cx: &mut Context<Self>) {
        if !self.settings().inside || !self.fits_in_the_tab() {
            return;
        }
        let Some(tab) = &mut self.tab else {
            return;
        };
        if matches!(tab.phase, Phase::Program(_)) {
            return;
        }
        let (sized, has_size) = oneshot::channel();
        let (out, events) = mpsc::channel(EVENT_QUEUE);
        let hands = Rc::new(Hands::new(sized));
        let events = Cell::new(Some(events));
        let for_page = hands.clone();
        let shown = tab.shown_by.is_some();
        let page = cx.new(|cx| {
            SurfacePage::new(
                Kind::Program,
                move || match events.take() {
                    Some(events) => Ok((
                        Box::new(PageSource(for_page.clone())) as Box<dyn Source>,
                        events,
                    )),
                    // A page is for one MailCraft; the next one gets a page of its own.
                    None => Err(tr("mailcraft.stopped_title")),
                },
                cx,
            )
        });
        page.update(cx, |page, cx| page.set_shown(shown, cx));
        let attention = cx.subscribe(&page, |this, _, event, cx| match event {
            SurfacePageEvent::Attention => this.asked_for_attention(cx),
        });
        let running = hands.clone();
        let run = cx.spawn(async move |this, cx| run(this, running, has_size, out, cx).await);
        tab.watch = None;
        tab.phase = Phase::Program(Shown {
            page,
            hands,
            begun: false,
            links: Vec::new(),
            up: None,
            _attention: attention,
            _run: run,
        });
        cx.notify();
    }

    /// The last look before the start. `None` when the mailbox is not free, and the tab says why.
    fn look_before_start(&mut self, cx: &mut Context<Self>) -> Task<Option<Free>> {
        let world = self.world.clone();
        if self.demo() {
            let found = world.detect(self.settings().path.clone());
            return cx.spawn(async move |this, cx| {
                match found.await.map(|install| install.launch) {
                    Ok(Program::Native(path)) => Some(Free {
                        channel: None,
                        demo: Some(path),
                    }),
                    _ => {
                        this.update(cx, |this, cx| this.show_card(Card::Missing, cx))
                            .ok();
                        None
                    }
                }
            });
        }
        let Some(install) = self.install().cloned() else {
            self.nothing_to_start(cx);
            return Task::ready(None);
        };
        let client = self.control_client();
        let looked = cx.background_spawn(async move {
            let channel = client.map(|client| Channel {
                before: Arc::new(world.key_mark(&client)),
                client,
            });
            (channel, world.look(&install.launch))
        });
        cx.spawn(async move |this, cx| {
            let (channel, holder) = looked.await;
            this.update(cx, |this, cx| match holder {
                Ok(None) => Some(Free {
                    channel,
                    demo: None,
                }),
                Ok(Some(held)) => {
                    this.mailbox_is_held(held, cx);
                    None
                }
                Err(error) => {
                    log::warn!("MailCraft: nobody can tell who has the mailbox: {error}");
                    let detail = short_error(&error);
                    let text = tr_with("mailcraft.cannot_look", &[("detail", &detail)]);
                    this.over(Card::Failed(text), cx);
                    None
                }
            })
            .ok()
            .flatten()
        })
    }

    /// Detection found out meanwhile that MailCraft is gone, or only there as a Flatpak. The page
    /// goes, so that the tab can say so and start it when it is back.
    fn nothing_to_start(&mut self, cx: &mut Context<Self>) {
        if let Some(tab) = &mut self.tab {
            tab.reset();
        }
        cx.notify();
    }

    /// Hands MailCraft to the hidden desktop. From here on it counts as running.
    fn start_program(
        &mut self,
        free: Free,
        size: Size,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<super::engine::Started, Failure>>> {
        let (launch, links) = match free.demo {
            Some(path) => match self.demo_launch(path) {
                Ok(launch) => (launch, Vec::new()),
                Err(error) => {
                    self.did_not_start(Failure::Helper(error.kind()), cx);
                    return None;
                }
            },
            None => {
                let native = self.install().and_then(|install| match &install.launch {
                    Program::Native(path) => Some((install.clone(), path.clone())),
                    Program::Flatpak { .. } => None,
                });
                let Some((install, path)) = native else {
                    self.nothing_to_start(cx);
                    return None;
                };
                let links = self
                    .tab
                    .as_mut()
                    .map(|tab| std::mem::take(&mut tab.links))
                    .unwrap_or_default();
                let port = self.control_port();
                let launch = Launch {
                    path,
                    args: mailcraft_link::arguments(&install, port, &links),
                    env: environment(),
                };
                (launch, links)
            }
        };
        self.started_without_control = false;
        let tab = self.tab.as_mut()?;
        let Phase::Program(shown) = &mut tab.phase else {
            return None;
        };
        shown.begun = true;
        shown.links = links;
        let starting = tab.engine.start(launch, size);
        cx.notify();
        Some(cx.spawn(async move |_, _| starting.await))
    }

    fn demo_launch(&mut self, path: PathBuf) -> std::io::Result<Launch> {
        let tab = self.tab.as_mut().ok_or(std::io::ErrorKind::Unsupported)?;
        let home = match &tab.demo_home {
            Some(home) => home.clone(),
            None => {
                let home = demo::make_home()?;
                tab.demo_home = Some(home.clone());
                home
            }
        };
        Ok(demo::launch(path, environment(), &home))
    }

    fn program_runs(&mut self, channel: Option<Channel>, cx: &mut Context<Self>) {
        let Some(tab) = &mut self.tab else {
            return;
        };
        if let Phase::Program(shown) = &mut tab.phase {
            shown.up = Some(channel.clone());
            shown.links.clear();
        }
        tab.answer(&Outcome::Here(channel.clone()));
        if let Some(channel) = channel {
            // The unread count comes once the mailbox is read.
            let opened = self.world.opened(channel.client, channel.before);
            cx.spawn(async move |this, cx| {
                let opened = opened.await;
                this.update(cx, |this, cx| {
                    this.started_without_control = opened.is_none();
                    this.probe(cx);
                })
                .ok();
            })
            .detach();
        }
        cx.notify();
    }

    fn did_not_start(&mut self, failure: Failure, cx: &mut Context<Self>) {
        log::warn!("MailCraft did not start in the tab: {failure:?}");
        let text = match failure {
            Failure::NoGraphics => tr("mailcraft.no_graphics"),
            Failure::Program(kind) | Failure::Helper(kind) => {
                let detail = short_error(&std::io::Error::from(kind));
                tr_with("mailcraft.start_failed", &[("detail", &detail)])
            }
        };
        if let Some(tab) = &mut self.tab
            && let Phase::Program(shown) = &mut tab.phase
        {
            // Nobody took them. Those that came during the start stay behind them.
            tab.links.splice(..0, std::mem::take(&mut shown.links));
        }
        self.over(Card::Failed(text), cx);
        if matches!(failure, Failure::Program(_)) {
            // It may be gone from the computer.
            self.check_again(cx);
        }
    }

    // ---- its end -----------------------------------------------------------------------------

    fn program_ended(&mut self, how: Ended, pictured: bool, cx: &mut Context<Self>) {
        log::info!("MailCraft is gone from the tab: {}", how_text(&how));
        let card = match how {
            Ended::Closed => Card::Closed,
            Ended::Crashed => Card::Crashed,
            Ended::Said(text) => Card::Failed(text),
            _ => Card::Stopped,
        };
        let lost_the_race = card == Card::Closed && !pictured && !self.demo();
        self.over(card, cx);
        // It left at once without showing anything: somebody else took the mailbox between the
        // look and the start, and MailCraft handed over to that one.
        if lost_the_race && let Some(look) = self.look(cx) {
            cx.spawn(async move |this, cx| {
                if let Ok(Some(held)) = look.await {
                    this.update(cx, |this, cx| {
                        let closed = this
                            .tab
                            .as_ref()
                            .is_some_and(|tab| matches!(tab.phase, Phase::Card(Card::Closed)));
                        if closed {
                            this.mailbox_is_held(held, cx);
                        }
                    })
                    .ok();
                }
            })
            .detach();
        }
    }

    /// MailCraft is not in the tab any more, or never came: `card` says why, unless the tab is
    /// switched off or Teams was waiting for this to quit.
    fn over(&mut self, card: Card, cx: &mut Context<Self>) {
        let inside = self.settings().inside;
        let Some(tab) = &mut self.tab else {
            return;
        };
        if inside {
            tab.answer(&Outcome::No);
            self.show_card(card, cx);
        } else {
            tab.reset();
        }
        if !self.demo() {
            self.probe(cx);
        }
        self.quit_goes_on(cx);
        cx.notify();
        cx.refresh_windows();
    }

    // ---- cards -------------------------------------------------------------------------------

    fn show_card(&mut self, card: Card, cx: &mut Context<Self>) {
        if let Some(tab) = &mut self.tab {
            tab.phase = Phase::Card(card);
            tab.seen = tab.shown_by.is_some();
            cx.notify();
        }
    }

    /// Somebody has the mailbox: the card says who, and MailCraft starts here when it is free.
    fn mailbox_is_held(&mut self, held: Held, cx: &mut Context<Self>) {
        let card = match held.who {
            Holder::MailCraft => Card::AlreadyOpen {
                held,
                moving: Moving::NotOffered,
            },
            Holder::Ours => Card::Busy {
                held,
                since: cx.background_executor().now(),
                ending: false,
            },
            Holder::Other => Card::Other { held },
        };
        self.show_card(card, cx);
        if held.who == Holder::MailCraft {
            if let Some(tab) = &mut self.tab {
                tab.answer(&Outcome::Elsewhere);
            }
            self.hand_links_over(cx);
            self.offer_to_move(held, cx);
        }
        self.watch(cx);
    }

    /// "Move it here" is there when MailCraft can be asked over its control channel.
    fn offer_to_move(&mut self, held: Held, cx: &mut Context<Self>) {
        let Some(client) = self.client() else {
            return;
        };
        let answers = self.world.answers(client);
        cx.spawn(async move |this, cx| {
            if answers.await {
                this.update(cx, |this, cx| {
                    this.set_moving(
                        held,
                        Moving::NotOffered,
                        Moving::Offered { again: false },
                        cx,
                    )
                })
                .ok();
            }
        })
        .detach();
    }

    /// Changes the state of the move while the card is still about the same MailCraft.
    fn set_moving(&mut self, about: Held, from: Moving, to: Moving, cx: &mut Context<Self>) {
        if let Some(tab) = &mut self.tab
            && let Phase::Card(Card::AlreadyOpen { held, moving }) = &mut tab.phase
            && *held == about
            && *moving == from
        {
            *moving = to;
            cx.notify();
        }
    }

    /// "Move it here": asks MailCraft to quit, once, and waits for its mailbox as long as it takes.
    pub fn move_here(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client() else {
            return;
        };
        let Some(tab) = &mut self.tab else {
            return;
        };
        let Phase::Card(Card::AlreadyOpen { held, moving }) = &mut tab.phase else {
            return;
        };
        if !matches!(moving, Moving::Offered { .. }) {
            return;
        }
        *moving = Moving::Asked;
        let held = *held;
        cx.notify();
        let taken = self.world.quit(client);
        cx.spawn(async move |this, cx| {
            if let Err(error) = taken.await {
                log::info!("MailCraft did not take the request to quit: {error}");
                this.update(cx, |this, cx| {
                    this.set_moving(held, Moving::Asked, Moving::Offered { again: true }, cx)
                })
                .ok();
            }
        })
        .detach();
    }

    /// "End MailCraft", after the user said yes twice: `about` is the one the question was about.
    pub fn end_by_force(&mut self, about: Held, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        let Some(launch) = self.install().map(|install| install.launch.clone()) else {
            return;
        };
        let Some(tab) = &mut self.tab else {
            return;
        };
        let Phase::Card(card) = &mut tab.phase else {
            return;
        };
        if !card.end_offered(now) {
            return;
        }
        let Card::Busy { held, ending, .. } = card else {
            return;
        };
        if *held != about || *ending {
            return;
        }
        *ending = true;
        cx.notify();
        let world = self.world.clone();
        let ended = cx.background_spawn(async move { world.end(&launch, about) });
        cx.spawn(async move |this, cx| {
            let Err(error) = ended.await else {
                return;
            };
            log::warn!("MailCraft was not ended: {error}");
            this.update(cx, |this, cx| {
                if let Some(tab) = &mut this.tab
                    && let Phase::Card(Card::Busy { held, ending, .. }) = &mut tab.phase
                    && *held == about
                {
                    *ending = false;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// "Open in its own window", when it could not start here.
    pub fn open_in_its_own_window(&mut self, cx: &mut Context<Self>) {
        let Some(install) = self.install().cloned() else {
            return;
        };
        let links = self
            .tab
            .as_mut()
            .map(|tab| std::mem::take(&mut tab.links))
            .unwrap_or_default();
        self.open_window(install, links, cx).detach();
    }

    fn look(&self, cx: &mut Context<Self>) -> Option<Task<std::io::Result<Option<Held>>>> {
        let launch = self.install()?.launch.clone();
        let world = self.world.clone();
        Some(cx.background_spawn(async move { world.look(&launch) }))
    }

    /// Looks at the lock once a second while the tab is on screen and its card waits for it.
    fn watch(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = &mut self.tab else {
            return;
        };
        let waits = tab.shown_by.is_some()
            && matches!(&tab.phase, Phase::Card(card) if card.waits_for().is_some());
        if !waits {
            tab.watch = None;
            return;
        }
        if tab.watch.is_some() {
            return;
        }
        tab.watch = Some(cx.spawn(async move |this, cx| {
            loop {
                let Ok(look) = this.update(cx, |this, cx| this.look(cx)) else {
                    break;
                };
                if let Some(look) = look {
                    let holder = look.await;
                    if !this
                        .update(cx, |this, cx| this.looked(holder, cx))
                        .unwrap_or(false)
                    {
                        break;
                    }
                }
                cx.background_executor().timer(LOOK_EVERY).await;
            }
        }));
    }

    /// Whether there is still something to wait for.
    fn looked(&mut self, holder: std::io::Result<Option<Held>>, cx: &mut Context<Self>) -> bool {
        let waits_for = match self.tab.as_ref().map(|tab| &tab.phase) {
            Some(Phase::Card(card)) => card.waits_for(),
            _ => None,
        };
        let Some(waits_for) = waits_for else {
            return false;
        };
        match holder {
            Ok(None) => {
                self.begin(cx);
                // It does not begin while MailCraft itself is gone: then the card waits for that.
                !self
                    .tab
                    .as_ref()
                    .is_some_and(|tab| matches!(tab.phase, Phase::Program(_)))
            }
            Ok(Some(held)) => {
                if held != waits_for {
                    self.mailbox_is_held(held, cx);
                } else if held.who == Holder::Ours {
                    // "End MailCraft" appears by itself.
                    cx.notify();
                }
                true
            }
            // Nobody can tell: that is not free.
            Err(_) => true,
        }
    }

    // ---- on screen ---------------------------------------------------------------------------

    /// A window says its MailCraft tab is on screen or not. Only the window that has it on screen
    /// counts; one that never did, or lost it to another, changes nothing.
    pub fn set_tab_shown(&mut self, window: EntityId, shown: bool, cx: &mut Context<Self>) {
        let Some(tab) = &mut self.tab else {
            return;
        };
        let before = tab.shown_by.is_some();
        if shown {
            tab.shown_by = Some(window);
        } else if tab.shown_by == Some(window) {
            tab.shown_by = None;
        } else {
            return;
        }
        if before == shown {
            return;
        }
        if let Phase::Program(program) = &tab.phase {
            program
                .page
                .update(cx, |page, cx| page.set_shown(shown, cx));
        }
        if shown {
            tab.seen = true;
            if std::mem::take(&mut tab.attention) {
                cx.refresh_windows();
            }
            self.start_if_on_screen(cx);
        }
        self.watch(cx);
    }

    /// The first time the tab is on screen it starts MailCraft.
    pub(super) fn start_if_on_screen(&mut self, cx: &mut Context<Self>) {
        let start = self
            .tab
            .as_ref()
            .is_some_and(|tab| tab.shown_by.is_some() && matches!(tab.phase, Phase::Idle));
        if start {
            self.begin(cx);
        }
    }

    /// Another start of MailCraft, or a reminder, asks for the user. With no window of Teams in
    /// front the tab opens and the desktop is asked for attention; otherwise a dot has to do, so
    /// that nobody's typing lands in a mail.
    fn asked_for_attention(&mut self, cx: &mut Context<Self>) {
        if cx.active_window().is_none() {
            self.bring_tab_to_front(cx);
            // The desktop decides what becomes of it: a window in front, or a mark on its icon.
            crate::main_window::show(cx);
        } else if let Some(tab) = &mut self.tab
            && tab.shown_by.is_none()
        {
            tab.attention = true;
            cx.notify();
            cx.refresh_windows();
        }
    }

    /// The switch in Settings changed. A running MailCraft is asked to close, and the tab stays
    /// until it has.
    pub(super) fn inside_changed(&mut self, cx: &mut Context<Self>) {
        let inside = self.settings().inside;
        let Some(tab) = &mut self.tab else {
            return;
        };
        if inside {
            self.start_if_on_screen(cx);
        } else if tab.live() {
            tab.ask_to_close();
        } else {
            tab.reset();
        }
        cx.notify();
    }

    /// "Check again" on the setup card of the demo.
    pub(super) fn demo_checks_again(&mut self, cx: &mut Context<Self>) {
        let missing = self
            .tab
            .as_ref()
            .is_some_and(|tab| matches!(tab.phase, Phase::Card(Card::Missing)));
        if missing {
            self.begin(cx);
        }
    }
}

/// For the log, which gets no text of the program's.
fn how_text(how: &Ended) -> &'static str {
    match how {
        Ended::Closed => "closed",
        Ended::Crashed => "crashed",
        _ => "the hidden desktop stopped",
    }
}
