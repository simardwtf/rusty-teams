//! Call model and call service: lifecycle, history rows, restarts and the emergency block,
//! against synthetic events and a recording engine (no baresip, no keyring).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use phone_core::{CountryCode, PhoneNumber, SipRegistration, SmsPeer, Transport};
use phone_sip::{BinaryError, CallId, Command, ControlError, EngineState, Response, SipEvent};
use phone_store::{CallDirection, CallResult, PhoneStore};
use state::phone::call_model::{CallModel, CallNotice, CallState, peer_user};
use state::phone::setup::{
    BaresipStatus, CERTIFICATE_REJECTED_REASON, RegState, SetupStep, setup_step,
};
use state::phone::sip_service::{
    CallError, CallsSnapshot, DialUiError, Engine, EngineFuture, RegTracker, SipService,
    account_line, baresip_status, loggable_reason,
};
use tokio::sync::{mpsc, watch};

fn cid(s: &str) -> CallId {
    CallId::new(s).unwrap()
}

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 17, 12, 0, 0).unwrap()
}

fn at(secs: i64) -> DateTime<Utc> {
    t0() + TimeDelta::seconds(secs)
}

fn num(s: &str) -> PhoneNumber {
    PhoneNumber::parse(s, CountryCode::NANP).unwrap()
}

const PEER: &str = "sip:+14385550102@192.0.2.10";

// ---------- model ----------

#[test]
fn model_incoming_outcomes_and_duration() {
    let mut m = CallModel::new();
    m.apply(
        &SipEvent::Incoming {
            call: cid("a"),
            peer: PEER.into(),
        },
        at(0),
    );
    assert_eq!(m.calls()[0].peer, "+14385550102");
    assert!(m.any_active());
    assert!(
        m.apply(&SipEvent::Established { call: cid("a") }, at(5))
            .is_empty()
    );
    let ends = m.apply(
        &SipEvent::Closed {
            call: cid("a"),
            reason: "Connection reset by peer".into(),
        },
        at(65),
    );
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0].result, CallResult::Answered);
    assert_eq!(ends[0].duration_s, 60);
    assert_eq!(ends[0].direction, CallDirection::Incoming);
    assert_eq!(ends[0].started_at, at(0));
    assert!(!m.any_active());
    // A second Closed for the same call writes nothing.
    assert!(
        m.apply(
            &SipEvent::Closed {
                call: cid("a"),
                reason: "again".into()
            },
            at(70)
        )
        .is_empty()
    );
}

#[test]
fn model_failed_outgoing_and_accept_failure_are_failed() {
    let mut m = CallModel::new();
    m.dial_started();
    m.begin_outgoing(cid("o"), "+14385550102", at(0));
    m.apply(&SipEvent::Ringing { call: cid("o") }, at(1));
    assert_eq!(m.calls()[0].state, CallState::Ringing);
    let ends = m.apply(
        &SipEvent::Closed {
            call: cid("o"),
            reason: "486 Busy Here".into(),
        },
        at(3),
    );
    assert_eq!(ends[0].result, CallResult::Failed);
    assert_eq!(ends[0].duration_s, 0);

    m.apply(
        &SipEvent::Incoming {
            call: cid("i"),
            peer: PEER.into(),
        },
        at(10),
    );
    m.mark_accepted(&cid("i"), true);
    let ends = m.apply(
        &SipEvent::Closed {
            call: cid("i"),
            reason: "488 Not Acceptable Here".into(),
        },
        at(11),
    );
    assert_eq!(ends[0].result, CallResult::Failed);
}

#[test]
fn events_for_unknown_call_are_ignored() {
    let mut m = CallModel::new();
    for ev in [
        SipEvent::Ringing { call: cid("x") },
        SipEvent::Established { call: cid("x") },
        SipEvent::Held { call: cid("x") },
        SipEvent::Resumed { call: cid("x") },
        SipEvent::Closed {
            call: cid("x"),
            reason: "gone".into(),
        },
    ] {
        assert!(m.apply(&ev, at(0)).is_empty());
    }
    assert!(m.calls().is_empty());
    assert!(!m.any_active());
}

#[test]
fn events_that_beat_the_dial_answer_are_replayed() {
    let mut m = CallModel::new();
    m.dial_started();
    m.apply(&SipEvent::Established { call: cid("o") }, at(1));
    m.apply(&SipEvent::Ringing { call: cid("zz") }, at(1));
    assert!(m.calls().is_empty());
    m.begin_outgoing(cid("o"), "+14385550102", at(0));
    assert!(matches!(m.calls()[0].state, CallState::Established { .. }));
    // Nothing is held once no dial is pending.
    m.apply(&SipEvent::Ringing { call: cid("late") }, at(2));
    m.dial_started();
    m.dial_failed();
    m.begin_outgoing(cid("late"), "+14385550103", at(3));
    assert_eq!(m.calls()[1].state, CallState::Dialing);
}

#[test]
fn resumed_only_resumes_a_held_call() {
    let mut m = CallModel::new();
    m.dial_started();
    m.begin_outgoing(cid("o"), "+14385550102", at(0));
    m.apply(&SipEvent::Resumed { call: cid("o") }, at(1));
    assert_eq!(m.calls()[0].state, CallState::Dialing);
    m.apply(&SipEvent::Established { call: cid("o") }, at(2));
    m.apply(&SipEvent::Held { call: cid("o") }, at(3));
    assert_eq!(m.calls()[0].state, CallState::Held);
    m.apply(&SipEvent::Resumed { call: cid("o") }, at(4));
    assert_eq!(m.calls()[0].state, CallState::Established { since: at(2) });
}

#[test]
fn peer_user_forms() {
    assert_eq!(peer_user("sip:+14385550102@192.0.2.10"), "+14385550102");
    assert_eq!(
        peer_user("\"Ann\" <sip:4385550102@host;transport=tls>"),
        "4385550102"
    );
    assert_eq!(peer_user("sip:192.0.2.10"), "192.0.2.10");
}

// ---------- service ----------

#[derive(Default)]
struct Recorder {
    sent: Mutex<Vec<String>>,
    /// First parameter of each encoded accept/hangup/hold/resume.
    targeted: Mutex<Vec<String>>,
    /// Replaces the answer to `dial` when set.
    dial_reply: Mutex<Option<Result<Response, ControlError>>>,
    /// `dial` never answers.
    dial_hangs: std::sync::atomic::AtomicBool,
}

impl Recorder {
    fn sent(&self) -> Vec<String> {
        self.sent.lock().unwrap().clone()
    }

    fn targeted(&self) -> Vec<String> {
        self.targeted.lock().unwrap().clone()
    }
}

impl Engine for Recorder {
    fn send(&self, cmd: Command) -> EngineFuture<'_> {
        let (name, data) = match &cmd {
            Command::Dial(_) => ("dial", "call id: out1\n"),
            Command::Accept { .. } => ("accept", ""),
            Command::Hangup { .. } => ("hangup", ""),
            Command::Hold { .. } => ("hold", ""),
            Command::Resume { .. } => ("resume", "Invalid argument"),
            Command::Mute(_) => ("mute", ""),
            Command::Dtmf { .. } => ("sndcode", ""),
            Command::UaNew(_) => ("uanew", ""),
        };
        self.sent.lock().unwrap().push(name.into());
        if matches!(name, "accept" | "hangup" | "hold" | "resume") {
            let bytes = phone_sip::encode_command(&cmd, 1, None).unwrap();
            let frame = phone_sip::NetstringDecoder::new()
                .push(&bytes)
                .remove(0)
                .unwrap();
            self.targeted
                .lock()
                .unwrap()
                .push(frame["params"].as_str().unwrap_or("").to_owned());
        }
        if name == "dial" {
            if self.dial_hangs.load(std::sync::atomic::Ordering::SeqCst) {
                return Box::pin(std::future::pending());
            }
            if let Some(r) = self.dial_reply.lock().unwrap().clone() {
                return Box::pin(async move { r });
            }
        }
        let ok = name != "resume";
        let r: Result<Response, ControlError> = Ok(Response {
            ok,
            data: data.into(),
        });
        Box::pin(async move { r })
    }
}

struct Rig {
    svc: SipService,
    snap: watch::Receiver<CallsSnapshot>,
    events: mpsc::Sender<SipEvent>,
    engine_state: watch::Sender<EngineState>,
    engine: Arc<Recorder>,
    store: Arc<Mutex<PhoneStore>>,
}

fn rig() -> Rig {
    let engine = Arc::new(Recorder::default());
    let (events, rx) = mpsc::channel(32);
    let (engine_state, state_rx) = watch::channel(EngineState::Running);
    let store = Arc::new(Mutex::new(PhoneStore::open_in_memory().unwrap()));
    let (svc, snap) = SipService::from_parts(
        engine.clone(),
        rx,
        state_rx,
        store.clone(),
        "acc".into(),
        num("+1 438 555 0101"),
        CountryCode::NANP,
    );
    Rig {
        svc,
        snap,
        events,
        engine_state,
        engine,
        store,
    }
}

impl Rig {
    async fn event(&self, ev: SipEvent) {
        self.events.send(ev).await.unwrap();
    }

    async fn until(&mut self, what: &str, f: impl Fn(&CallsSnapshot) -> bool) {
        let r = tokio::time::timeout(Duration::from_secs(5), self.snap.wait_for(|s| f(s))).await;
        assert!(r.is_ok(), "timed out waiting for {what}");
    }

    fn history(&self) -> Vec<phone_store::CallRow> {
        self.store.lock().unwrap().recent_calls(50).unwrap()
    }
}

fn closed(id: &str, reason: &str) -> SipEvent {
    SipEvent::Closed {
        call: cid(id),
        reason: reason.into(),
    }
}

fn state_of(s: &CallsSnapshot, id: &str) -> Option<CallState> {
    s.calls
        .iter()
        .find(|c| c.id == cid(id))
        .map(|c| c.state.clone())
}

fn is_closed(s: &CallsSnapshot, id: &str) -> bool {
    matches!(state_of(s, id), Some(CallState::Closed { .. }))
}

#[tokio::test]
async fn outgoing_lifecycle_writes_one_history_row() {
    let mut r = rig();
    r.svc.dial("+1 438 555 0102").await.unwrap();
    assert_eq!(r.engine.sent(), ["dial"]);
    r.event(SipEvent::Ringing { call: cid("out1") }).await;
    r.event(SipEvent::Established { call: cid("out1") }).await;
    r.until("established", |s| {
        matches!(state_of(s, "out1"), Some(CallState::Established { .. }))
    })
    .await;
    r.event(closed("out1", "Connection reset by user")).await;
    r.event(closed("out1", "duplicate")).await;
    r.until("closed", |s| is_closed(s, "out1")).await;
    let rows = r.history();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].direction, CallDirection::Outgoing);
    assert_eq!(rows[0].result, Some(CallResult::Answered));
    assert_eq!(rows[0].peer, SmsPeer::Number(num("+1 438 555 0102")));
    assert_eq!(rows[0].own, num("+1 438 555 0101"));
    assert!(rows[0].duration_s.is_some());
}

#[tokio::test]
async fn incoming_declined_is_declined_missed_is_missed() {
    let mut r = rig();
    r.event(SipEvent::Incoming {
        call: cid("d"),
        peer: PEER.into(),
    })
    .await;
    r.event(SipEvent::Incoming {
        call: cid("m"),
        peer: "sip:+14385550103@192.0.2.10".into(),
    })
    .await;
    r.until("both ringing", |s| s.calls.len() == 2).await;
    r.svc.decline(&cid("d")).await.unwrap();
    assert_eq!(r.engine.sent(), ["hangup"]);
    r.event(closed("d", "486 Rejected")).await;
    r.event(closed("m", "Connection reset by peer")).await;
    r.until("both closed", |s| is_closed(s, "d") && is_closed(s, "m"))
        .await;
    let rows = r.history();
    assert_eq!(rows.len(), 2);
    let by_peer = |n: &str| {
        rows.iter()
            .find(|c| c.peer == SmsPeer::Number(num(n)))
            .unwrap()
    };
    assert_eq!(
        by_peer("+1 438 555 0102").result,
        Some(CallResult::Declined)
    );
    assert_eq!(by_peer("+1 438 555 0103").result, Some(CallResult::Missed));
    assert!(rows.iter().all(|c| c.direction == CallDirection::Incoming));
}

#[tokio::test]
async fn engine_restart_closes_calls_with_notice() {
    let mut r = rig();
    r.event(SipEvent::Incoming {
        call: cid("a"),
        peer: PEER.into(),
    })
    .await;
    r.event(SipEvent::Established { call: cid("a") }).await;
    r.until("established", |s| {
        matches!(state_of(s, "a"), Some(CallState::Established { .. }))
    })
    .await;
    r.engine_state
        .send(EngineState::Restarting {
            attempt: 1,
            until: tokio::time::Instant::now(),
        })
        .unwrap();
    r.until("closed with notice", |s| {
        is_closed(s, "a") && s.notice == Some(CallNotice::EngineRestarted)
    })
    .await;
    // The supervisor's own Closed that follows must not add a second row.
    r.event(closed("a", "Connection reset by peer")).await;
    r.engine_state.send(EngineState::Running).unwrap();
    r.event(SipEvent::Registered {
        aor: "sip:x".into(),
    })
    .await;
    r.until("registered", |s| s.registration == RegState::Registered)
        .await;
    let rows = r.history();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].result, Some(CallResult::Answered));
    r.svc.dismiss_notice();
    assert!(r.svc.snapshot().notice.is_none());
}

#[tokio::test]
async fn dial_emergency_returns_emergency_and_sends_nothing() {
    let r = rig();
    for input in [
        "911",
        "9-1-1",
        "+1 911",
        "tel:911",
        "sip:911@host;transport=tls",
        "+44 999",
    ] {
        assert_eq!(
            r.svc.dial(input).await,
            Err(DialUiError::Emergency),
            "{input}"
        );
    }
    assert!(r.engine.sent().is_empty());
    assert!(matches!(
        r.svc.dial("12").await,
        Err(DialUiError::Number(_))
    ));
    assert!(r.engine.sent().is_empty());
}

#[tokio::test]
async fn phone_and_second_incoming_call_coexist_without_auto_hold() {
    let mut r = rig();
    r.event(SipEvent::Incoming {
        call: cid("a"),
        peer: PEER.into(),
    })
    .await;
    r.event(SipEvent::Established { call: cid("a") }).await;
    r.event(SipEvent::Incoming {
        call: cid("b"),
        peer: "sip:+14385550103@192.0.2.10".into(),
    })
    .await;
    r.until("two calls", |s| {
        s.calls.len() == 2 && state_of(s, "b") == Some(CallState::Incoming)
    })
    .await;
    let snap = r.svc.snapshot();
    assert!(matches!(
        state_of(&snap, "a"),
        Some(CallState::Established { .. })
    ));
    assert!(r.engine.sent().is_empty(), "nothing was held or sent");
    // DTMF and mute act on the established current call only.
    assert_eq!(r.svc.dtmf(&cid("b"), "1").await, Err(CallError::NotCurrent));
    assert_eq!(
        r.svc.mute(&cid("b"), true).await,
        Err(CallError::NotCurrent)
    );
    assert_eq!(r.svc.dtmf(&cid("a"), "12#").await, Ok(()));
    assert_eq!(r.svc.dtmf(&cid("a"), "x").await, Err(CallError::BadDigits));
    assert_eq!(r.engine.sent(), ["sndcode"]);
    // Answering the second call still does not hold the first.
    r.svc.accept(&cid("b")).await.unwrap();
    assert_eq!(r.engine.sent(), ["sndcode", "accept"]);
}

#[tokio::test]
async fn a_non_current_call_is_addressed_by_its_bare_id() {
    let mut r = rig();
    r.event(SipEvent::Incoming {
        call: cid("currentcall"),
        peer: PEER.into(),
    })
    .await;
    r.event(SipEvent::Established {
        call: cid("currentcall"),
    })
    .await;
    r.event(SipEvent::Incoming {
        call: cid("othercall01"),
        peer: "sip:+14385550103@192.0.2.10;transport=tls".into(),
    })
    .await;
    r.event(SipEvent::Established {
        call: cid("othercall01"),
    })
    .await;
    r.until("other is current", |s| {
        s.current
            .as_ref()
            .is_some_and(|id| id.as_str() == "othercall01")
    })
    .await;
    // `currentcall` is established and not current. Hold and resume must still name it.
    r.svc.hold(&cid("currentcall")).await.unwrap();
    r.event(SipEvent::Held {
        call: cid("currentcall"),
    })
    .await;
    r.until("held", |s| {
        state_of(s, "currentcall") == Some(CallState::Held)
    })
    .await;
    r.svc.resume(&cid("currentcall")).await.unwrap();
    r.event(SipEvent::Incoming {
        call: cid("thirdcall001"),
        peer: "\"Ann\" <sip:4385550199@host;transport=tls>".into(),
    })
    .await;
    r.until("third ringing", |s| {
        state_of(s, "thirdcall001") == Some(CallState::Incoming)
    })
    .await;
    r.svc.accept(&cid("thirdcall001")).await.unwrap();
    r.svc.hangup(&cid("thirdcall001")).await.unwrap();
    assert_eq!(
        r.engine.targeted(),
        ["currentcall", "currentcall", "thirdcall001", "thirdcall001"]
    );
    for id in r.engine.targeted() {
        assert!(!id.contains(':') && !id.contains("transport"), "{id}");
    }
}

#[tokio::test]
async fn mute_toggles_only_when_the_state_differs() {
    let mut r = rig();
    r.event(SipEvent::Incoming {
        call: cid("a"),
        peer: PEER.into(),
    })
    .await;
    r.event(SipEvent::Established { call: cid("a") }).await;
    r.until("up", |s| {
        matches!(state_of(s, "a"), Some(CallState::Established { .. }))
    })
    .await;
    r.svc.mute(&cid("a"), false).await.unwrap();
    assert!(r.engine.sent().is_empty());
    r.svc.mute(&cid("a"), true).await.unwrap();
    r.svc.mute(&cid("a"), true).await.unwrap();
    assert_eq!(r.engine.sent(), ["mute"]);
    assert!(r.svc.snapshot().calls[0].muted);
    r.svc.mute(&cid("a"), false).await.unwrap();
    assert_eq!(r.engine.sent(), ["mute", "mute"]);
    assert_eq!(r.svc.hold(&cid("zz")).await, Err(CallError::UnknownCall));
    assert_eq!(r.svc.resume(&cid("a")).await, Err(CallError::WrongState));
    // resume answers ok:false although it worked; that is not an error.
    r.svc.hold(&cid("a")).await.unwrap();
    r.event(SipEvent::Held { call: cid("a") }).await;
    r.until("held", |s| state_of(s, "a") == Some(CallState::Held))
        .await;
    assert_eq!(r.svc.resume(&cid("a")).await, Ok(()));
}

// ---------- registration and setup mapping ----------

#[test]
fn reg_tracker_maps_engine_and_events() {
    let mut t = RegTracker::default();
    assert_eq!(t.state(), RegState::Registering);
    t.apply_event(&SipEvent::Registered { aor: "a".into() });
    assert_eq!(t.state(), RegState::Registered);
    t.apply_engine(&EngineState::Restarting {
        attempt: 1,
        until: tokio::time::Instant::now(),
    });
    assert_eq!(t.state(), RegState::Registering);
    t.apply_engine(&EngineState::Running);
    t.apply_event(&SipEvent::RegistrationFailed {
        aor: "a".into(),
        reason: "403 Forbidden".into(),
    });
    assert_eq!(t.state(), RegState::Failed("403 Forbidden".into()));
    t.apply_event(&SipEvent::RegistrationFailed {
        aor: "a".into(),
        reason: "Protocol error".into(),
    });
    assert_eq!(t.state(), RegState::CertificateRejected);
    // A call failure for another reason does not change it; a registration clears it.
    t.apply_event(&closed("c", "486 Busy Here"));
    assert_eq!(t.state(), RegState::CertificateRejected);
    t.apply_event(&SipEvent::Registered { aor: "a".into() });
    assert_eq!(t.state(), RegState::Registered);
    t.apply_engine(&EngineState::Failed("spawn".into()));
    assert_eq!(t.state(), RegState::Failed("spawn".into()));

    // TLS-looking close while not yet registered.
    let mut t = RegTracker::default();
    t.apply_event(&closed("c", "tls: certificate verify failed"));
    assert_eq!(t.state(), RegState::CertificateRejected);
    // While registered, a call's Protocol error is just a call failure.
    let mut t = RegTracker::default();
    t.apply_event(&SipEvent::Registered { aor: "a".into() });
    t.apply_event(&closed("c", "Protocol error"));
    assert_eq!(t.state(), RegState::Registered);
}

#[test]
fn certificate_rejected_is_not_registered_with_its_own_reason() {
    let step = setup_step(
        true,
        None,
        BaresipStatus::Found,
        RegState::CertificateRejected,
    );
    assert_eq!(
        step,
        SetupStep::NotRegistered(CERTIFICATE_REJECTED_REASON.into())
    );
    assert_ne!(
        step,
        setup_step(true, None, BaresipStatus::Found, RegState::Registering)
    );
}

#[test]
fn binary_errors_map_into_the_setup_view() {
    use phone_sip::BaresipBinary;
    use std::path::PathBuf;
    let ok = Ok(BaresipBinary {
        path: PathBuf::from("/usr/bin/baresip"),
        version: "1.1.0".into(),
    });
    assert_eq!(baresip_status(&ok), BaresipStatus::Found);
    assert_eq!(
        baresip_status(&Err(BinaryError::NotFound)),
        BaresipStatus::Missing
    );
    assert_eq!(
        baresip_status(&Err(BinaryError::NotExecutable(PathBuf::from("/x")))),
        BaresipStatus::Missing
    );
    assert_eq!(
        baresip_status(&Err(BinaryError::TooOld {
            found: "1.0.0".into(),
            need: "1.1.0".into()
        })),
        BaresipStatus::TooOld {
            found: "1.0.0".into(),
            need: "1.1.0".into()
        }
    );
}

#[test]
fn min_baresip_version_matches_phone_sip() {
    assert_eq!(
        state::phone::setup::MIN_BARESIP_VERSION,
        phone_sip::MIN_BARESIP_VERSION
    );
}

// ---------- anonymous and odd peers ----------

#[tokio::test]
async fn anonymous_and_odd_callers_still_get_one_row_each() {
    let mut r = rig();
    for (id, uri) in [
        ("n", "sip:anonymous@anonymous.invalid"),
        ("e", "sip:@192.0.2.10"),
        ("x", "sip:101@192.0.2.10"),
        ("u", "\"Unknown\" <sip:unknown-caller@192.0.2.10>"),
    ] {
        r.event(SipEvent::Incoming {
            call: cid(id),
            peer: uri.into(),
        })
        .await;
        r.event(closed(id, "Connection reset by peer")).await;
    }
    r.until("all closed", |s| {
        ["n", "e", "x", "u"].iter().all(|i| is_closed(s, i))
    })
    .await;
    let rows = r.history();
    assert_eq!(rows.len(), 4);
    assert!(rows.iter().all(|c| c.result == Some(CallResult::Missed)));
    let peers: Vec<SmsPeer> = rows.iter().map(|c| c.peer.clone()).collect();
    for want in ["anonymous", "101", "unknowncaller"] {
        assert!(peers.contains(&SmsPeer::other(want).unwrap()), "{want}");
    }
    // `anonymous` appears for both the named and the empty user.
    assert_eq!(
        peers
            .iter()
            .filter(|p| **p == SmsPeer::other("anonymous").unwrap())
            .count(),
        2
    );
}

// ---------- dial failure branches ----------

#[tokio::test]
async fn dial_failures_report_and_leave_no_call() {
    let r = rig();
    *r.engine.dial_reply.lock().unwrap() = Some(Ok(Response {
        ok: false,
        data: "no account".into(),
    }));
    assert_eq!(
        r.svc.dial("+1 438 555 0102").await,
        Err(DialUiError::Refused("no account".into()))
    );
    *r.engine.dial_reply.lock().unwrap() = Some(Ok(Response {
        ok: true,
        data: "ok\n".into(),
    }));
    assert!(matches!(
        r.svc.dial("+1 438 555 0102").await,
        Err(DialUiError::Engine(_))
    ));
    *r.engine.dial_reply.lock().unwrap() = Some(Err(ControlError::NotRunning));
    assert!(matches!(
        r.svc.dial("+1 438 555 0102").await,
        Err(DialUiError::Engine(_))
    ));
    assert!(r.svc.snapshot().calls.is_empty());
}

#[tokio::test]
async fn a_cancelled_dial_does_not_leave_the_model_expecting_an_answer() {
    let r = rig();
    r.engine
        .dial_hangs
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let cancelled =
        tokio::time::timeout(Duration::from_millis(50), r.svc.dial("+1 438 555 0102")).await;
    assert!(cancelled.is_err());
    r.engine
        .dial_hangs
        .store(false, std::sync::atomic::Ordering::SeqCst);
    // With no dial pending this event is ignored, not held for a later dial.
    r.event(SipEvent::Ringing { call: cid("out1") }).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    r.svc.dial("+1 438 555 0102").await.unwrap();
    assert_eq!(
        r.svc.snapshot().calls[0].state,
        CallState::Dialing,
        "a stale event was replayed"
    );
}

// ---------- explicit current call ----------

#[test]
fn current_call_follows_answer_and_resume_not_age() {
    let mut m = CallModel::new();
    for (id, t) in [("a", 0), ("b", 10)] {
        m.apply(
            &SipEvent::Incoming {
                call: cid(id),
                peer: PEER.into(),
            },
            at(t),
        );
        m.apply(&SipEvent::Established { call: cid(id) }, at(t + 1));
    }
    assert_eq!(m.current().unwrap().id, cid("b"));
    // Hold b, resume the older a: a is current although it came up first.
    m.apply(&SipEvent::Held { call: cid("b") }, at(20));
    assert!(m.current().is_none());
    m.apply(&SipEvent::Held { call: cid("a") }, at(21));
    m.apply(&SipEvent::Resumed { call: cid("a") }, at(22));
    assert_eq!(m.current().unwrap().id, cid("a"));
    m.apply(&SipEvent::Resumed { call: cid("b") }, at(23));
    assert_eq!(m.current().unwrap().id, cid("b"));
    // When the current call ends, the single remaining established call takes over.
    m.apply(&closed("b", "Connection reset by peer"), at(30));
    assert_eq!(m.current().unwrap().id, cid("a"));
}

// ---------- snapshot current call, demo engine ----------

#[tokio::test]
async fn snapshot_names_the_current_call_for_the_keypad() {
    let mut r = rig();
    r.event(SipEvent::Incoming {
        call: cid("a"),
        peer: PEER.into(),
    })
    .await;
    r.until("ringing", |s| state_of(s, "a") == Some(CallState::Incoming))
        .await;
    assert_eq!(
        r.svc.snapshot().current,
        None,
        "a ringing call is not current"
    );
    r.event(SipEvent::Established { call: cid("a") }).await;
    r.until("current", |s| s.current == Some(cid("a"))).await;
    r.event(SipEvent::Held { call: cid("a") }).await;
    r.until("held", |s| state_of(s, "a") == Some(CallState::Held))
        .await;
    assert_eq!(r.svc.snapshot().current, None, "a held call is not current");
}

#[tokio::test]
async fn demo_calls_ring_answer_and_hang_up_into_history() {
    use state::phone::demo;
    let store = Arc::new(Mutex::new(PhoneStore::open_in_memory().unwrap()));
    let (svc, mut snap) = demo::start_calls(store.clone());
    let ring = demo::ringing_row();
    let mut until = async |what: &str, f: &dyn Fn(&CallsSnapshot) -> bool| {
        let r = tokio::time::timeout(Duration::from_secs(5), snap.wait_for(|s| f(s))).await;
        assert!(r.is_ok(), "timed out waiting for {what}");
    };
    until("demo ring", &|s| {
        s.registration == RegState::Registered
            && s.calls.len() == 1
            && s.calls[0].id == ring.id
            && s.calls[0].state == CallState::Incoming
            && s.calls[0].peer == "+14385550101"
    })
    .await;
    svc.accept(&ring.id).await.unwrap();
    until("answered", &|s| s.current == Some(ring.id.clone())).await;
    svc.hold(&ring.id).await.unwrap();
    until("held", &|s| s.calls[0].state == CallState::Held).await;
    svc.resume(&ring.id).await.unwrap();
    until("resumed", &|s| s.current == Some(ring.id.clone())).await;
    svc.dtmf(&ring.id, "1").await.unwrap();
    svc.mute(&ring.id, true).await.unwrap();
    assert!(svc.snapshot().calls[0].muted);
    svc.hangup(&ring.id).await.unwrap();
    until("ended", &|s| {
        matches!(s.calls[0].state, CallState::Closed { .. })
    })
    .await;
    let history = store.lock().unwrap().recent_calls(10).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].peer, SmsPeer::Number(num("+1 438 555 0101")));
    assert_eq!(history[0].result, Some(CallResult::Answered));
    // A demo dial rings and comes up; the emergency block still applies.
    assert_eq!(svc.dial("911").await, Err(DialUiError::Emergency));
    svc.dial("+1 438 555 0102").await.unwrap();
    until("demo dial up", &|s| {
        s.calls
            .iter()
            .any(|c| c.peer == "+14385550102" && matches!(c.state, CallState::Established { .. }))
    })
    .await;
}

#[tokio::test]
async fn a_failed_call_keeps_the_servers_reason_for_its_history_row() {
    let mut r = rig();
    r.svc.dial("+1 438 555 0102").await.unwrap();
    r.event(closed("out1", "404 Not Found")).await;
    r.until("closed", |s| is_closed(s, "out1")).await;
    let row = r.history().remove(0);
    let failures = r.svc.snapshot().failures;
    assert_eq!(
        failures.get(&row.id.0).map(String::as_str),
        Some("404 Not Found")
    );
    assert_eq!(failures.len(), 1);
}

#[test]
fn the_logged_reason_holds_no_number_or_address() {
    assert_eq!(loggable_reason("403 Forbidden"), "403 Forbidden");
    assert_eq!(
        loggable_reason("404 no route to 15145550100 at sip:15145550100@h.example\n"),
        "404 no route to <removed> at <removed>"
    );
}

#[tokio::test]
async fn an_unanswered_call_with_a_providers_call_id_is_missed_in_the_history() {
    let mut r = rig();
    let id = "0123456789abcdef0123456789abcdef@192.0.2.10:5061";
    r.event(SipEvent::Incoming {
        call: cid(id),
        peer: PEER.into(),
    })
    .await;
    r.event(closed(id, "Connection reset by peer")).await;
    r.until("closed", |s| is_closed(s, id)).await;
    let rows = r.history();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].direction, CallDirection::Incoming);
    assert_eq!(rows[0].result, Some(CallResult::Missed));
    assert_eq!(rows[0].peer, SmsPeer::Number(num("+1 438 555 0102")));
}

#[test]
fn the_account_registers_every_five_minutes() {
    let reg = SipRegistration {
        host: "example.com".into(),
        port: 5061,
        transport: Transport::Tls,
        srtp_mandatory: true,
        username: "100000_demo".into(),
    };
    let line = account_line(&reg).unwrap().render(None).unwrap();
    assert!(line.contains(";regint=300"), "{line}");
}
