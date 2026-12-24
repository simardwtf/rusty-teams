//! Phone notifications (spec 7.2, 7.3): desktop toasts for new SMS and ringing calls.
//!
//! SMS toasts go through the same rules as Teams chat toasts ([`decide`]): Do not disturb, the
//! system's quiet mode, paused notifications and "mute notifications during calls" (a phone call
//! counts as a call). The SMS text stays out of the toast unless the phone setting
//! [`PREVIEW_TEXT`] is on: SMS often carry one-time codes.
//!
//! A ringing call gets a toast with Answer and Decline for that call. Do not disturb, quiet mode
//! and paused notifications keep the toast away, never the ringing row of the call strip.
//!
//! Phone toasts are published on their own desktop connection and keyed by their replace key
//! (`phone-sms:<conversation>`, `phone-ring:<call id>`), so actions come back with the call id.

use chrono::{DateTime, Utc};
use phone_sip::CallId;
use phone_store::{ConversationId, ConversationRow, MessageStatus, PhoneStore};
use store::MessageImportance;

use super::call_model::{CallRow, CallState};
use super::model::conversation_title;
use crate::notify::rules::{
    ChannelSignals, ChatKind, ChatSignals, Decision, Environment, Incoming, Preview, Settings,
    decide,
};
use crate::notify::stack::MESSAGE_DURATION;
use crate::notify::{DesktopKey, DesktopPayload, RingLabels, Urgency, action, ring_payload};

pub use super::settings::PREVIEW_TEXT;
const SMS_KEY: &str = "phone-sms:";
const RING_KEY: &str = "phone-ring:";

/// Whether the stored [`PREVIEW_TEXT`] value turns the preview on.
pub fn preview_on(stored: Option<&str>) -> bool {
    stored == Some("true")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmsLabels {
    /// Shown instead of the text while the preview is off ("New SMS").
    pub new_sms: String,
}

/// The newest incoming SMS of a conversation worth a toast.
#[derive(Clone, PartialEq, Eq)]
pub struct SmsArrival {
    /// The SMS text, present only while the preview setting is on.
    pub text: Option<String>,
}

impl std::fmt::Debug for SmsArrival {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SmsArrival")
            .field("text", &self.text.as_ref().map(|_| "..."))
            .finish()
    }
}

/// The SMS to toast for `conv`: its newest received message, if it is not older than `since`
/// (no toasts for the backfill or for mail from before the app started). The text is read out
/// only when the stored [`PREVIEW_TEXT`] setting turns the preview on.
pub fn arrival(
    store: &PhoneStore,
    conv: ConversationId,
    since: DateTime<Utc>,
) -> phone_store::Result<Option<SmsArrival>> {
    let preview = preview_on(store.get_setting(PREVIEW_TEXT)?.as_deref());
    let latest = store
        .list_messages(conv)?
        .into_iter()
        .filter(|m| m.status == MessageStatus::Received)
        .max_by_key(|m| (m.sent_at.unwrap_or(m.created_at), m.id.0))
        .filter(|m| m.sent_at.unwrap_or(m.created_at) >= since);
    Ok(latest.map(|m| SmsArrival {
        text: preview.then_some(m.body),
    }))
}

/// [`sms_toast`] for an [`SmsArrival`]: the text is shown exactly when the arrival carries it.
pub fn sms_toast_for(
    conv: &ConversationRow,
    arrival: Option<&str>,
    labels: &SmsLabels,
) -> DesktopPayload {
    sms_toast(conv, arrival.unwrap_or_default(), arrival.is_some(), labels)
}

/// The toast for a new SMS in `conv`. Without the preview the body is `labels.new_sms` and the
/// SMS text is not part of the payload.
pub fn sms_toast(
    conv: &ConversationRow,
    body: &str,
    preview_on: bool,
    labels: &SmsLabels,
) -> DesktopPayload {
    let body = if preview_on && !body.trim().is_empty() {
        body.replace('\n', " ")
    } else {
        labels.new_sms.clone()
    };
    DesktopPayload {
        key: DesktopKey::Message(conv.id.0 as u64),
        replace_key: format!("{SMS_KEY}{}", conv.id.0),
        summary: conversation_title(conv),
        body,
        actions: Vec::new(),
        timeout_ms: MESSAGE_DURATION.as_millis() as i32,
        urgency: Urgency::Normal,
        category: "im.received",
    }
}

/// The toast for a ringing call: `caller` is the name or number shown, `subtitle` the "Incoming
/// call" line. Its actions answer or decline this call only.
pub fn ring_toast(
    call: &CallRow,
    caller: &str,
    subtitle: &str,
    labels: &RingLabels,
) -> DesktopPayload {
    let mut payload = ring_payload(ring_number(&call.id), caller, subtitle, false, labels);
    payload.replace_key = format!("{RING_KEY}{}", call.id.as_str());
    payload
}

// The center's ring key is numeric; phone toasts are routed by their replace key instead.
fn ring_number(id: &CallId) -> u64 {
    id.as_str()
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        })
}

/// What a ring toast button asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RingReply {
    Answer(CallId),
    Decline(CallId),
    /// A click on the pop-up itself: some desktops draw no buttons, so it opens the app, where
    /// the call strip answers.
    Show(CallId),
}

/// The call action behind a desktop action on a phone toast (`logical_key` is the replace key
/// the toast was published under). `None` for SMS toasts and unknown keys.
pub fn ring_reply(logical_key: &str, action_id: &str) -> Option<RingReply> {
    let call = CallId::new(logical_key.strip_prefix(RING_KEY)?).ok()?;
    match action_id {
        action::ACCEPT_AUDIO => Some(RingReply::Answer(call)),
        action::DECLINE => Some(RingReply::Decline(call)),
        action::DEFAULT => Some(RingReply::Show(call)),
        _ => None,
    }
}

/// A phone call that has not ended, for "mute notifications during calls".
pub fn phone_in_call<'a>(calls: impl IntoIterator<Item = &'a CallRow>) -> bool {
    calls
        .into_iter()
        .any(|call| !matches!(call.state, CallState::Closed { .. }))
}

/// Toast and sound for a new SMS, by the rules of a Teams 1:1 chat message.
/// `environment.chat_in_foreground` is the conversation being on screen.
pub fn sms_alert(settings: &Settings, environment: Environment) -> Decision {
    let sms = Incoming {
        conversation_id: String::new(),
        message_id: String::new(),
        kind: ChatKind::Direct,
        chat_title: String::new(),
        sender_id: None,
        sender_name: String::new(),
        preview: Preview::Text(String::new()),
        mentions_me: false,
        muted: false,
        signals: ChannelSignals::default(),
        chat: ChatSignals::default(),
        created_at: Utc::now(),
        importance: MessageImportance::Normal,
    };
    decide(settings, &sms, environment)
}

/// What a ringing call shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ringing {
    /// The ringing row of the call strip; never hidden by quiet settings.
    pub row: bool,
    /// The desktop toast.
    pub toast: bool,
}

pub fn ringing(call: &CallRow, environment: Environment) -> Ringing {
    let row = call.state == CallState::Incoming;
    let quiet = environment.own_do_not_disturb || environment.system_quiet || environment.paused;
    Ringing {
        row,
        toast: row && !quiet,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use chrono::{TimeZone, Utc};
    use phone_core::{CountryCode, PhoneNumber, SmsPeer};
    use phone_sip::{Command, EngineState, Response, SipEvent};
    use phone_store::{CallDirection, ConversationId, PhoneStore};
    use tokio::sync::{mpsc, watch};

    use super::*;
    use crate::phone::sip_service::{Engine, EngineFuture, SipService};

    const CODE: &str = "Your code is 482913";

    fn conv(alias: Option<&str>, peer: SmsPeer) -> ConversationRow {
        ConversationRow {
            id: ConversationId(7),
            account_id: "main".into(),
            own: PhoneNumber::parse("+14385550100", CountryCode::NANP).unwrap(),
            peer,
            last_message_at: Utc.with_ymd_and_hms(2026, 12, 17, 12, 0, 0).unwrap(),
            unread: 1,
            alias: alias.map(str::to_owned),
            last_body: Some(CODE.into()),
        }
    }

    fn number() -> SmsPeer {
        SmsPeer::Number(PhoneNumber::parse("+14385550102", CountryCode::NANP).unwrap())
    }

    fn labels() -> SmsLabels {
        SmsLabels {
            new_sms: "New SMS".into(),
        }
    }

    fn ring_labels() -> RingLabels {
        RingLabels {
            decline: "Decline".into(),
            accept: "Answer".into(),
            audio: "Audio".into(),
            video: "Video".into(),
        }
    }

    fn row(id: &str, state: CallState) -> CallRow {
        CallRow {
            id: CallId::new(id).unwrap(),
            peer: "+14385550102".into(),
            direction: CallDirection::Incoming,
            state,
            muted: false,
        }
    }

    #[test]
    fn preview_off_by_default_hides_text() {
        let toast = sms_toast(&conv(None, number()), CODE, preview_on(None), &labels());
        assert_eq!(toast.body, "New SMS");
        assert!(!format!("{toast:?}").contains("482913"));
        assert!(!preview_on(Some("false")));

        let shown = sms_toast(
            &conv(None, number()),
            CODE,
            preview_on(Some("true")),
            &labels(),
        );
        assert_eq!(shown.body, CODE);
    }

    fn provider_sms(
        id: &str,
        direction: phone_core::Direction,
        body: &str,
        hour: u32,
    ) -> phone_core::ProviderSms {
        phone_core::ProviderSms {
            provider_id: id.into(),
            direction,
            own: PhoneNumber::parse("+14385550100", CountryCode::NANP).unwrap(),
            peer: number(),
            body: body.into(),
            at: Utc.with_ymd_and_hms(2026, 12, 17, hour, 0, 0).unwrap(),
        }
    }

    fn stored(messages: &[phone_core::ProviderSms]) -> (PhoneStore, ConversationId) {
        let store = PhoneStore::open_in_memory().unwrap();
        for sms in messages {
            store.upsert_provider(sms).unwrap();
        }
        let conv = store
            .list_conversations(phone_store::DEFAULT_ACCOUNT)
            .unwrap()[0]
            .id;
        (store, conv)
    }

    fn at(hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 17, hour, 0, 0).unwrap()
    }

    #[test]
    fn arrival_carries_the_text_only_with_the_preview_on() {
        use phone_core::Direction::Incoming;
        let (store, conv) = stored(&[provider_sms("p1", Incoming, CODE, 10)]);
        let off = arrival(&store, conv, at(9)).unwrap().unwrap();
        assert_eq!(off.text, None);
        store.set_setting(PREVIEW_TEXT, "false").unwrap();
        assert_eq!(arrival(&store, conv, at(9)).unwrap().unwrap().text, None);
        store.set_setting(PREVIEW_TEXT, "true").unwrap();
        let on = arrival(&store, conv, at(9)).unwrap().unwrap();
        assert_eq!(on.text.as_deref(), Some(CODE));
        assert!(!format!("{on:?}").contains("482913"));
    }

    #[test]
    fn arrival_ignores_old_and_outgoing_messages() {
        use phone_core::Direction::{Incoming, Outgoing};
        let (store, conv) = stored(&[provider_sms("p1", Incoming, CODE, 8)]);
        assert_eq!(arrival(&store, conv, at(9)).unwrap(), None);

        let (store, conv) = stored(&[
            provider_sms("p1", Incoming, "older", 10),
            provider_sms("p2", Outgoing, "reply", 11),
        ]);
        store.set_setting(PREVIEW_TEXT, "true").unwrap();
        let found = arrival(&store, conv, at(9)).unwrap().unwrap();
        assert_eq!(found.text.as_deref(), Some("older"));

        let (store, conv) = stored(&[provider_sms("p2", Outgoing, "reply", 11)]);
        assert_eq!(arrival(&store, conv, at(9)).unwrap(), None);
    }

    #[test]
    fn toast_text_follows_the_arrival_not_a_literal() {
        let c = conv(None, number());
        assert_eq!(sms_toast_for(&c, None, &labels()).body, "New SMS");
        assert_eq!(sms_toast_for(&c, Some(CODE), &labels()).body, CODE);
    }

    #[test]
    fn sms_toast_title_is_the_alias_else_the_sender() {
        let named = sms_toast(&conv(Some("Dana"), number()), CODE, false, &labels());
        assert_eq!(named.summary, "Dana");
        let short = sms_toast(
            &conv(None, SmsPeer::Other("72345".into())),
            CODE,
            false,
            &labels(),
        );
        assert_eq!(short.summary, "72345");
    }

    #[test]
    fn dnd_suppresses_sms_toast_but_ringing_row_stays() {
        let settings = Settings::default();
        let calm = Environment::default();
        assert!(sms_alert(&settings, calm).toast);
        let call = row("aa01", CallState::Incoming);
        assert_eq!(
            ringing(&call, calm),
            Ringing {
                row: true,
                toast: true
            }
        );

        let dnd = Environment {
            own_do_not_disturb: true,
            ..Environment::default()
        };
        assert!(!sms_alert(&settings, dnd).toast);
        assert_eq!(
            ringing(&call, dnd),
            Ringing {
                row: true,
                toast: false
            }
        );
        let paused = Environment {
            paused: true,
            ..Environment::default()
        };
        assert!(!sms_alert(&settings, paused).toast);
        assert_eq!(
            ringing(&call, paused),
            Ringing {
                row: true,
                toast: false
            }
        );
    }

    #[test]
    fn mute_in_calls_counts_an_active_phone_call() {
        let settings = Settings {
            mute_in_calls: true,
            ..Settings::default()
        };
        let up = [row("aa01", CallState::Established { since: Utc::now() })];
        let ended = [row(
            "aa02",
            CallState::Closed {
                reason: "bye".into(),
            },
        )];
        let during = Environment {
            in_call: crate::notify::rules::in_call(false, None) || phone_in_call(&up),
            ..Environment::default()
        };
        assert!(!sms_alert(&settings, during).toast);
        let after = Environment {
            in_call: crate::notify::rules::in_call(false, None) || phone_in_call(&ended),
            ..Environment::default()
        };
        assert!(sms_alert(&settings, after).toast);
        let unmuted = Settings::default();
        assert!(sms_alert(&unmuted, during).toast);
    }

    /// Records every command and answers `ok`.
    struct Recorder(Arc<Mutex<Vec<Command>>>);

    impl Engine for Recorder {
        fn send(&self, cmd: Command) -> EngineFuture<'_> {
            self.0.lock().unwrap().push(cmd);
            Box::pin(async {
                Ok(Response {
                    ok: true,
                    data: String::new(),
                })
            })
        }
    }

    async fn ringing_service(
        ids: &[&str],
    ) -> (SipService, Arc<Mutex<Vec<Command>>>, mpsc::Sender<SipEvent>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let (events, rx) = mpsc::channel(8);
        let (_state, state_rx) = watch::channel(EngineState::Running);
        let store = Arc::new(Mutex::new(PhoneStore::open_in_memory().unwrap()));
        let (service, mut snapshots) = SipService::from_parts(
            Arc::new(Recorder(sent.clone())),
            rx,
            state_rx,
            store,
            "main".into(),
            PhoneNumber::parse("+14385550100", CountryCode::NANP).unwrap(),
            CountryCode::NANP,
        );
        for (n, id) in ids.iter().enumerate() {
            events
                .send(SipEvent::Incoming {
                    call: CallId::new(id).unwrap(),
                    peer: format!("sip:+1438555010{n}@192.0.2.10"),
                })
                .await
                .unwrap();
        }
        while snapshots.borrow().calls.len() < ids.len() {
            snapshots.changed().await.unwrap();
        }
        // The pump stops once the event sender is gone: the test keeps it.
        (service, sent, events)
    }

    #[tokio::test]
    async fn answer_action_from_toast_accepts_the_right_call() {
        let (service, sent, _events) = ringing_service(&["aa01", "bb02"]).await;
        let toasts: Vec<_> = service
            .snapshot()
            .calls
            .iter()
            .map(|call| ring_toast(call, &call.peer, "Incoming call", &ring_labels()))
            .collect();
        assert_eq!(toasts.len(), 2);
        assert_ne!(toasts[0].replace_key, toasts[1].replace_key);
        let second = &toasts[1];
        assert!(
            second
                .actions
                .iter()
                .any(|a| a.id == action::ACCEPT_AUDIO && a.label == "Answer")
        );

        let reply = ring_reply(&second.replace_key, action::ACCEPT_AUDIO);
        let Some(RingReply::Answer(call)) = reply else {
            panic!("no answer for {reply:?}");
        };
        service.accept(&call).await.unwrap();
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(matches!(&sent[0], Command::Accept { call } if call.as_str() == "bb02"));
        drop(sent);

        let first = &toasts[0];
        assert_eq!(
            ring_reply(&first.replace_key, action::DECLINE),
            Some(RingReply::Decline(CallId::new("aa01").unwrap()))
        );
        assert_eq!(
            ring_reply(&first.replace_key, action::DEFAULT),
            Some(RingReply::Show(CallId::new("aa01").unwrap()))
        );
        assert_eq!(ring_reply(&first.replace_key, "unknown"), None);
        assert_eq!(ring_reply("phone-sms:7", action::ACCEPT_AUDIO), None);
        assert_eq!(ring_reply("phone-sms:7", action::DEFAULT), None);
    }
}
