//! `OmpHost` against the scripted fake omp (`src/bin/fake_omp.rs`), which
//! serves a whole profile from `<profile>/agent/fake/`.
//! Run with `cargo test -p omp --features fake-omp host`.
#![cfg(all(feature = "fake-omp", unix))]

mod host {
    use omp::{
        Event, HostError, HostLimits, LiveSession, ModelRef, OmpBinary, OmpHost, ProfileDir,
        Version,
    };
    use serde_json::{Value, json};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");
    const SESSION: &str = "01a2861c-30e3-7067-bb24-202f07fd34cf";

    struct Fake {
        root: tempfile::TempDir,
        cwd: tempfile::TempDir,
    }

    impl Fake {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(root.path().join("agent/fake")).unwrap();
            Self {
                root,
                cwd: tempfile::tempdir().unwrap(),
            }
        }

        fn dir(&self) -> PathBuf {
            self.root.path().join("agent/fake")
        }

        fn cwd(&self) -> PathBuf {
            self.cwd.path().to_path_buf()
        }

        /// `script.jsonl` serves every child without a numbered script.
        fn script(&self, steps: Vec<Value>) {
            self.write("script.jsonl", steps);
        }

        /// `script.<n>.jsonl` serves the n-th child started.
        fn script_n(&self, n: usize, steps: Vec<Value>) {
            self.write(&format!("script.{n}.jsonl"), steps);
        }

        fn write(&self, name: &str, steps: Vec<Value>) {
            let text: String = steps.iter().map(|s| format!("{s}\n")).collect();
            std::fs::write(self.dir().join(name), text).unwrap();
        }

        fn put(&self, name: &str, text: &str) {
            std::fs::write(self.dir().join(name), text).unwrap();
        }

        fn host(&self, limits: HostLimits) -> OmpHost {
            let binary = OmpBinary {
                path: PathBuf::from(env!("CARGO_BIN_EXE_fake_omp")),
                version: Version {
                    major: 19,
                    minor: 7,
                    patch: 1,
                },
            };
            OmpHost::new(binary, ProfileDir::new(self.root.path()), limits)
        }

        fn lines(&self, name: &str) -> Vec<Value> {
            std::fs::read_to_string(self.dir().join(name))
                .unwrap_or_default()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect()
        }

        /// One record per child started: `pid`, `argv`, `cwd`, `env`.
        fn spawns(&self) -> Vec<Value> {
            self.lines("capture.jsonl")
                .into_iter()
                .filter(|r| r.get("pid").is_some())
                .collect()
        }

        /// Commands the children read from stdin, in arrival order.
        fn commands(&self) -> Vec<Value> {
            self.lines("capture.jsonl")
                .into_iter()
                .filter_map(|r| r.get("frame").cloned())
                .collect()
        }

        fn command_types(&self) -> Vec<String> {
            self.commands()
                .iter()
                .map(|c| c["type"].as_str().unwrap().to_owned())
                .collect()
        }
    }

    fn handshake() -> Vec<Value> {
        let startup: Vec<Value> =
            std::fs::read_to_string(Path::new(FIXTURES).join("startup.jsonl"))
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
        let mut reply = startup.last().unwrap().clone();
        reply["id"] = json!("$negotiate_protocol");
        vec![
            json!({"send": startup[0]}),
            json!({"expect": {"type": "negotiate_protocol", "protocolVersion": 2}}),
            json!({"send": reply}),
        ]
    }

    fn steps(extra: Vec<Value>) -> Vec<Value> {
        let mut all = handshake();
        all.extend(extra);
        all
    }

    /// A child that opens `session` and answers `open_session` after `delay_ms`.
    fn opens(session: &str, delay_ms: u64) -> Vec<Value> {
        steps(vec![
            json!({"expect": {"type": "open_session", "sessionId": session}, "as": "open"}),
            json!({"sleep_ms": delay_ms}),
            json!({"reply": "open", "data": {"cancelled": false, "resumed": true, "sessionId": session}}),
        ])
    }

    fn agent_start() -> Value {
        json!({"send": {"type": "agent_start"}})
    }

    fn settled() -> Value {
        json!({"send": {"type": "session_settled"}})
    }

    fn defaults() -> HostLimits {
        HostLimits::default()
    }

    async fn within<F: Future>(f: F) -> F::Output {
        tokio::time::timeout(Duration::from_secs(20), f)
            .await
            .expect("timed out")
    }

    /// Polls `check` in real time.
    async fn until(mut check: impl FnMut() -> bool) {
        within(async {
            while !check() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
    }

    fn find(host: &OmpHost, id: &str) -> Option<LiveSession> {
        host.live().into_iter().find(|s| s.session_id == id)
    }

    /// Waits until the child with pid `pid` is gone (Linux only).
    async fn assert_gone(pid: u64) {
        #[cfg(target_os = "linux")]
        {
            let proc_dir = PathBuf::from(format!("/proc/{pid}"));
            until(|| !proc_dir.exists()).await;
        }
        #[cfg(not(target_os = "linux"))]
        let _ = pid;
    }

    fn pid_of(spawn: &Value) -> u64 {
        spawn["pid"].as_u64().unwrap()
    }

    #[tokio::test]
    async fn missing_cwd_fails_before_spawn() {
        let fake = Fake::new();
        let host = fake.host(defaults());
        let missing = fake.cwd().join("no-such-dir");
        let err = host
            .start_session(missing.clone(), None)
            .await
            .err()
            .unwrap();
        assert!(matches!(&err, HostError::WorkingDirMissing(p) if *p == missing));
        let err = host
            .resume_session(SESSION, &missing, None)
            .await
            .err()
            .unwrap();
        assert!(matches!(&err, HostError::WorkingDirMissing(p) if *p == missing));
        // Not even `omp config get` or a lease check ran, let alone a child.
        assert!(fake.lines("calls.jsonl").is_empty());
        assert!(fake.spawns().is_empty());
        assert!(host.live().is_empty());
    }

    #[tokio::test]
    async fn yolo_approval_mode_refuses_to_spawn() {
        let fake = Fake::new();
        fake.script(handshake());
        fake.put("approval", "yolo\n");
        let host = fake.host(defaults());
        let err = host.start_session(fake.cwd(), None).await.err().unwrap();
        assert!(matches!(&err, HostError::UnsafeApprovalMode { found } if found == "yolo"));
        let err = host
            .resume_session(SESSION, &fake.cwd(), None)
            .await
            .err()
            .unwrap();
        assert!(matches!(err, HostError::UnsafeApprovalMode { .. }));
        let calls = fake.lines("calls.jsonl");
        assert!(!calls.is_empty());
        assert_eq!(
            calls[0]["argv"],
            json!(["config", "get", "tools.approvalMode", "--json"])
        );
        assert!(fake.spawns().is_empty(), "a child started under yolo");
        assert!(host.live().is_empty());
    }

    #[tokio::test]
    async fn start_session_spawns_rpc_ui_child_with_session_id_in_cwd() {
        let fake = Fake::new();
        fake.script(handshake());
        let host = fake.host(defaults());
        let handle = within(host.start_session(fake.cwd(), None)).await.unwrap();
        assert!(!handle.session_id.is_empty());
        let spawns = fake.spawns();
        assert_eq!(spawns.len(), 1);
        let argv = spawns[0]["argv"].as_array().unwrap();
        let args: Vec<&str> = argv.iter().skip(1).map(|a| a.as_str().unwrap()).collect();
        assert_eq!(
            args,
            [
                "--mode",
                "rpc-ui",
                "--session-id",
                handle.session_id.as_str()
            ]
        );
        let spawn_cwd = std::fs::canonicalize(spawns[0]["cwd"].as_str().unwrap()).unwrap();
        assert_eq!(spawn_cwd, std::fs::canonicalize(fake.cwd()).unwrap());
        let env: Vec<&str> = spawns[0]["env"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(env.contains(&"PI_CODING_AGENT_DIR"));
        let live = host.live();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].session_id, handle.session_id);
        assert_eq!(live[0].cwd, fake.cwd());
        assert!(!live[0].busy);
        host.shutdown(false).await;
        assert_gone(pid_of(&spawns[0])).await;
    }

    #[tokio::test]
    async fn start_session_with_a_model_passes_it_on_the_command_line() {
        let fake = Fake::new();
        fake.script(handshake());
        let host = fake.host(defaults());
        let model = ModelRef {
            provider: "llama.cpp".into(),
            model_id: "local-model".into(),
        };
        within(host.start_session(fake.cwd(), Some(model)))
            .await
            .unwrap();
        let argv = fake.spawns()[0]["argv"].clone();
        let args: Vec<&str> = argv
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap())
            .collect();
        let at = args.iter().position(|a| *a == "--model").unwrap();
        assert_eq!(args[at + 1], "llama.cpp/local-model");
        host.shutdown(false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fifth_session_evicts_oldest_settled_child() {
        let fake = Fake::new();
        // The oldest child is mid-turn, so the second one is the victim.
        fake.script_n(
            0,
            steps(vec![
                agent_start(),
                json!({"expect": {"type": "abort"}}),
                json!({"reply": "abort"}),
            ]),
        );
        fake.script(handshake());
        let host = fake.host(defaults());
        let mut ids = Vec::new();
        for _ in 0..4 {
            let handle = within(host.start_session(fake.cwd(), None)).await.unwrap();
            ids.push(handle.session_id);
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        until(|| find(&host, &ids[0]).is_some_and(|s| s.busy)).await;
        let victim_pid = pid_of(&fake.spawns()[1]);

        let fifth = within(host.start_session(fake.cwd(), None)).await.unwrap();

        assert!(find(&host, &ids[1]).is_none(), "the settled child stayed");
        for id in [&ids[0], &ids[2], &ids[3], &fifth.session_id] {
            assert!(find(&host, id).is_some(), "{id} was evicted");
        }
        assert_eq!(host.live().len(), 4);
        assert_gone(victim_pid).await;
        host.shutdown(true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fifth_session_with_all_busy_returns_too_many_live() {
        let fake = Fake::new();
        fake.script(steps(vec![agent_start()]));
        let host = fake.host(HostLimits {
            max_live: 4,
            ..defaults()
        });
        let mut ids = Vec::new();
        for _ in 0..4 {
            ids.push(
                within(host.start_session(fake.cwd(), None))
                    .await
                    .unwrap()
                    .session_id,
            );
        }
        until(|| host.live().iter().filter(|s| s.busy).count() == 4).await;

        let err = within(host.start_session(fake.cwd(), None))
            .await
            .err()
            .unwrap();
        assert!(matches!(err, HostError::TooManyLive));
        assert_eq!(host.live().len(), 4);
        assert_eq!(fake.spawns().len(), 4, "a fifth child started");
        host.shutdown(false).await;
    }

    #[tokio::test]
    async fn settled_idle_child_is_parked_after_idle_park() {
        let fake = Fake::new();
        fake.script(steps(vec![agent_start(), settled()]));
        let host = fake.host(defaults());
        let handle = within(host.start_session(fake.cwd(), None)).await.unwrap();
        let id = handle.session_id.clone();
        drop(handle);
        // Settled again after its turn.
        let mut events = host.take_events(&id).unwrap();
        while within(events.recv()).await.unwrap() != Event::SessionSettled {}
        assert!(!find(&host, &id).unwrap().busy);
        let pid = pid_of(&fake.spawns()[0]);

        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(599)).await;
        assert!(find(&host, &id).is_some(), "parked before idle_park");
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::time::resume();

        until(|| host.live().is_empty()).await;
        assert_gone(pid).await;
    }

    #[tokio::test]
    async fn a_turn_in_progress_is_never_parked() {
        let fake = Fake::new();
        // Mid-turn: agent_start but no session_settled.
        fake.script(steps(vec![agent_start()]));
        let host = fake.host(defaults());
        let id = within(host.start_session(fake.cwd(), None))
            .await
            .unwrap()
            .session_id;
        until(|| find(&host, &id).is_some_and(|s| s.busy)).await;

        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(3600)).await;
        tokio::time::resume();
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert!(find(&host, &id).is_some_and(|s| s.busy));
        host.shutdown(false).await;
    }

    #[tokio::test]
    async fn parked_session_resumes_with_open_session() {
        let fake = Fake::new();
        fake.script_n(0, handshake());
        fake.script_n(1, opens(SESSION, 0));
        let host = fake.host(defaults());
        let first = within(host.start_session(fake.cwd(), None)).await.unwrap();
        drop(first);

        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(601)).await;
        tokio::time::resume();
        until(|| host.live().is_empty()).await;

        // The parked session comes back under its own id, in a new child.
        let again = within(host.resume_session(SESSION, &fake.cwd(), None))
            .await
            .unwrap();
        assert_eq!(again.session_id, SESSION);
        let spawns = fake.spawns();
        assert_eq!(spawns.len(), 2);
        let args: Vec<&str> = spawns[1]["argv"]
            .as_array()
            .unwrap()
            .iter()
            .skip(1)
            .map(|a| a.as_str().unwrap())
            .collect();
        assert_eq!(args, ["--mode", "rpc-ui"]);
        assert_eq!(
            fake.command_types(),
            ["negotiate_protocol", "negotiate_protocol", "open_session"]
        );
        let lease = json!(["session", "lease", "--json", "--", SESSION]);
        assert!(
            fake.lines("calls.jsonl")
                .iter()
                .any(|call| call["argv"] == lease),
            "no lease check before the resume"
        );
        assert_eq!(find(&host, SESSION).unwrap().cwd, fake.cwd());
        host.shutdown(false).await;
    }

    #[tokio::test]
    async fn session_held_elsewhere_is_in_use() {
        let fake = Fake::new();
        fake.script(opens(SESSION, 0));
        fake.put(
            "lease.json",
            &format!(r#"{{"held":["{SESSION}"],"unknown":[]}}"#),
        );
        let host = fake.host(defaults());
        let err = host
            .resume_session(SESSION, &fake.cwd(), None)
            .await
            .err()
            .unwrap();
        assert!(matches!(err, HostError::InUse));
        assert!(
            fake.spawns().is_empty(),
            "a child started for a held session"
        );
        assert!(host.live().is_empty());
        // Once the other omp lets go, the same call works.
        fake.put("lease.json", r#"{"held":[],"unknown":[]}"#);
        within(host.resume_session(SESSION, &fake.cwd(), None))
            .await
            .unwrap();
        host.shutdown(false).await;
    }

    #[tokio::test]
    async fn shutdown_with_abort_sends_abort_then_closes() {
        let fake = Fake::new();
        fake.script(steps(vec![
            agent_start(),
            json!({"expect": {"type": "abort"}}),
            json!({"reply": "abort"}),
            json!({"expect_eof": true}),
        ]));
        let host = fake.host(defaults());
        let id = within(host.start_session(fake.cwd(), None))
            .await
            .unwrap()
            .session_id;
        until(|| find(&host, &id).is_some_and(|s| s.busy)).await;
        let pid = pid_of(&fake.spawns()[0]);

        let started = std::time::Instant::now();
        within(host.shutdown(true)).await;

        assert!(host.live().is_empty());
        assert_eq!(fake.command_types(), ["negotiate_protocol", "abort"]);
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "the child had to be killed instead of closed"
        );
        assert_gone(pid).await;
    }

    #[tokio::test]
    async fn shutdown_without_abort_only_closes_and_is_idempotent() {
        let fake = Fake::new();
        fake.script(steps(vec![agent_start(), json!({"expect_eof": true})]));
        let host = fake.host(defaults());
        let id = within(host.start_session(fake.cwd(), None))
            .await
            .unwrap()
            .session_id;
        until(|| find(&host, &id).is_some_and(|s| s.busy)).await;
        let pid = pid_of(&fake.spawns()[0]);

        tokio::join!(host.shutdown(false), host.shutdown(false));
        host.shutdown(false).await;

        assert!(host.live().is_empty());
        assert_eq!(fake.command_types(), ["negotiate_protocol"]);
        assert_gone(pid).await;
    }

    #[tokio::test]
    async fn nothing_starts_after_shutdown() {
        let fake = Fake::new();
        fake.script(handshake());
        let host = fake.host(defaults());
        host.shutdown(true).await;
        let err = host.start_session(fake.cwd(), None).await.err().unwrap();
        assert!(matches!(err, HostError::ShuttingDown));
        let err = host
            .resume_session(SESSION, &fake.cwd(), None)
            .await
            .err()
            .unwrap();
        assert!(matches!(err, HostError::ShuttingDown));
        assert!(fake.spawns().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_during_a_resume_leaves_no_child() {
        let fake = Fake::new();
        // open_session answers late, so the resume is still in flight.
        fake.script(opens(SESSION, 500));
        let host = Arc::new(fake.host(defaults()));
        let resume = {
            let host = Arc::clone(&host);
            let cwd = fake.cwd();
            tokio::spawn(async move { host.resume_session(SESSION, &cwd, None).await.err() })
        };
        until(|| fake.command_types().len() >= 2).await;

        within(host.shutdown(true)).await;

        let err = within(resume).await.unwrap();
        assert!(matches!(err, Some(HostError::ShuttingDown)), "{err:?}");
        host.shutdown(true).await;
        assert!(host.live().is_empty());
        assert_gone(pid_of(&fake.spawns()[0])).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_resumes_of_one_session_yield_one_child() {
        let fake = Fake::new();
        fake.script(opens(SESSION, 300));
        let host = fake.host(defaults());
        let cwd = fake.cwd();

        let (a, b) = within(async {
            tokio::join!(
                host.resume_session(SESSION, &cwd, None),
                host.resume_session(SESSION, &cwd, None)
            )
        })
        .await;

        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!(a.session_id, SESSION);
        assert_eq!(b.session_id, SESSION);
        assert!(
            Arc::ptr_eq(&a.client, &b.client),
            "two clients, one session"
        );
        assert_eq!(fake.spawns().len(), 1);
        assert_eq!(host.live().len(), 1);
        host.shutdown(false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_resume_lets_the_waiting_one_try_again() {
        let fake = Fake::new();
        fake.script_n(
            0,
            steps(vec![
                json!({"expect": {"type": "open_session"}, "as": "open"}),
                json!({"sleep_ms": 200}),
                json!({"reply": "open", "error": "disk on fire"}),
            ]),
        );
        fake.script_n(1, opens(SESSION, 0));
        let host = fake.host(defaults());
        let cwd = fake.cwd();

        let (a, b) = within(async {
            tokio::join!(host.resume_session(SESSION, &cwd, None), async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                host.resume_session(SESSION, &cwd, None).await
            })
        })
        .await;

        assert!(matches!(a.err().unwrap(), HostError::Rpc(_)));
        assert!(b.is_ok());
        assert_eq!(fake.spawns().len(), 2);
        assert_eq!(host.live().len(), 1);
        host.shutdown(false).await;
        assert_gone(pid_of(&fake.spawns()[0])).await;
    }

    #[tokio::test]
    async fn unrestorable_model_surfaces_a_typed_error_and_retry_with_model_succeeds() {
        let fake = Fake::new();
        fake.script_n(
            0,
            steps(vec![
                json!({"expect": {"type": "open_session", "sessionId": SESSION}, "as": "open"}),
                json!({"reply": "open", "error": "Could not restore model x/y"}),
            ]),
        );
        fake.script_n(
            1,
            steps(vec![
                json!({"expect": {"type": "open_session", "sessionId": SESSION,
                    "provider": "llama.cpp", "modelId": "local-model"}, "as": "open"}),
                json!({"reply": "open",
                    "data": {"cancelled": false, "resumed": true, "sessionId": SESSION}}),
            ]),
        );
        let host = fake.host(defaults());

        let err = within(host.resume_session(SESSION, &fake.cwd(), None))
            .await
            .err()
            .unwrap();
        assert!(
            matches!(&err, HostError::ModelRestore { saved } if saved == "x/y"),
            "{err:?}"
        );
        assert!(host.live().is_empty());
        assert_gone(pid_of(&fake.spawns()[0])).await;

        let model = ModelRef {
            provider: "llama.cpp".into(),
            model_id: "local-model".into(),
        };
        let handle = within(host.resume_session(SESSION, &fake.cwd(), Some(model)))
            .await
            .unwrap();
        assert_eq!(handle.session_id, SESSION);
        let open = &fake.commands()[3];
        assert_eq!(open["provider"], "llama.cpp");
        assert_eq!(open["modelId"], "local-model");
        host.shutdown(false).await;
    }

    #[tokio::test]
    async fn take_events_delivers_the_childs_events_once() {
        let fake = Fake::new();
        fake.script(steps(vec![agent_start(), settled()]));
        let host = fake.host(defaults());
        let id = within(host.start_session(fake.cwd(), None))
            .await
            .unwrap()
            .session_id;
        let mut events = host.take_events(&id).expect("events");
        assert!(host.take_events(&id).is_none());
        let first = within(events.recv()).await.unwrap();
        assert!(matches!(first, Event::Agent { ref kind, .. } if kind == "agent_start"));
        assert_eq!(within(events.recv()).await.unwrap(), Event::SessionSettled);
        host.shutdown(false).await;
        // The stream ends with the child's exit.
        loop {
            match within(events.recv()).await {
                Some(Event::Exited(_)) | None => break,
                Some(_) => {}
            }
        }
    }

    #[tokio::test]
    async fn a_crashed_child_leaves_the_live_table() {
        let fake = Fake::new();
        fake.script(steps(vec![json!({"sleep_ms": 100}), json!({"exit": 3})]));
        let host = fake.host(defaults());
        within(host.start_session(fake.cwd(), None)).await.unwrap();
        until(|| host.live().is_empty()).await;
    }
}
