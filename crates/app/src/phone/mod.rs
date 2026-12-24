mod account_picker;
mod call_bar;
mod call_history;
mod call_strip;
mod composer;
mod conversation_list;
mod dial_pad;
mod incoming_call;
mod new_message_dialog;
mod panel;
mod settings_page;
mod setup_card;
mod thread_view;
#[cfg(target_os = "linux")]
#[cfg_attr(
    test,
    allow(dead_code, reason = "layout tests never open the desktop connection")
)]
mod toasts;
#[cfg_attr(
    test,
    allow(
        dead_code,
        reason = "layout tests use demo_snapshot, not the running worker"
    )
)]
mod worker;

use app_widgets::views::app_hooks::{self, PhoneStatus};
use gpui_kit::*;
use state::phone::settings::PhoneSettings;
use std::sync::{Mutex, PoisonError};
use tokio::sync::{mpsc, oneshot, watch};
use worker::{ChoiceEdit, Choices, Command, Snapshot};

pub use call_strip::CallStrip;
pub use panel::{PhonePanel, PhonePanelEvent};

struct PhoneGlobal(Entity<PhoneHub>);
impl Global for PhoneGlobal {}

pub(crate) struct PhoneHub {
    view: Snapshot,
    commands: mpsc::UnboundedSender<Command>,
    #[cfg(target_os = "linux")]
    toasts: toasts::Toasts,
}

impl PhoneHub {
    fn new(view: Snapshot, commands: mpsc::UnboundedSender<Command>) -> Self {
        Self {
            view,
            commands,
            #[cfg(target_os = "linux")]
            toasts: Default::default(),
        }
    }

    /// A hub with an account email, for settings tests. No worker is running.
    #[cfg(test)]
    pub(crate) fn test_hub(email: &str, cx: &mut App) -> Entity<Self> {
        let (commands, _) = mpsc::unbounded_channel();
        let mut view = worker::Snapshot::initial();
        view.email = email.to_owned();
        cx.new(|_| Self::new(view, commands))
    }

    fn unread(&self) -> usize {
        self.view.model.total_unread() as usize
    }

    fn request(&self, command: Command) {
        let _ = self.commands.send(command);
    }
}

fn hub(cx: &App) -> Entity<PhoneHub> {
    cx.global::<PhoneGlobal>().0.clone()
}

/// The Phone page of the settings dialog, when the app installed the hub.
pub(crate) fn settings_page(window: &mut Window, cx: &mut App) -> Option<AnyView> {
    let hub = cx.try_global::<PhoneGlobal>()?.0.clone();
    let page = cx.new(|cx| settings_page::PhoneView::new(hub, window, cx));
    Some(page.into())
}

/// What the Settings page asks of the phone worker; each answers when the worker is done.
pub(crate) type Done<T = ()> = oneshot::Receiver<Result<T, &'static str>>;

impl PhoneHub {
    pub(crate) fn settings(&self) -> &PhoneSettings {
        &self.view.settings
    }

    /// The VoIP.ms login the account was set up with; empty when none is.
    pub(crate) fn email(&self) -> &str {
        &self.view.email
    }

    /// Everyone with a conversation and the name given to them, one entry per peer.
    pub(crate) fn contacts(&self) -> Vec<(phone_core::SmsPeer, Option<String>)> {
        let mut seen = std::collections::HashSet::new();
        self.view
            .model
            .conversations()
            .iter()
            .filter(|row| seen.insert(row.peer.clone()))
            .map(|row| (row.peer.clone(), row.alias.clone()))
            .collect()
    }

    pub(crate) fn save_settings(&self, settings: PhoneSettings) -> Done {
        let (done, answer) = oneshot::channel();
        self.request(Command::Settings(settings, done));
        answer
    }

    /// The new API password goes to the keyring and the sync starts over with it.
    pub(crate) fn replace_api_password(
        &self,
        password: phone_core::Secret,
    ) -> oneshot::Receiver<()> {
        let (done, answer) = oneshot::channel();
        self.request(Command::Save(self.view.email.clone(), password, done));
        answer
    }

    pub(crate) fn replace_sip_password(&self, password: phone_core::Secret) -> Done {
        let (done, answer) = oneshot::channel();
        self.request(Command::ReplaceSip(password, done));
        answer
    }

    pub(crate) fn remove_account(&self) -> Done {
        let (done, answer) = oneshot::channel();
        self.request(Command::Remove(done));
        answer
    }

    pub(crate) fn set_alias(&self, peer: phone_core::SmsPeer, name: String) -> Done {
        let (done, answer) = oneshot::channel();
        self.request(Command::Alias(peer, name, done));
        answer
    }

    /// Sets one account choice on the worker's own settings.
    pub(crate) fn choose(&self, edit: ChoiceEdit) -> Done {
        let (done, answer) = oneshot::channel();
        self.request(Command::Choose(edit, done));
        answer
    }

    /// The provider's sub accounts, number routes and SIP servers.
    pub(crate) fn choices(&self) -> Done<Choices> {
        let (done, answer) = oneshot::channel();
        self.request(Command::Choices(done));
        answer
    }
}

/// Makes `hub` the app's phone hub. The rail and the notifications are in crates below the app:
/// they get the unread count and "in a call" through a global.
fn share(hub: Entity<PhoneHub>, cx: &mut App) {
    publish_status(&hub, cx);
    cx.observe(&hub, |hub, cx| publish_status(&hub, cx))
        .detach();
    cx.set_global(PhoneGlobal(hub));
}

fn publish_status(hub: &Entity<PhoneHub>, cx: &mut App) {
    let hub = hub.read(cx);
    let status = PhoneStatus {
        unread: hub.unread(),
        call_active: state::phone::notify::phone_in_call(
            hub.view.live.iter().map(|call| &call.row),
        ),
    };
    if status != app_hooks::phone_status(cx) {
        cx.set_global(status);
    }
}

#[cfg(not(test))]
fn start(
    demo: bool,
    commands: mpsc::UnboundedReceiver<Command>,
    updates: watch::Sender<Snapshot>,
) -> Snapshot {
    let worker = app_base::runtime::handle().spawn(worker::run(demo, commands, updates));
    *WORKER.lock().unwrap_or_else(PoisonError::into_inner) = Some(worker);
    Snapshot::initial()
}

/// How long the app waits for the worker's goodbye when it ends.
pub(crate) const STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// The running worker, so the app can wait for its goodbye to the server before it ends.
static WORKER: Mutex<Option<tokio::task::JoinHandle<()>>> = Mutex::new(None);

/// Waits at most `timeout` for the worker to stop its calls after `Command::Quit`. baresip dies
/// with the app, so ending first would cut the goodbye and the other side would hear a dead line.
pub(crate) fn finish(timeout: std::time::Duration) {
    let worker = WORKER.lock().unwrap_or_else(PoisonError::into_inner).take();
    if let Some(worker) = worker {
        // The timeout future needs the runtime's timer, so it is built inside `block_on`.
        let _ = app_base::runtime::handle()
            .block_on(async move { tokio::time::timeout(timeout, worker).await });
    }
}

// Layout tests run on GPUI's deterministic scheduler, which the runtime's threads must never wake.
#[cfg(test)]
fn start(
    _: bool,
    commands: mpsc::UnboundedReceiver<Command>,
    _: watch::Sender<Snapshot>,
) -> Snapshot {
    SENT.set(Some(commands));
    worker::demo_snapshot()
}

#[cfg(test)]
thread_local! {
    /// What the demo hub of this test thread sent to the worker that never ran.
    static SENT: std::cell::RefCell<Option<mpsc::UnboundedReceiver<Command>>> = const {
        std::cell::RefCell::new(None)
    };
}

/// Layout tests: the call commands (call id, action) the demo hub sent since the last look.
#[cfg(test)]
pub(crate) fn take_sent_call_actions() -> Vec<(String, String)> {
    let mut sent = Vec::new();
    SENT.with_borrow_mut(|commands| {
        while let Some(Ok(command)) = commands.as_mut().map(|commands| commands.try_recv()) {
            if let Command::Calls(worker::CallCommand::Act(call, action, _)) = command {
                sent.push((call.as_str().to_owned(), format!("{action:?}")));
            }
        }
    });
    sent
}

// AppShell is constructed at startup, and again on org switches and tray reopens.
pub(crate) fn install(demo: bool, cx: &mut App) -> Entity<PhoneHub> {
    if cx.has_global::<PhoneGlobal>() {
        return hub(cx);
    }
    let (commands, rx) = mpsc::unbounded_channel();
    let (updates, mut views) = watch::channel(Snapshot::initial());
    // Sent from the quit hook, so the goodbye goes out before the graphics are torn down.
    let quit = commands.clone();
    let initial = start(demo, rx, updates);
    cx.on_app_quit(move |_| {
        let _ = quit.send(Command::Quit);
        // macOS: the event loop never returns there, so `main` never reaches `finish`.
        #[cfg(target_os = "macos")]
        finish(STOP_TIMEOUT);
        async {}
    })
    .detach();
    let entity = cx.new(|cx: &mut Context<PhoneHub>| {
        cx.spawn(async move |this, cx| {
            while views.changed().await.is_ok() {
                let next = views.borrow_and_update().clone();
                if this
                    .update(cx, |hub, cx| {
                        hub.view = next;
                        #[cfg(target_os = "linux")]
                        hub.toasts.on_view(&hub.view, cx);
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        PhoneHub::new(initial, commands)
    });
    share(entity.clone(), cx);
    #[cfg(all(target_os = "linux", not(test)))]
    if !demo {
        toasts::listen(&entity, cx);
    }
    entity
}

fn number_label(number: &phone_core::PhoneNumber) -> String {
    let e164 = number.as_e164();
    if e164.starts_with("+1") && e164.len() == 12 {
        format!("+1 {} {} {}", &e164[2..5], &e164[5..8], &e164[8..])
    } else {
        e164.to_owned()
    }
}

pub(crate) fn peer_label(peer: &phone_core::SmsPeer) -> String {
    match peer {
        phone_core::SmsPeer::Number(number) => number_label(number),
        phone_core::SmsPeer::Other(sender) => sender.clone(),
    }
}

/// A caller without a usable number or name; the call service stores it as `anonymous`.
fn is_anonymous(peer: &phone_core::SmsPeer) -> bool {
    matches!(peer, phone_core::SmsPeer::Other(name) if name.eq_ignore_ascii_case("anonymous"))
}

/// The name to show for a call: the contact alias when there is one, else the number.
fn call_title(view: &Snapshot, peer: &phone_core::SmsPeer) -> String {
    if is_anonymous(peer) {
        return crate::i18n::tr("phone.calls.anonymous");
    }
    view.model
        .conversations()
        .iter()
        .find(|row| &row.peer == peer)
        .and_then(|row| row.alias.clone())
        .unwrap_or_else(|| peer_label(peer))
}

/// `m:ss`, or `h:mm:ss` from an hour on.
fn clock(seconds: i64) -> String {
    let seconds = seconds.max(0);
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// Layout tests: the demo's ringing call as if answered, so the in-call bar shows.
#[cfg(test)]
pub(crate) fn answer_demo_call(cx: &mut App) {
    hub(cx).update(cx, |hub, cx| {
        let mut live = hub.view.live.to_vec();
        for call in &mut live {
            call.row.state = state::phone::call_model::CallState::Established {
                since: chrono::Utc::now(),
            };
        }
        hub.view.current = live.first().map(|call| call.row.id.clone());
        hub.view.live = live.into();
        cx.notify();
    });
}

/// Layout tests: the hub shows `answered` calls that are up (the first is the current one) and
/// `ringing` calls that ring, all of the demo's caller.
#[cfg(test)]
pub(crate) fn set_demo_calls(cx: &mut App, answered: usize, ringing: usize) {
    use state::phone::call_model::CallState;
    hub(cx).update(cx, |hub, cx| {
        let template = worker::demo_snapshot().live[0].clone();
        let live: Vec<_> = (0..answered + ringing)
            .map(|index| {
                let mut call = template.clone();
                call.row.id =
                    phone_sip::CallId::new(&format!("demo-call-{index}")).expect("a call id");
                call.row.state = if index < answered {
                    CallState::Established {
                        since: chrono::Utc::now(),
                    }
                } else {
                    CallState::Incoming
                };
                call
            })
            .collect();
        hub.view.current = (answered > 0).then(|| live[0].row.id.clone());
        hub.view.live = live.into();
        cx.notify();
    });
}

/// Layout tests: edits the settings the demo hub shows, as a worker snapshot would.
#[cfg(test)]
pub(crate) fn edit_demo_settings(cx: &mut App, edit: impl FnOnce(&mut PhoneSettings)) {
    hub(cx).update(cx, |hub, cx| {
        edit(&mut hub.view.settings);
        cx.notify();
    });
}

/// Layout tests: the demo's ringing call is over.
#[cfg(test)]
pub(crate) fn end_demo_calls(cx: &mut App) {
    hub(cx).update(cx, |hub, cx| {
        hub.view.live = Default::default();
        cx.notify();
    });
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui_kit::{AppContext as _, TestAppContext};

    use app_widgets::views::app_hooks::phone_status;

    use super::{PhoneHub, share};
    use crate::phone::worker::demo_snapshot;

    #[gpui_kit::test]
    fn the_shared_status_follows_the_hub(cx: &mut TestAppContext) {
        cx.update(|cx| assert!(!phone_status(cx).call_active, "no phone hub, no call"));
        let (commands, _sent) = tokio::sync::mpsc::unbounded_channel();
        let view = demo_snapshot();
        assert!(!view.live.is_empty(), "the demo has a ringing call");
        let hub = cx.update(|cx| cx.new(|_| PhoneHub::new(view, commands)));
        let unread = hub.read_with(cx, |hub, _| hub.unread());
        assert!(unread > 0, "the demo has unread messages");
        cx.update(|cx| share(hub.clone(), cx));
        cx.update(|cx| assert!(phone_status(cx).call_active));
        assert_eq!(cx.update(|cx| phone_status(cx).unread), unread);
        cx.update(|cx| {
            hub.update(cx, |hub, cx| {
                hub.view.live = Arc::default();
                cx.notify();
            })
        });
        cx.update(|cx| assert!(!phone_status(cx).call_active));
    }

    #[test]
    fn call_clock_counts_minutes_then_hours() {
        assert_eq!(super::clock(-3), "0:00");
        assert_eq!(super::clock(65), "1:05");
        assert_eq!(super::clock(3_725), "1:02:05");
    }
}

#[cfg(test)]
mod finish_tests {
    use std::time::{Duration, Instant};

    use super::{WORKER, finish};

    /// `finish` runs on the main thread, outside any runtime.
    #[test]
    fn finish_waits_for_the_worker_at_most_the_timeout() {
        let handle = app_base::runtime::handle();
        let timeout = Duration::from_millis(300);
        std::thread::spawn(move || {
            *WORKER.lock().unwrap() = Some(handle.spawn(async {}));
            std::thread::sleep(Duration::from_millis(100));
            let started = Instant::now();
            finish(timeout);
            assert!(
                started.elapsed() < timeout,
                "a finished worker returns at once"
            );

            *WORKER.lock().unwrap() = Some(handle.spawn(std::future::pending()));
            let started = Instant::now();
            finish(timeout);
            assert!(started.elapsed() >= timeout, "a hung worker is waited for");
            assert!(started.elapsed() < timeout * 5);
            finish(timeout);
        })
        .join()
        .unwrap();
    }
}
