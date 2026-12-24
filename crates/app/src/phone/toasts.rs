//! Desktop toasts for new SMS and ringing calls (spec 7.2, 7.3) on the phone's own notification
//! connection, so the notification center keeps its own. Linux only, like the center's desktop
//! notifications; `--demo` publishes nothing.
//!
//! Which toasts show follows the Teams rules (`state::phone::notify`); the ringing row in the
//! call strip is drawn from the call list and never depends on them.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use chrono::Utc;
use gpui_kit::*;
use phone_store::ConversationId;
use state::notify::rules::{Environment, in_call};
use state::notify::stack::MESSAGE_DURATION;
use state::notify::{DesktopPayload, RingLabels, settings};
use state::phone::notify::{
    RingReply, SmsLabels, phone_in_call, ring_reply, ring_toast, ringing, sms_alert, sms_toast_for,
};

use super::{PhoneHub, Snapshot, call_title, incoming_call};
use crate::app_state::{AppHandle, AppState};
use crate::data::{self, PresenceKind};
use crate::i18n::tr;
use crate::notify::platform::{self, BusNotification, DesktopNotifications, NotificationEvent};

/// Longest wait between two looks at the desktop's answers; clicks wake the loop at once.
const IDLE: Duration = Duration::from_secs(60);

/// An SMS toast on screen; further SMS in the same conversation replace it.
struct Shown {
    conv: ConversationId,
    payload: DesktopPayload,
    count: u32,
    until: Instant,
}

#[derive(Default)]
pub(super) struct Toasts {
    desktop: Option<DesktopNotifications>,
    /// The last arrival looked at.
    seen: u64,
    sms: Vec<Shown>,
    rings: Vec<DesktopPayload>,
    /// Ring toasts published last time, closed once their call stops ringing.
    ringing: HashSet<String>,
    /// Ring toasts answered, declined or clicked on the desktop; kept off until the call stops
    /// ringing.
    acted: HashSet<String>,
    close: Vec<String>,
}

impl Toasts {
    /// Shows toasts for the arrivals not seen yet and for the ringing calls of `view`.
    pub(super) fn on_view(&mut self, view: &Snapshot, cx: &App) {
        let Some(app) = cx.try_global::<AppHandle>() else {
            return;
        };
        let state = app.0.read(cx);
        let environment = environment(state, view);
        let now = Instant::now();
        self.sms.retain(|shown| shown.until > now);
        let fresh: Vec<_> = view
            .arrivals
            .iter()
            .filter(|arrival| arrival.seq > self.seen)
            .collect();
        if let Some(last) = fresh.last() {
            self.seen = last.seq;
            let mut settings = settings::load(&state.store);
            settings.account = state.account_chat_settings().notifications;
            let labels = SmsLabels {
                new_sms: tr("phone.notify.new_sms"),
            };
            for arrival in fresh {
                let Some(conv) = view
                    .model
                    .conversations()
                    .iter()
                    .find(|conv| conv.id == arrival.conv)
                else {
                    continue;
                };
                let foreground = Environment {
                    chat_in_foreground: arrival.on_screen,
                    ..environment
                };
                if !sms_alert(&settings, foreground).toast {
                    continue;
                }
                let payload = sms_toast_for(conv, arrival.text.as_deref(), &labels);
                let until = now + MESSAGE_DURATION;
                match self.sms.iter_mut().find(|shown| shown.conv == arrival.conv) {
                    Some(shown) => {
                        shown.payload = payload;
                        shown.count += 1;
                        shown.until = until;
                    }
                    None => self.sms.push(Shown {
                        conv: arrival.conv,
                        payload,
                        count: 1,
                        until,
                    }),
                }
            }
        }
        let labels = RingLabels {
            decline: tr("phone.calls.decline"),
            accept: tr("phone.calls.answer"),
            audio: tr("phone.calls.answer"),
            video: String::new(),
        };
        let subtitle = tr("phone.calls.incoming_call_open");
        self.rings = view
            .live
            .iter()
            .filter(|call| ringing(&call.row, environment).toast)
            .map(|call| ring_toast(&call.row, &call_title(view, &call.peer), &subtitle, &labels))
            .collect();
        let rings = &self.rings;
        self.acted
            .retain(|key| rings.iter().any(|ring| ring.replace_key == *key));
        let acted = &self.acted;
        self.rings.retain(|ring| !acted.contains(&ring.replace_key));
        self.publish();
    }

    /// Answer, Decline or a click on the toast itself, since the last look.
    pub(super) fn poll(&mut self) -> Vec<RingReply> {
        let Some(desktop) = &self.desktop else {
            return Vec::new();
        };
        let mut replies = Vec::new();
        for event in desktop.poll() {
            if let NotificationEvent::Action {
                logical_key,
                action_id,
            } = event
                && let Some(reply) = ring_reply(&logical_key, &action_id)
            {
                self.rings.retain(|ring| ring.replace_key != logical_key);
                self.close.push(logical_key.clone());
                self.acted.insert(logical_key);
                replies.push(reply);
            }
        }
        if !replies.is_empty() {
            self.publish();
        }
        replies
    }

    fn publish(&mut self) {
        if self
            .desktop
            .as_ref()
            .is_some_and(DesktopNotifications::failed)
        {
            self.desktop = None;
        }
        let Some(desktop) = &self.desktop else {
            return;
        };
        let rings: HashSet<String> = self
            .rings
            .iter()
            .map(|ring| ring.replace_key.clone())
            .collect();
        let mut close = std::mem::take(&mut self.close);
        close.extend(self.ringing.difference(&rings).cloned());
        let visible = self
            .sms
            .iter()
            .map(|shown| bus(shown.payload.clone(), Some(shown.count)))
            .chain(self.rings.iter().map(|ring| bus(ring.clone(), None)))
            .collect();
        desktop.sync(visible, close, Vec::new());
        self.ringing = rings;
    }
}

/// Starts the desktop connection and the loop that routes toast buttons to the calls.
pub(super) fn listen(hub: &Entity<PhoneHub>, cx: &mut App) {
    let (waker, mut wakes) = app_base::notify::wake::channel();
    let Some(desktop) = DesktopNotifications::start(waker) else {
        return;
    };
    hub.update(cx, |hub, _| hub.toasts.desktop = Some(desktop));
    let hub = hub.downgrade();
    cx.spawn(async move |cx| {
        loop {
            let timer = cx.background_executor().timer(IDLE);
            wakes.sleep_or_wake(timer).await;
            let routed = hub.update(cx, |hub, cx| {
                for reply in hub.toasts.poll() {
                    incoming_call::reply_from_toast(hub, reply, cx);
                }
            });
            if routed.is_err() {
                break;
            }
        }
    })
    .detach();
}

/// Phone toasts are routed by their replace key, which carries the conversation or call id.
fn bus(payload: DesktopPayload, message_count: Option<u32>) -> BusNotification {
    BusNotification {
        logical_key: payload.replace_key.clone(),
        message_count,
        replace_key: payload.replace_key,
        summary: payload.summary,
        body: payload.body,
        actions: payload
            .actions
            .into_iter()
            .map(|action| (action.id.to_owned(), action.label))
            .collect(),
        timeout_ms: payload.timeout_ms,
        urgency: payload.urgency as u8,
        category: payload.category.to_owned(),
        image: None,
    }
}

/// The notification center's environment for a toast, with phone calls counted as calls. Mirrors
/// `NotificationCenter::environment` in `crate::notify::center`; keep the two in step.
fn environment(state: &AppState, view: &Snapshot) -> Environment {
    let me = state.directory.me.as_ref();
    let presence = me.map_or(PresenceKind::Unknown, |me| {
        state.directory.presence_of(&me.user_id).kind()
    });
    let server_in_call = match (state.engine.as_ref(), me) {
        (Some(engine), Some(me)) => data::in_call(engine, &me.user_id),
        _ => false,
    };
    let native_call = state.call.as_ref().map(|call| &call.model);
    Environment {
        chat_in_foreground: false,
        system_quiet: platform::system_quiet(),
        own_do_not_disturb: presence == PresenceKind::DoNotDisturb,
        paused: state.notifications_paused(Utc::now()),
        own_busy: presence == PresenceKind::Busy,
        in_call: in_call(server_in_call, native_call)
            || phone_in_call(view.live.iter().map(|call| &call.row)),
    }
}
