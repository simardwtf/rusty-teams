#![cfg(feature = "fake-baresip")]

use std::path::{Path, PathBuf};
use std::time::Duration;

use phone_core::{CountryCode, Dialable, Scrubber, Secret};
use phone_sip::{
    AccountLine, BaresipBinary, CallId, Command, ControlError, EngineState, PrivateProfile,
    ProfileConfig, SipEvent, Supervisor, SupervisorHandle, Timing,
};
use serde_json::Value;
use tokio::sync::{mpsc, watch};

const FAKE: &str = env!("CARGO_BIN_EXE_fake_baresip");
const WAIT: Duration = Duration::from_secs(10);

struct Rig {
    _dir: Option<tempfile::TempDir>,
    root: PathBuf,
}

fn rig(script: &str) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("profile");
    PrivateProfile::create(&root, &ProfileConfig::new(1)).unwrap();
    std::fs::write(root.join("fake_script.jsonl"), script).unwrap();
    Rig {
        _dir: Some(dir),
        root,
    }
}

fn fast() -> Timing {
    Timing {
        ready_timeout: Duration::from_secs(5),
        command_timeout: Duration::from_secs(5),
        backoff_base: Duration::from_millis(40),
        backoff_max: Duration::from_millis(160),
        stable_after: Duration::from_secs(3600),
    }
}

struct Started {
    handle: SupervisorHandle,
    events: mpsc::Receiver<SipEvent>,
    state: watch::Receiver<EngineState>,
}

fn start(r: &Rig, accounts: Vec<(AccountLine, Secret)>, scrubber: Scrubber, t: Timing) -> Started {
    let profile = PrivateProfile::create(&r.root, &ProfileConfig::new(1)).unwrap();
    let bin = BaresipBinary {
        path: PathBuf::from(FAKE),
        version: "1.1.0".into(),
    };
    let (handle, events, state) =
        Supervisor::start_with_timing(bin, profile, accounts, scrubber, t);
    Started {
        handle,
        events,
        state,
    }
}

async fn running(s: &mut Started) {
    tokio::time::timeout(WAIT, s.state.wait_for(|st| *st == EngineState::Running))
        .await
        .expect("Running in time")
        .unwrap();
}

async fn next_event(s: &mut Started) -> SipEvent {
    tokio::time::timeout(WAIT, s.events.recv())
        .await
        .expect("event in time")
        .expect("channel open")
}

fn record(r: &Rig) -> Value {
    serde_json::from_str(&std::fs::read_to_string(r.root.join("fake_record.json")).unwrap())
        .unwrap()
}

fn received(r: &Rig) -> Vec<Value> {
    std::fs::read_to_string(r.root.join("fake_received.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn config_port(root: &Path) -> u16 {
    std::fs::read_to_string(root.join("config"))
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix("ctrl_tcp_listen 127.0.0.1:"))
        .unwrap()
        .parse()
        .unwrap()
}

fn account(user: &str) -> AccountLine {
    AccountLine::new(user, "sip.example.com").unwrap()
}

fn cid(s: &str) -> CallId {
    CallId::new(s).unwrap()
}

fn alive(pid: u64) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

#[tokio::test]
async fn spawn_uses_private_profile_and_clean_env() {
    // SAFETY: only this test touches this uniquely named variable.
    unsafe { std::env::set_var("TEAMS_PHONE_TEST_LEAK", "leaky-value") };
    let r = rig("");
    let mut s = start(&r, Vec::new(), Scrubber::default(), fast());
    running(&mut s).await;
    let rec = record(&r);
    assert_eq!(
        rec["argv"],
        serde_json::json!(["-f", r.root.to_string_lossy()])
    );
    let env = rec["env"].as_object().unwrap();
    assert!(env.keys().all(|k| !k.starts_with("TEAMS_")), "{env:?}");
    assert!(
        env.contains_key("PATH"),
        "environment is inherited otherwise"
    );
    assert!(!rec.to_string().contains("leaky-value"));
    s.handle.shutdown().await;
}

#[tokio::test]
async fn connects_only_to_loopback_and_after_ready() {
    let r = rig("");
    let mut s = start(&r, Vec::new(), Scrubber::default(), fast());
    running(&mut s).await;
    // The config names a loopback listener and the fake bound exactly that; Running means the
    // supervisor connected to it.
    assert!(
        std::fs::read_to_string(r.root.join("config"))
            .unwrap()
            .contains(&format!(
                "ctrl_tcp_listen 127.0.0.1:{}\n",
                config_port(&r.root)
            ))
    );
    s.handle.shutdown().await;

    // A child that never listens is killed after the ready timeout and counted as a failed start.
    let r = rig("");
    std::fs::write(r.root.join("fake_never_ready"), "").unwrap();
    let mut t = fast();
    t.ready_timeout = Duration::from_millis(300);
    let mut s = start(&r, Vec::new(), Scrubber::default(), t);
    let st = tokio::time::timeout(
        WAIT,
        s.state
            .wait_for(|st| matches!(st, EngineState::Restarting { .. })),
    )
    .await
    .unwrap()
    .unwrap()
    .clone();
    assert!(matches!(st, EngineState::Restarting { attempt: 1, .. }));
    let pid = record(&r)["pid"].as_u64().unwrap();
    assert!(!alive(pid), "the unready child was killed");
    let st = tokio::time::timeout(
        WAIT,
        s.state
            .wait_for(|st| matches!(st, EngineState::Restarting { attempt: 2, .. })),
    )
    .await;
    assert!(st.is_ok(), "second failed start is counted");
    s.handle.shutdown().await;
}

#[tokio::test]
async fn password_path() {
    let r = rig(concat!(
        "{\"expect\":{\"command\":\"uanew\"}}\n",
        "{\"emit\":{\"response\":true,\"ok\":true,\"data\":\"Creating UA <sip:owner@sip.example.com;transport=tls>;auth_pass=pw-secret-1\",\"token\":\"$token\"}}\n",
        "{\"emit\":{\"event\":true,\"type\":\"REGISTER_OK\",\"class\":\"register\",\"accountaor\":\"sip:owner@sip.example.com\",\"param\":\"200 OK\"}}\n",
        "{\"expect\":{\"command\":\"uanew\"}}\n",
        "{\"emit\":{\"response\":true,\"ok\":true,\"data\":\"Creating UA ;auth_pass=pw-secret-1\",\"token\":\"$token\"}}\n",
    ));
    let secret = || Secret::new("pw-secret-1".into());
    let mut s = start(
        &r,
        vec![(account("owner"), secret())],
        Scrubber::default(),
        fast(),
    );
    // The accounts file never holds the password, not even while baresip loads it.
    assert_eq!(
        next_event(&mut s).await,
        SipEvent::Registered {
            aor: "sip:owner@sip.example.com".into()
        }
    );
    running(&mut s).await;
    assert_eq!(record(&r)["accounts"], "");
    assert!(
        !std::fs::read_to_string(r.root.join("accounts"))
            .unwrap()
            .contains("auth_pass")
    );
    // The password travelled over uanew.
    let frames = received(&r);
    assert_eq!(frames[0]["command"], "uanew");
    let params = frames[0]["params"].as_str().unwrap();
    assert!(params.contains("auth_pass=\"pw-secret-1\""), "{params}");
    assert!(params.contains("transport=tls"));

    // A uanew sent through the handle (same account) is answered without the echoed password.
    let resp = s
        .handle
        .command(Command::UaNew(account("owner")))
        .await
        .unwrap();
    assert!(resp.ok);
    assert_eq!(resp.data, "");
    assert!(!format!("{resp:?}").contains("pw-secret"));
    assert!(
        received(&r)[1]["params"]
            .as_str()
            .unwrap()
            .contains("auth_pass")
    );
    // No uanew answer reached the event stream.
    s.handle.shutdown().await;
    while let Some(ev) = s.events.recv().await {
        assert!(!matches!(ev, SipEvent::Response { .. }), "{ev:?}");
        assert!(!format!("{ev:?}").contains("pw-secret"));
    }
    assert!(!s.handle.stderr_tail().join("\n").contains("pw-secret"));
}

#[tokio::test]
async fn stdout_tail_is_scrubbed_and_bounded() {
    let mut script = String::from("{\"print\":\"login with pw-tail-secret ok\"}\n");
    for i in 0..250 {
        script.push_str(&format!("{{\"print\":\"line {i}\"}}\n"));
    }
    let r = rig(&script);
    let mut scrubber = Scrubber::default();
    scrubber.add(&Secret::new("pw-tail-secret".into()));
    let mut s = start(&r, Vec::new(), scrubber, fast());
    running(&mut s).await;
    let tail = loop {
        let t = s.handle.stderr_tail();
        if t.last().is_some_and(|l| l == "line 249") {
            break t;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(tail.len(), 200);
    assert!(tail.iter().all(|l| !l.contains("pw-tail-secret")));
    s.handle.shutdown().await;

    let r = rig("{\"print\":\"login with pw-tail-secret ok\"}\n");
    let mut scrubber = Scrubber::default();
    scrubber.add(&Secret::new("pw-tail-secret".into()));
    let s = start(&r, Vec::new(), scrubber, fast());
    let tail = loop {
        let t = s.handle.stderr_tail();
        if t.iter().any(|l| l.contains("login")) {
            break t;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(tail.contains(&"login with *** ok".to_owned()), "{tail:?}");
    s.handle.shutdown().await;
}

#[tokio::test]
async fn pending_commands_fail_when_child_dies() {
    let r = rig("{\"expect\":{\"command\":\"hold\"}}\n{\"exit\":0}\n");
    let mut s = start(&r, Vec::new(), Scrubber::default(), fast());
    running(&mut s).await;
    let res = s.handle.command(Command::Hold { call: cid("abc") }).await;
    assert_eq!(res.unwrap_err(), ControlError::Closed);
    tokio::time::timeout(
        WAIT,
        s.state
            .wait_for(|st| matches!(st, EngineState::Restarting { .. })),
    )
    .await
    .unwrap()
    .unwrap();
    s.handle.shutdown().await;
}

#[tokio::test]
async fn closed_events_for_all_calls_on_death() {
    let r = rig(concat!(
        "{\"emit\":{\"event\":true,\"type\":\"CALL_INCOMING\",\"id\":\"abc\",\"peeruri\":\"sip:a@h\"}}\n",
        "{\"emit\":{\"event\":true,\"type\":\"CALL_ESTABLISHED\",\"id\":\"def\"}}\n",
        "{\"emit\":{\"event\":true,\"type\":\"CALL_CLOSED\",\"id\":\"def\",\"param\":\"Connection reset by peer\"}}\n",
        "{\"expect\":{\"command\":\"dial\"}}\n",
        "{\"emit\":{\"response\":true,\"ok\":true,\"data\":\"call id: ghi\\n\",\"token\":\"$token\"}}\n",
        "{\"expect\":{\"command\":\"hold\"}}\n",
        "{\"exit\":0}\n",
    ));
    let mut s = start(&r, Vec::new(), Scrubber::default(), fast());
    assert!(matches!(
        next_event(&mut s).await,
        SipEvent::Incoming { .. }
    ));
    assert_eq!(
        next_event(&mut s).await,
        SipEvent::Established { call: cid("def") }
    );
    assert!(
        matches!(next_event(&mut s).await, SipEvent::Closed { call, .. } if call == cid("def"))
    );
    let n = Dialable::new("+1 438 555 0100", CountryCode(1)).unwrap();
    let resp = s.handle.command(Command::Dial(n)).await.unwrap();
    assert_eq!(resp.data, "call id: ghi\n");
    let res = s.handle.command(Command::Hold { call: cid("abc") }).await;
    assert_eq!(res.unwrap_err(), ControlError::Closed);
    let mut closed = Vec::new();
    for _ in 0..2 {
        match next_event(&mut s).await {
            SipEvent::Closed { call, .. } => closed.push(call.to_string()),
            other => panic!("unexpected {other:?}"),
        }
    }
    closed.sort();
    assert_eq!(closed, ["abc", "ghi"]);
    s.handle.shutdown().await;
}

#[test]
fn backoff_is_1s_2s_4s_capped_at_60s() {
    let t = Timing::default();
    let secs: Vec<u64> = (1..=9).map(|a| t.backoff(a).as_secs()).collect();
    assert_eq!(secs, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
    assert_eq!(t.backoff(1000).as_secs(), 60);
    assert_eq!(t.stable_after, Duration::from_secs(300));
}

async fn restart_attempts(s: &mut Started, root: &Path, n: usize) -> Vec<(u32, u16)> {
    let mut seen = Vec::new();
    while seen.len() < n {
        let st = tokio::time::timeout(
            WAIT,
            s.state
                .wait_for(|st| matches!(st, EngineState::Restarting { .. })),
        )
        .await
        .unwrap()
        .unwrap()
        .clone();
        if let EngineState::Restarting { attempt, until } = st {
            let port = config_port(root);
            if seen.last() != Some(&(attempt, port)) {
                seen.push((attempt, port));
            }
            tokio::time::sleep_until(until).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    seen
}

#[tokio::test]
async fn restarts_with_backoff_and_a_fresh_port_each_time() {
    let r = rig("{\"exit\":1}\n");
    let mut s = start(&r, Vec::new(), Scrubber::default(), fast());
    let seen = restart_attempts(&mut s, &r.root, 4).await;
    let attempts: Vec<u32> = seen.iter().map(|(a, _)| *a).collect();
    assert_eq!(attempts, [1, 2, 3, 4]);
    let mut ports: Vec<u16> = seen.iter().map(|(_, p)| *p).collect();
    ports.sort();
    ports.dedup();
    assert!(ports.len() >= 2, "a fresh port per start: {seen:?}");
    // While down, commands are refused rather than queued.
    s.state
        .wait_for(|st| matches!(st, EngineState::Restarting { .. }))
        .await
        .unwrap();
    let res = s.handle.command(Command::Mute(true)).await;
    assert!(matches!(
        res,
        Err(ControlError::NotRunning | ControlError::Closed)
    ));
    s.handle.shutdown().await;
}

#[tokio::test]
async fn failure_count_resets_after_a_stable_run() {
    // Every run stays connected for 600 ms, longer than `stable_after`, so the count resets.
    let r = rig("{\"sleep_ms\":600}\n{\"exit\":1}\n");
    let mut t = fast();
    t.stable_after = Duration::from_millis(300);
    let mut s = start(&r, Vec::new(), Scrubber::default(), t);
    for _ in 0..3 {
        let st = tokio::time::timeout(
            WAIT,
            s.state
                .wait_for(|st| matches!(st, EngineState::Restarting { .. })),
        )
        .await
        .unwrap()
        .unwrap()
        .clone();
        assert!(
            matches!(st, EngineState::Restarting { attempt: 1, .. }),
            "{st:?}"
        );
        tokio::time::timeout(WAIT, s.state.wait_for(|st| *st == EngineState::Running))
            .await
            .unwrap()
            .unwrap();
    }
    s.handle.shutdown().await;
}

#[tokio::test]
async fn oversize_and_garbage_frames_close_the_connection_and_restart() {
    for raw in ["99999:", "70000:xx", "garbage!!", "3:abcX", "2:{x},"] {
        let r = rig(&format!(
            "{{\"expect\":{{\"command\":\"hold\"}}}}\n{{\"raw\":{}}}\n",
            serde_json::to_string(raw).unwrap()
        ));
        let mut s = start(&r, Vec::new(), Scrubber::default(), fast());
        running(&mut s).await;
        let pid = record(&r)["pid"].as_u64().unwrap();
        let res = s.handle.command(Command::Hold { call: cid("abc") }).await;
        assert_eq!(res.unwrap_err(), ControlError::Closed, "{raw}");
        tokio::time::timeout(
            WAIT,
            s.state
                .wait_for(|st| matches!(st, EngineState::Restarting { .. })),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!alive(pid), "child killed after {raw}");
        // The supervisor restarts and serves again (no panic).
        running(&mut s).await;
        assert_ne!(record(&r)["pid"].as_u64().unwrap(), pid);
        s.handle.shutdown().await;
    }
}

#[tokio::test]
async fn responses_correlate_by_token_out_of_order() {
    let r = rig(concat!(
        "{\"expect\":{\"command\":\"hold\"}}\n",
        "{\"expect\":{\"command\":\"resume\"}}\n",
        "{\"emit\":{\"response\":true,\"ok\":true,\"data\":\"second\",\"token\":\"$token1\"}}\n",
        "{\"emit\":{\"response\":true,\"ok\":false,\"data\":\"first\",\"token\":\"$token0\"}}\n",
        "{\"emit\":{\"response\":true,\"ok\":true,\"data\":\"stray\",\"token\":\"424242\"}}\n",
    ));
    let mut s = start(&r, Vec::new(), Scrubber::default(), fast());
    running(&mut s).await;
    let (a, b) = tokio::join!(
        s.handle.command(Command::Hold { call: cid("abc") }),
        s.handle.command(Command::Resume { call: cid("abc") }),
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!((a.ok, a.data.as_str()), (false, "first"));
    assert_eq!((b.ok, b.data.as_str()), (true, "second"));
    s.handle.shutdown().await;
}

#[tokio::test]
async fn command_timeout_removes_the_pending_entry() {
    let r = rig(concat!(
        "{\"expect\":{\"command\":\"hold\"}}\n",
        "{\"sleep_ms\":700}\n",
        "{\"emit\":{\"response\":true,\"ok\":true,\"data\":\"late\",\"token\":\"$token\"}}\n",
        "{\"expect\":{\"command\":\"resume\"}}\n",
        "{\"emit\":{\"response\":true,\"ok\":true,\"data\":\"fresh\",\"token\":\"$token\"}}\n",
    ));
    let mut t = fast();
    t.command_timeout = Duration::from_millis(250);
    let mut s = start(&r, Vec::new(), Scrubber::default(), t);
    running(&mut s).await;
    let res = s.handle.command(Command::Hold { call: cid("abc") }).await;
    assert_eq!(res.unwrap_err(), ControlError::Timeout);
    // The late answer is ignored and the channel keeps working.
    tokio::time::sleep(Duration::from_millis(600)).await;
    let ok = s
        .handle
        .command(Command::Resume { call: cid("abc") })
        .await
        .unwrap();
    assert_eq!(ok.data, "fresh");
    assert_eq!(*s.state.borrow(), EngineState::Running);
    s.handle.shutdown().await;
}

#[tokio::test]
async fn emergency_numbers_cannot_become_a_dial_command_and_nothing_is_written() {
    let r = rig("");
    let mut s = start(&r, Vec::new(), Scrubber::default(), fast());
    running(&mut s).await;
    // `Dialable` refuses emergency numbers, so no `Command::Dial` can be built for them; the
    // encoder behind it refuses again (see the protocol tests). Nothing is written either way.
    for n in ["911", "9-1-1", "+1 911", "112", "+44 999"] {
        assert!(Dialable::new(n, CountryCode(1)).is_err(), "{n}");
    }
    // A normal dial is the only thing that ever produces a frame.
    assert!(received(&r).is_empty());
    s.handle.shutdown().await;
    assert!(received(&r).iter().all(|f| f["command"] != "dial"));
}

#[tokio::test]
async fn shutdown_stops_the_child_and_refuses_commands() {
    let r = rig("");
    let mut s = start(&r, Vec::new(), Scrubber::default(), fast());
    running(&mut s).await;
    let pid = record(&r)["pid"].as_u64().unwrap();
    s.handle.shutdown().await;
    assert!(!alive(pid));
    let res = s.handle.command(Command::Mute(true)).await;
    assert_eq!(res.unwrap_err(), ControlError::NotRunning);
}

#[tokio::test]
async fn missing_binary_is_failed_not_retried() {
    let r = rig("");
    let profile = PrivateProfile::create(&r.root, &ProfileConfig::new(1)).unwrap();
    let bin = BaresipBinary {
        path: r.root.join("no-such-baresip"),
        version: "1.1.0".into(),
    };
    let (handle, _events, mut state) =
        Supervisor::start_with_timing(bin, profile, Vec::new(), Scrubber::default(), fast());
    let st = tokio::time::timeout(
        WAIT,
        state.wait_for(|s| matches!(s, EngineState::Failed(_))),
    )
    .await
    .unwrap()
    .unwrap()
    .clone();
    assert!(matches!(st, EngineState::Failed(_)));
    assert_eq!(
        handle.command(Command::Mute(true)).await.unwrap_err(),
        ControlError::NotRunning
    );
}

#[tokio::test]
async fn output_line_cut_at_the_limit_never_leaves_part_of_a_secret() {
    // The secret starts 6 bytes before the 4096-byte cut.
    let line = format!("{}zq9-straddle-secret{}", "a".repeat(4090), "b".repeat(100));
    let r = rig(&format!(
        "{{\"print\":\"{line}\"}}\n{{\"print\":\"after\"}}\n"
    ));
    let mut scrubber = Scrubber::default();
    scrubber.add(&Secret::new("zq9-straddle-secret".into()));
    let s = start(&r, Vec::new(), scrubber, fast());
    let tail = loop {
        let t = s.handle.stderr_tail();
        if t.iter().any(|l| l == "after") {
            break t;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let long = tail.iter().find(|l| l.starts_with("aaaa")).unwrap();
    assert!(long.ends_with("…[truncated]"));
    assert!(!long.contains("zq9"), "no fragment of the secret survives");
    s.handle.shutdown().await;
}

#[tokio::test]
async fn consumer_that_never_drains_cannot_stall_shutdown() {
    let mut script = String::new();
    for _ in 0..400 {
        script.push_str("{\"emit\":{\"event\":true,\"type\":\"CALL_DTMF_START\",\"id\":\"abc\",\"param\":\"1\"}}\n");
    }
    let r = rig(&script);
    let mut s = start(&r, Vec::new(), Scrubber::default(), fast());
    running(&mut s).await;
    let pid = record(&r)["pid"].as_u64().unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    // `s.events` is never read.
    tokio::time::timeout(Duration::from_secs(8), s.handle.shutdown())
        .await
        .expect("shutdown completes");
    assert!(!alive(pid));
}

#[tokio::test]
async fn own_uanew_that_times_out_reports_registration_failed() {
    let r = rig("{\"expect\":{\"command\":\"uanew\"}}\n");
    let mut t = fast();
    t.command_timeout = Duration::from_millis(250);
    let mut s = start(
        &r,
        vec![(account("owner"), Secret::new("pw-timeout-1".into()))],
        Scrubber::default(),
        t,
    );
    assert_eq!(
        next_event(&mut s).await,
        SipEvent::RegistrationFailed {
            aor: "sip:owner@sip.example.com".into(),
            reason: "timeout".into()
        }
    );
    s.handle.shutdown().await;
}

#[tokio::test]
async fn silent_listener_gets_no_password() {
    let r = rig("");
    std::fs::write(r.root.join("fake_mute"), "").unwrap();
    let mut t = fast();
    t.ready_timeout = Duration::from_millis(300);
    let mut s = start(
        &r,
        vec![(account("owner"), Secret::new("pw-squat-1".into()))],
        Scrubber::default(),
        t,
    );
    let st = tokio::time::timeout(
        WAIT,
        s.state
            .wait_for(|st| matches!(st, EngineState::Restarting { .. })),
    )
    .await
    .unwrap()
    .unwrap()
    .clone();
    assert!(matches!(st, EngineState::Restarting { attempt: 1, .. }));
    assert!(
        received(&r).iter().all(|f| f["command"] != "uanew"),
        "{:?}",
        received(&r)
    );
    assert!(
        !std::fs::read_to_string(r.root.join("fake_received.jsonl"))
            .unwrap_or_default()
            .contains("pw-squat-1")
    );
    s.handle.shutdown().await;
}

/// Not a test of its own: the body of "the app" for the tests that kill it. It does nothing
/// unless the parent test names a profile folder.
#[tokio::test]
async fn app_helper() {
    let Some(root) = std::env::var_os("PHONE_SIP_APP_HELPER_ROOT") else {
        return;
    };
    let r = Rig {
        _dir: None,
        root: PathBuf::from(root),
    };
    let mut s = start(&r, Vec::new(), Scrubber::default(), fast());
    running(&mut s).await;
    tokio::time::sleep(Duration::from_secs(120)).await;
}

/// True while the process exists and is not a zombie waiting for a reaper.
#[cfg(target_os = "linux")]
fn running_process(pid: u64) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
        s.rsplit(')')
            .next()
            .is_some_and(|t| !t.trim_start().starts_with('Z'))
    })
}

#[cfg(target_os = "linux")]
async fn recorded_pid(r: &Rig) -> u64 {
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        if let Ok(text) = std::fs::read_to_string(r.root.join("fake_record.json"))
            && let Ok(v) = serde_json::from_str::<Value>(&text)
            && let Some(pid) = v["pid"].as_u64()
        {
            return pid;
        }
        assert!(std::time::Instant::now() < deadline, "fake baresip started");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn baresip_ends_when_the_app_is_killed() {
    let r = rig("");
    let mut app = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "app_helper", "--nocapture"])
        .env("PHONE_SIP_APP_HELPER_ROOT", &r.root)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let pid = recorded_pid(&r).await;
    assert!(running_process(pid));
    app.kill().unwrap();
    app.wait().unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while running_process(pid) && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let gone = !running_process(pid);
    if !gone {
        // SAFETY: `pid` is the fake baresip this test started.
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    }
    assert!(gone, "baresip outlived the app");
}

#[cfg(target_os = "linux")]
#[test]
fn a_runtime_thread_that_ends_leaves_baresip_running() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_keep_alive(Duration::from_millis(50))
        .enable_all()
        .build()
        .unwrap();
    let r = rig("");
    let pid = rt.block_on(async {
        let mut s = start(&r, Vec::new(), Scrubber::default(), fast());
        running(&mut s).await;
        let pid = recorded_pid(&r).await;
        // The only worker hands its role to a new thread while it blocks, and a thread idle
        // for longer than the keep-alive ends.
        tokio::spawn(async {
            tokio::task::block_in_place(|| std::thread::sleep(Duration::from_millis(200)));
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(
            running_process(pid),
            "baresip was killed with a runtime thread"
        );
        s.handle.shutdown().await;
        pid
    });
    assert!(!running_process(pid));
    drop(rt);
}
