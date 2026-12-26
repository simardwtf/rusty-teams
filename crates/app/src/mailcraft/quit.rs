//! MailCraft's part of a quit: `crate::quit` hands over here right before it quits. MailCraft in
//! the tab is asked to close and gets the time it needs to save; Teams quits when it has gone. If
//! that takes a moment the tab comes up with a bar, since MailCraft may be asking something.
//!
//! One quit is one request to close. After a save that failed MailCraft gives in to the next
//! request and leaves without saving, so while one is open, and the user has not gone on using
//! MailCraft, no other is sent, however often Teams is told to quit. A quit that does not come
//! through here (an update, a crash) leaves the asking and waiting to the hidden desktop.

use std::time::Duration;

use gpui_kit::*;

use super::service::{MailCraft, MailCraftService};
use super::tab::Tab;

/// Closing usually takes less than this, and then nothing needs to be said.
const QUIET: Duration = Duration::from_millis(1500);

/// Where a quit stands with MailCraft.
pub(super) enum Quitting {
    No,
    /// `told`: the tab says so.
    Waits {
        told: bool,
        _tell: Task<()>,
    },
    /// The user does not wait: the hidden desktop goes on doing that. Good for this quit only,
    /// see [`cancelled`] and [`MailCraft::quit_waits`].
    Now,
}

/// Takes over a quit that is about to happen. True while Teams has to wait: the quit goes on by
/// itself when MailCraft has gone.
pub fn ask_before_quit(cx: &mut App) -> bool {
    MailCraftService::get(cx)
        .is_some_and(|mailcraft| mailcraft.update(cx, |mailcraft, cx| mailcraft.quit_waits(cx)))
}

/// Whether a quit now would not quit right away.
pub fn quit_would_ask(cx: &App) -> bool {
    MailCraftService::get(cx).is_some_and(|mailcraft| {
        mailcraft
            .read(cx)
            .tab()
            .is_some_and(|tab| tab.live() && !tab.quits_without_waiting())
    })
}

/// The user kept Teams open: MailCraft goes on being asked to close, but no quit waits for it.
pub fn cancelled(cx: &mut App) {
    if let Some(mailcraft) = MailCraftService::get(cx) {
        mailcraft.update(cx, |mailcraft, cx| {
            if let Some(tab) = &mut mailcraft.tab {
                tab.quitting = Quitting::No;
                cx.notify();
            }
        });
    }
}

impl Tab {
    /// "Quit now" holds until the user goes on using MailCraft after it: then a quit is a new one.
    /// What was done before it, such as answering MailCraft's question, does not count.
    fn quits_without_waiting(&self) -> bool {
        matches!(self.quitting, Quitting::Now) && !self.used()
    }
}

impl MailCraft {
    fn quit_waits(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(tab) = self.tab.as_mut().filter(|tab| tab.live()) else {
            return false;
        };
        if tab.quits_without_waiting() {
            return false;
        }
        match tab.quitting {
            Quitting::Waits { told, .. } => {
                tab.ask_to_close();
                if told {
                    self.show_quit_bar(cx);
                }
            }
            Quitting::No | Quitting::Now => {
                tab.ask_to_close();
                let tell = cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(QUIET).await;
                    this.update(cx, |this, cx| this.show_quit_bar(cx)).ok();
                });
                tab.quitting = Quitting::Waits {
                    told: false,
                    _tell: tell,
                };
            }
        }
        true
    }

    fn show_quit_bar(&mut self, cx: &mut Context<Self>) {
        if let Some(tab) = &mut self.tab
            && let Quitting::Waits { told, .. } = &mut tab.quitting
        {
            *told = true;
            self.bring_tab_to_front(cx);
            crate::main_window::show(cx);
        }
    }

    /// Whether the tab says that Teams quits when MailCraft has closed.
    pub fn quit_bar(&self) -> bool {
        self.tab()
            .is_some_and(|tab| matches!(tab.quitting, Quitting::Waits { told: true, .. }))
    }

    /// "Quit now": the hidden desktop goes on waiting for MailCraft by itself.
    pub fn quit_without_waiting(&mut self, cx: &mut Context<Self>) {
        if let Some(tab) = &mut self.tab
            && matches!(tab.quitting, Quitting::Waits { .. })
        {
            tab.quitting = Quitting::Now;
            tab.watch_for_use();
            let go_on = tab.go_on;
            cx.notify();
            cx.defer(go_on);
        }
    }

    /// "Don't quit": only the wish to quit goes. MailCraft was asked to close and may still do it.
    pub fn stay(&mut self, cx: &mut Context<Self>) {
        if self.quit_bar() {
            // Comes back to `cancelled`.
            cx.defer(crate::quit::cancel);
        }
    }

    /// MailCraft has gone: a quit that waited for that goes on, and "Quit now" is not about the
    /// next MailCraft.
    pub(super) fn quit_goes_on(&mut self, cx: &mut Context<Self>) {
        if let Some(tab) = &mut self.tab
            && let Quitting::Waits { .. } = std::mem::replace(&mut tab.quitting, Quitting::No)
        {
            let go_on = tab.go_on;
            cx.defer(go_on);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::time::Duration;

    use ::surface::{Ended, Event};
    use gpui_kit::component::WindowExt as _;
    use gpui_kit::{
        AnyWindowHandle, Entity, MouseButton, TestAppContext, VisualTestContext, WindowHandle,
        point, px,
    };
    use mailcraft_link::lock::Holder;

    use super::super::MailCraftPanel;
    use super::super::panel::PAGE_TAG;
    use super::super::service::MailCraft;
    use super::super::tab_tests::{Bed, held, picture};
    use super::{ask_before_quit, quit_would_ask};
    use crate::app_state::AppState;
    use crate::layout_guard::frames::{collect, gallery_call, mount_prepared};
    use crate::omp::QuitPhase;
    use crate::views::shell::AppShell;

    thread_local! {
        /// How often the quit went on past MailCraft.
        static QUITS: Cell<usize> = const { Cell::new(0) };
    }

    /// MailCraft runs in the tab of a window, and a quit that goes on is counted.
    fn running(cx: &mut TestAppContext) -> (Bed, WindowHandle<MailCraftPanel>) {
        QUITS.set(0);
        let bed = Bed::new(cx);
        let window = bed.window(true, cx);
        bed.program_says(picture(), cx);
        bed.act(cx, |mailcraft, _| {
            mailcraft.take_front();
            mailcraft.tab.as_mut().unwrap().go_on = |cx| {
                if !ask_before_quit(cx) {
                    QUITS.set(QUITS.get() + 1);
                }
            };
        });
        (bed, window)
    }

    fn quit(cx: &mut TestAppContext) -> bool {
        let waits = cx.update(ask_before_quit);
        cx.run_until_parked();
        waits
    }

    fn bar(bed: &Bed, cx: &TestAppContext) -> bool {
        bed.mailcraft
            .read_with(cx, |mailcraft, _| mailcraft.quit_bar())
    }

    fn pass(time: Duration, cx: &mut TestAppContext) {
        cx.executor().advance_clock(time);
        cx.run_until_parked();
    }

    #[gpui_kit::test]
    fn quitting_asks_and_waits(cx: &mut TestAppContext) {
        let (bed, _) = running(cx);
        assert!(cx.update(|cx| quit_would_ask(cx)));
        assert!(quit(cx));
        assert_eq!(bed.engine.program().close_requests(), 1);
        assert_eq!(QUITS.get(), 0);
        bed.program_says(Event::Gone(Ended::Closed), cx);
        assert_eq!(QUITS.get(), 1);
        assert!(!bar(&bed, cx), "it was quick: nothing to say");
        assert!(!cx.update(|cx| quit_would_ask(cx)));
    }

    #[gpui_kit::test]
    fn after_1500_ms_the_tab_and_the_bar_show(cx: &mut TestAppContext) {
        let (bed, window) = running(cx);
        bed.show(&window, false, cx);
        assert!(quit(cx));
        pass(Duration::from_millis(1400), cx);
        let front = |cx: &mut TestAppContext| {
            bed.mailcraft
                .update(cx, |mailcraft, _| mailcraft.take_front())
        };
        assert!(!front(cx) && !bar(&bed, cx));
        pass(Duration::from_millis(200), cx);
        assert!(front(cx) && bar(&bed, cx));
        // However long it saves, it is waited for.
        pass(Duration::from_secs(3600), cx);
        assert_eq!((QUITS.get(), bed.engine.program().close_requests()), (0, 1));
        bed.program_says(Event::Gone(Ended::Closed), cx);
        assert_eq!(QUITS.get(), 1);
    }

    #[gpui_kit::test]
    fn quit_now_quits_and_leaves_the_rest_to_the_helper(cx: &mut TestAppContext) {
        let (bed, _) = running(cx);
        assert!(quit(cx));
        pass(Duration::from_secs(2), cx);
        bed.act(cx, MailCraft::quit_without_waiting);
        assert_eq!(QUITS.get(), 1);
        // MailCraft was asked once and is neither asked again nor ended.
        assert!(!quit(cx));
        assert_eq!(bed.engine.program().close_requests(), 1);
        assert!(bed.shows_page(cx));
    }

    /// "Quit now" is about one quit. When the user then keeps Teams open after all, or goes on
    /// using MailCraft, the next quit waits for it again.
    #[gpui_kit::test]
    fn quit_now_does_not_outlive_its_quit(cx: &mut TestAppContext) {
        let (bed, window) = running(cx);
        let program = bed.engine.program();
        let click_in_mailcraft = |cx: &mut TestAppContext| {
            let mut visual = VisualTestContext::from_window(window.into(), cx);
            visual.simulate_mouse_down(
                point(px(300.), px(300.)),
                MouseButton::Left,
                Default::default(),
            );
        };
        assert!(quit(cx));
        // MailCraft asked something and the user answered it. That is no new quit, and one
        // request more could make MailCraft leave without saving.
        click_in_mailcraft(cx);
        bed.act(cx, MailCraft::quit_without_waiting);
        assert_eq!(QUITS.get(), 1);
        assert!(!quit(cx));
        assert_eq!(program.close_requests(), 1);
        // OMP's question or the one about a call was answered with Cancel.
        cx.update(crate::quit::cancel);
        assert!(quit(cx));
        assert_eq!(program.close_requests(), 2);
        bed.act(cx, MailCraft::quit_without_waiting);
        assert!(!quit(cx));
        // That question went away with its window, and the user went on with MailCraft.
        click_in_mailcraft(cx);
        assert!(quit(cx));
        assert_eq!(program.close_requests(), 3);
        // Another MailCraft was never asked, so a quit waits for it.
        bed.act(cx, MailCraft::quit_without_waiting);
        bed.program_says(Event::Gone(Ended::Closed), cx);
        bed.act(cx, MailCraft::open_again);
        assert!(quit(cx));
        assert_eq!(bed.engine.program().close_requests(), 1);
    }

    #[gpui_kit::test]
    fn dont_quit_keeps_teams_and_the_tab(cx: &mut TestAppContext) {
        let (bed, _) = running(cx);
        assert!(quit(cx));
        pass(Duration::from_secs(2), cx);
        bed.act(cx, MailCraft::stay);
        assert!(bed.shows_page(cx) && !bar(&bed, cx));
        // MailCraft closes after all: Teams stays, and the tab says so.
        bed.program_says(Event::Gone(Ended::Closed), cx);
        assert_eq!(QUITS.get(), 0);
        assert!(!bed.shows_page(cx));
        bed.act(cx, MailCraft::open_again);
        assert_eq!(bed.engine.started(), 2);
    }

    #[gpui_kit::test]
    fn a_second_quit_does_not_ask_twice(cx: &mut TestAppContext) {
        let (bed, window) = running(cx);
        let program = bed.engine.program();
        for _ in 0..3 {
            assert!(quit(cx));
            pass(Duration::from_secs(2), cx);
        }
        assert_eq!(program.close_requests(), 1);
        // Not after "Don't quit" either, while MailCraft was not used since: a request to close
        // is still open there.
        bed.act(cx, MailCraft::stay);
        let mut visual = VisualTestContext::from_window(window.into(), cx);
        visual.simulate_mouse_move(point(px(300.), px(300.)), None, Default::default());
        assert!(quit(cx));
        assert_eq!(program.close_requests(), 1);
        bed.act(cx, MailCraft::stay);
        // The user went on with it, so this quit is a new one.
        let mut visual = VisualTestContext::from_window(window.into(), cx);
        visual.simulate_mouse_down(
            point(px(300.), px(300.)),
            MouseButton::Left,
            Default::default(),
        );
        assert!(quit(cx));
        assert_eq!(program.close_requests(), 2);
    }

    /// The hidden desktop is on its way up: MailCraft may already read the mailbox.
    #[gpui_kit::test]
    fn a_start_under_way_is_waited_for_and_then_asked(cx: &mut TestAppContext) {
        let bed = Bed::new(cx);
        let (go, gate) = tokio::sync::oneshot::channel();
        bed.engine.hold_next_start(gate);
        bed.window(true, cx);
        assert!(quit(cx));
        assert_eq!(bed.engine.program().close_requests(), 0);
        go.send(()).unwrap();
        cx.run_until_parked();
        assert_eq!(bed.engine.program().close_requests(), 1);
    }

    /// The whole window with MailCraft running in its tab.
    fn app(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<AppState>, Bed) {
        let bed = Cell::new(None);
        let (window, state) = mount_prepared(cx, false, |state, cx| {
            bed.set(Some(Bed::install(state.read(cx).store.clone(), |_| {}, cx)));
        });
        let bed = bed.take().unwrap();
        cx.run_until_parked();
        bed.act(cx, |mailcraft, cx| mailcraft.start(cx));
        let mut visual = VisualTestContext::from_window(window, cx);
        collect(&mut visual, Some(PAGE_TAG));
        (window, state, bed)
    }

    fn request(cx: &mut TestAppContext) {
        cx.update(|cx| crate::quit::request(crate::quit::QuitFrom::MainWindow, cx));
        cx.run_until_parked();
    }

    /// Waits for OMP's part, which runs on threads of its own.
    #[cfg(unix)]
    fn quits_soon(cx: &mut TestAppContext) {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while crate::quit::quits() == 0 {
            assert!(std::time::Instant::now() < deadline, "Teams never quit");
            std::thread::sleep(Duration::from_millis(20));
            cx.run_until_parked();
        }
    }

    #[cfg(unix)]
    fn omp(cx: &TestAppContext) -> Entity<crate::omp::OmpWorkspace> {
        cx.read(crate::omp::workspace)
            .expect("the window made OMP's workspace")
    }

    /// The call is asked about, then OMP's running turn, once; then MailCraft closes, and only
    /// then does OMP, before Teams goes.
    #[cfg(unix)]
    #[gpui_kit::test]
    fn it_comes_after_omp_and_after_a_call(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let (window, state, bed) = app(cx);
        cx.update(|cx| crate::main_window::install(move |_| Some(window), cx));
        let program = bed.engine.program();
        let dir = tempfile::tempdir().unwrap();
        let omp = omp(cx);
        let host = omp.update(cx, |omp, _| crate::omp::give_host(omp, dir.path(), true));
        let answer = |stop: bool, cx: &mut TestAppContext| {
            cx.update(|cx| crate::omp::answer_for_test(stop, cx));
            cx.run_until_parked();
        };
        // During a call its question comes first, and nobody else is asked.
        call_begins(&state, cx);
        request(cx);
        assert!(omp.read_with(cx, |omp, _| omp.quit == QuitPhase::Idle));
        window
            .update(cx, |_, window, cx| window.close_dialog(cx))
            .unwrap();
        state.update(cx, |state, _| state.call = None);
        cx.update(crate::quit::cancel);
        // Cancel on OMP's question: MailCraft hears nothing of it.
        request(cx);
        assert!(omp.read_with(cx, |omp, _| omp.quit == QuitPhase::Asking));
        answer(false, cx);
        assert_eq!(program.close_requests(), 0);
        // "Stop and quit" closes nothing yet: MailCraft may keep Teams open.
        request(cx);
        assert!(dialog_open(window, cx));
        answer(true, cx);
        assert_eq!(program.close_requests(), 1);
        assert_eq!(omp.read_with(cx, |omp, _| omp.running_turns()), 1);
        assert!(crate::omp::takes_session(&host, dir.path()).is_ok());
        // Another quit meanwhile, and MailCraft's end: the answer still holds.
        request(cx);
        assert!(!dialog_open(window, cx));
        bed.program_says(Event::Gone(Ended::Closed), cx);
        assert!(!dialog_open(window, cx));
        quits_soon(cx);
        assert!(omp.read_with(cx, |omp, _| omp.quit == QuitPhase::Done));
        assert!(crate::omp::takes_session(&host, dir.path()).is_err());
        assert_eq!(program.close_requests(), 1);
    }

    #[cfg(unix)]
    #[gpui_kit::test]
    fn dont_quit_leaves_omp_as_it_was(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let (window, _state, bed) = app(cx);
        cx.update(|cx| crate::main_window::install(move |_| Some(window), cx));
        let dir = tempfile::tempdir().unwrap();
        let omp = omp(cx);
        let host = omp.update(cx, |omp, _| crate::omp::give_host(omp, dir.path(), true));
        request(cx);
        cx.update(|cx| crate::omp::answer_for_test(true, cx));
        cx.run_until_parked();
        pass(Duration::from_secs(2), cx);
        assert!(bar(&bed, cx));
        bed.act(cx, MailCraft::stay);
        assert_eq!(omp.read_with(cx, |omp, _| omp.running_turns()), 1);
        assert!(crate::omp::takes_session(&host, dir.path()).is_ok());
        assert_eq!(crate::quit::quits(), 0);
        // The answer was for that quit: the next one asks about the turn again.
        request(cx);
        assert!(dialog_open(window, cx));
        cx.update(|cx| crate::omp::answer_for_test(false, cx));
        crate::runtime::handle().block_on(host.shutdown(true));
    }

    fn dialog_open(window: AnyWindowHandle, cx: &mut TestAppContext) -> bool {
        window
            .update(cx, |_, window, cx| window.has_active_dialog(cx))
            .unwrap()
    }

    fn call_begins(state: &Entity<AppState>, cx: &mut TestAppContext) {
        state.update(cx, |state, _| state.call = Some(gallery_call()));
    }

    #[gpui_kit::test]
    fn the_quit_goes_through_once_mailcraft_has_gone(cx: &mut TestAppContext) {
        let (_window, _state, bed) = app(cx);
        request(cx);
        assert_eq!(crate::quit::quits(), 0);
        bed.program_says(Event::Gone(Ended::Closed), cx);
        assert_eq!(crate::quit::quits(), 1);
    }

    /// MailCraft takes long to save and the user answers a call meanwhile: the quit asks about
    /// the call, as any quit does, instead of cutting it off.
    #[gpui_kit::test]
    fn a_call_begun_while_a_quit_waits_is_asked_about(cx: &mut TestAppContext) {
        let (window, state, bed) = app(cx);
        cx.update(|cx| crate::main_window::install(move |_| Some(window), cx));
        request(cx);
        call_begins(&state, cx);
        bed.program_says(Event::Gone(Ended::Closed), cx);
        assert_eq!(crate::quit::quits(), 0);
        assert!(dialog_open(window, cx));
    }

    /// The same when the quit itself began with hanging up another call.
    #[gpui_kit::test]
    fn a_call_begun_after_hang_up_and_quit_is_asked_about(cx: &mut TestAppContext) {
        let (window, state, bed) = app(cx);
        cx.update(|cx| crate::main_window::install(move |_| Some(window), cx));
        cx.update(|cx| crate::quit::hang_up_for_test(state.clone(), cx));
        cx.run_until_parked();
        assert_eq!(bed.engine.program().close_requests(), 1);
        call_begins(&state, cx);
        bed.program_says(Event::Gone(Ended::Closed), cx);
        assert_eq!(crate::quit::quits(), 0);
        assert!(dialog_open(window, cx));
    }

    /// The tray raises the main window when a quit would ask something. Waiting for MailCraft is
    /// no question, and nothing shows before the bar does.
    #[gpui_kit::test]
    fn a_quit_that_only_waits_for_mailcraft_raises_no_window(cx: &mut TestAppContext) {
        let (_window, _state, _bed) = app(cx);
        assert!(cx.update(|cx| quit_would_ask(cx)));
        assert!(!cx.update(|cx| crate::views::app_hooks::quit_would_ask(cx)));
    }

    // Only these two close the window into the tray; Windows hides it.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[gpui_kit::test]
    fn closing_into_the_tray_asks_nothing(cx: &mut TestAppContext) {
        let (window, _state, bed) = app(cx);
        cx.update(|cx| crate::main_window::install(move |_| Some(window), cx));
        let shell = window
            .update(cx, |root, _, cx| {
                root.downcast::<gpui_kit::component::Root>()
                    .ok()
                    .and_then(|root| root.read(cx).view().clone().downcast::<AppShell>().ok())
            })
            .unwrap()
            .expect("the shell is the window's view");
        let closes = |cx: &mut TestAppContext| {
            let closes = window
                .update(cx, |_, window, cx| {
                    shell.update(cx, |shell, cx| shell.may_close(window, cx))
                })
                .unwrap();
            cx.run_until_parked();
            closes
        };
        cx.update(crate::main_window::mark_hiding);
        assert!(closes(cx), "into the tray");
        assert_eq!(bed.engine.program().close_requests(), 0);
        // Without a tray the close is a quit, and that waits.
        cx.update(|cx| crate::main_window::install(move |_| Some(window), cx));
        assert!(!closes(cx));
        assert_eq!(bed.engine.program().close_requests(), 1);
    }

    #[gpui_kit::test]
    fn without_a_running_program_nothing_changes(cx: &mut TestAppContext) {
        assert!(!quit(cx), "no MailCraft at all");
        let bed = Bed::new(cx);
        assert!(!quit(cx), "never opened");
        bed.world.hold(Some(held(10, Holder::MailCraft)));
        bed.window(true, cx);
        assert!(!cx.update(|cx| quit_would_ask(cx)));
        assert!(!quit(cx), "open in its own window, which stays");
        assert_eq!(bed.world.see(|out| (out.quits, out.ended.len())), (0, 0));
    }
}
