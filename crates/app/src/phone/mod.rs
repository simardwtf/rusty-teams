mod composer;
mod conversation_list;
mod new_message_dialog;
mod panel;
mod setup_card;
mod thread_view;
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
}

impl PhoneHub {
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

// AppShell is constructed at startup, and again on org switches and tray reopens.
fn install(demo: bool, cx: &mut App) -> Entity<PhoneHub> {
    if cx.has_global::<PhoneGlobal>() {
        return hub(cx);
    }
    let (commands, rx) = mpsc::unbounded_channel();
    let (updates, mut views) = watch::channel(Snapshot::initial());
    app_base::runtime::handle().spawn(worker::run(demo, rx, updates));
    let entity = cx.new(|cx: &mut Context<PhoneHub>| {
        cx.spawn(async move |this, cx| {
            while views.changed().await.is_ok() {
                let next = views.borrow_and_update().clone();
                if this.update(cx, |hub, cx| {
                    hub.view = next;
                    cx.notify();
                }).is_err() { break; }
            }
        }).detach();
        PhoneHub { view: Snapshot::initial(), commands }
    });
    cx.set_global(PhoneGlobal(entity.clone()));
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
