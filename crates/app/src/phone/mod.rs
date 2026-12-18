mod call_bar;
mod call_history;
mod composer;
mod conversation_list;
mod dial_pad;
mod incoming_call;
mod new_message_dialog;
mod panel;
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

use gpui_kit::*;
use tokio::sync::{mpsc, watch};
use worker::{Command, Snapshot};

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

    pub(crate) fn unread(&self) -> usize {
        self.view.model.total_unread() as usize
    }

    fn request(&self, command: Command) {
        let _ = self.commands.send(command);
    }
}

pub(crate) fn hub(cx: &App) -> Entity<PhoneHub> {
    cx.global::<PhoneGlobal>().0.clone()
}

/// A phone call is up or ringing, for "mute notifications during calls".
pub(crate) fn call_active(cx: &App) -> bool {
    cx.try_global::<PhoneGlobal>().is_some_and(|global| {
        let live = &global.0.read(cx).view.live;
        state::phone::notify::phone_in_call(live.iter().map(|call| &call.row))
    })
}

#[cfg(not(test))]
fn start(
    demo: bool,
    commands: mpsc::UnboundedReceiver<Command>,
    updates: watch::Sender<Snapshot>,
) -> Snapshot {
    app_base::runtime::handle().spawn(worker::run(demo, commands, updates));
    Snapshot::initial()
}

// Layout tests run on GPUI's deterministic scheduler, which the runtime's threads must never wake.
#[cfg(test)]
fn start(_: bool, _: mpsc::UnboundedReceiver<Command>, _: watch::Sender<Snapshot>) -> Snapshot {
    worker::demo_snapshot()
}

// AppShell is constructed at startup, and again on org switches and tray reopens.
pub(crate) fn install(demo: bool, cx: &mut App) -> Entity<PhoneHub> {
    if cx.has_global::<PhoneGlobal>() {
        return hub(cx);
    }
    let (commands, rx) = mpsc::unbounded_channel();
    let (updates, mut views) = watch::channel(Snapshot::initial());
    let initial = start(demo, rx, updates);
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
    cx.set_global(PhoneGlobal(entity.clone()));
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

fn peer_label(peer: &phone_core::SmsPeer) -> String {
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui_kit::{AppContext as _, TestAppContext};

    use super::{PhoneGlobal, PhoneHub, call_active};
    use crate::phone::worker::demo_snapshot;

    #[gpui_kit::test]
    fn call_active_follows_the_live_calls(cx: &mut TestAppContext) {
        cx.update(|cx| assert!(!call_active(cx), "no phone global, no call"));
        let (commands, _sent) = tokio::sync::mpsc::unbounded_channel();
        let view = demo_snapshot();
        assert!(!view.live.is_empty(), "the demo has a ringing call");
        let hub = cx.update(|cx| cx.new(|_| PhoneHub::new(view, commands)));
        cx.update(|cx| cx.set_global(PhoneGlobal(hub.clone())));
        cx.update(|cx| assert!(call_active(cx)));
        cx.update(|cx| hub.update(cx, |hub, _| hub.view.live = Arc::default()));
        cx.update(|cx| assert!(!call_active(cx)));
    }

    #[test]
    fn call_clock_counts_minutes_then_hours() {
        assert_eq!(super::clock(-3), "0:00");
        assert_eq!(super::clock(65), "1:05");
        assert_eq!(super::clock(3_725), "1:02:05");
    }
}
