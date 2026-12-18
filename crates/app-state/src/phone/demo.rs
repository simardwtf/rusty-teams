//! Fictional data for `--demo`: no network, no keyring. Numbers are in +1 438 555 0100–0199.

use chrono::{Duration, Utc};
use phone_core::{CountryCode, Direction, PhoneNumber, ProviderSms, SmsPeer};
use phone_store::{CallDirection, CallResult, DEFAULT_ACCOUNT, PhoneStore, Result};

fn num(s: &str) -> PhoneNumber {
    PhoneNumber::parse(s, CountryCode::NANP).expect("demo number")
}

pub fn own_number() -> PhoneNumber {
    num("+1 438 555 0100")
}

/// A ringing incoming call for the demo overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DemoCall {
    pub name: String,
    pub number: PhoneNumber,
}

pub fn ringing_call() -> DemoCall {
    DemoCall {
        name: "Ada Demo".into(),
        number: num("+1 438 555 0101"),
    }
}

/// Seeds conversations (incl. an alphanumeric sender), mixed message states and call history.
pub fn seed(store: &PhoneStore) -> Result<()> {
    let own = own_number();
    let now = Utc::now();
    let ada = SmsPeer::Number(num("+1 438 555 0101"));
    let bob = SmsPeer::Number(num("+1 438 555 0102"));
    let carrier = SmsPeer::other("BELLALERTS").expect("sender");
    let incoming = |id: &str, peer: &SmsPeer, body: &str, ago: i64| ProviderSms {
        provider_id: id.into(),
        direction: Direction::Incoming,
        own: own.clone(),
        peer: peer.clone(),
        body: body.into(),
        at: now - Duration::minutes(ago),
    };
    store.upsert_provider(&incoming("demo-1", &ada, "Lunch tomorrow?", 300))?;
    store.upsert_provider(&ProviderSms {
        direction: Direction::Outgoing,
        ..incoming("demo-2", &ada, "Sure, noon works.", 290)
    })?;
    store.upsert_provider(&incoming(
        "demo-3",
        &bob,
        "Are you around this evening?",
        120,
    ))?;
    store.upsert_provider(&incoming(
        "demo-4",
        &carrier,
        "Your usage reached 80% of the monthly plan.",
        60,
    ))?;
    store.upsert_provider(&incoming("demo-5", &ada, "Great, see you there!", 10))?;
    store.set_alias(&ada, "Ada Demo")?;

    // Local outgoing messages in the three non-sent states, in Bob's conversation.
    let conv = store.ensure_conversation(DEFAULT_ACCOUNT, &own, &num("+1 438 555 0102"))?;
    let unsure = store.insert_outgoing(conv, "I can call you in a bit")?;
    store.claim_for_send(unsure)?;
    store.mark_unknown(unsure)?;
    let failed = store.insert_outgoing(conv, "Bring the charger please")?;
    store.claim_for_send(failed)?;
    store.mark_rejected(failed, "The provider rejected this number")?;

    let t = now - Duration::hours(26);
    for (peer, dir, ago, secs, result) in [
        (
            "+1 438 555 0101",
            CallDirection::Incoming,
            26,
            184,
            CallResult::Answered,
        ),
        (
            "+1 438 555 0102",
            CallDirection::Outgoing,
            5,
            0,
            CallResult::Missed,
        ),
    ] {
        let id = store.insert_call(
            DEFAULT_ACCOUNT,
            &own,
            &SmsPeer::Number(num(peer)),
            dir,
            t + Duration::hours(26 - ago),
        )?;
        store.finish_call(id, secs, result)?;
    }
    Ok(())
}

const DEMO_RING_ID: &str = "demo-ring";
const DEMO_HOST: &str = "demo.invalid";

/// The demo ringing call as the call model shows it.
pub fn ringing_row() -> super::call_model::CallRow {
    super::call_model::CallRow {
        id: phone_sip::CallId::new(DEMO_RING_ID).expect("demo call id"),
        peer: ringing_call().number.as_e164().to_owned(),
        direction: CallDirection::Incoming,
        state: super::call_model::CallState::Incoming,
        muted: false,
    }
}

/// A scripted engine for `--demo`: every command succeeds and the events a real call would
/// produce follow. No baresip process, no network, no keyring.
struct DemoEngine {
    events: tokio::sync::mpsc::Sender<phone_sip::SipEvent>,
    dials: std::sync::atomic::AtomicU32,
    // Keeps the engine "running" for as long as the service lives.
    _state: tokio::sync::watch::Sender<phone_sip::EngineState>,
}

impl super::sip_service::Engine for DemoEngine {
    fn send(&self, cmd: phone_sip::Command) -> super::sip_service::EngineFuture<'_> {
        use phone_sip::{Command, SipEvent};
        let mut data = String::new();
        let now = match cmd {
            Command::Dial(_) => {
                let n = self
                    .dials
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let call = phone_sip::CallId::new(&format!("demo-out-{n}")).expect("demo call id");
                data = format!("call id: {call}");
                let events = self.events.clone();
                // The dial answer names the call first; the remote rings, then picks up.
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                    let _ = events.send(SipEvent::Ringing { call: call.clone() }).await;
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    let _ = events.send(SipEvent::Established { call }).await;
                });
                None
            }
            Command::Accept { call } => Some(SipEvent::Established { call }),
            Command::Hangup { call } => Some(SipEvent::Closed {
                call,
                reason: "demo".into(),
            }),
            Command::Hold { call } => Some(SipEvent::Held { call }),
            Command::Resume { call } => Some(SipEvent::Resumed { call }),
            Command::Mute(_) | Command::Dtmf { .. } | Command::UaNew(_) => None,
        };
        let events = self.events.clone();
        Box::pin(async move {
            if let Some(event) = now {
                let _ = events.send(event).await;
            }
            Ok(phone_sip::Response { ok: true, data })
        })
    }
}

/// Starts the demo call service: registered, with [`ringing_call`] ringing. Needs a Tokio
/// runtime.
pub fn start_calls(
    store: std::sync::Arc<std::sync::Mutex<PhoneStore>>,
) -> (
    super::sip_service::SipService,
    tokio::sync::watch::Receiver<super::sip_service::CallsSnapshot>,
) {
    use phone_sip::SipEvent;
    let (events, rx) = tokio::sync::mpsc::channel(16);
    let (state, state_rx) = tokio::sync::watch::channel(phone_sip::EngineState::Running);
    let aor = format!("sip:demo@{DEMO_HOST}");
    let ring = ringing_row();
    events
        .try_send(SipEvent::Registered { aor })
        .expect("demo event room");
    events
        .try_send(SipEvent::Incoming {
            call: ring.id,
            peer: format!("sip:{}@{DEMO_HOST}", ring.peer),
        })
        .expect("demo event room");
    let engine = DemoEngine {
        events,
        dials: std::sync::atomic::AtomicU32::new(1),
        _state: state,
    };
    super::sip_service::SipService::from_parts(
        std::sync::Arc::new(engine),
        rx,
        state_rx,
        store,
        DEFAULT_ACCOUNT.into(),
        own_number(),
        CountryCode::NANP,
    )
}
