//! `OmpHost` against the scripted fake omp (`src/bin/fake_omp.rs`), which
//! serves a whole profile from `<profile>/agent/fake/`.
//! Run with `cargo test -p omp --features fake-omp host`.
#![cfg(all(feature = "fake-omp", unix))]

mod host {
    use omp::{
        EndReason, Event, HostError, HostEvent, HostLimits, LiveSession, ModelRef, OmpBinary,
        OmpHost, ProfileDir, Version,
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

    /// A child that answers one prompt with `then`.
    fn on_prompt(then: Vec<Value>) -> Vec<Value> {
        let mut all = vec![
            json!({"expect": {"type": "prompt"}, "as": "p"}),
            json!({"reply": "p"}),
        ];
        all.extend(then);
        steps(all)
    }

    /// Reads a taken stream until it ends; what came before the end.
    async fn finish(events: &mut tokio::sync::mpsc::Receiver<HostEvent>) -> Vec<HostEvent> {
        let mut all = Vec::new();
        loop {
            let event = within(events.recv()).await.expect("no Ended");
            let ended = matches!(event, HostEvent::Ended { .. });
            all.push(event);
            if ended {
                return all;
            }
        }
    }

    fn reason(events: &[HostEvent]) -> EndReason {
        match events.last() {
            Some(HostEvent::Ended { reason, .. }) => *reason,
            other => panic!("not ended: {other:?}"),
        }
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

    /// The variable names of the first `omp config get` the fake served.
    fn cli_env(fake: &Fake) -> Vec<String> {
        fake.lines("calls.jsonl")[0]["env"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect()
    }

    #[tokio::test]
    async fn custom_provider_key_reaches_only_the_session_child() {
        let fake = Fake::new();
        fake.script(handshake());
        fake.put(
            "../models.yml",
            "providers:\n  lab:\n    apiKey: SOME_NAME\n",
        );
        let host = fake
            .host(defaults())
            .with_env(Vec::new())
            .with_provider_keys(|_, provider| {
                (provider == "lab").then(|| "synthetic-provider-key".into())
            });
        within(host.start_session(fake.cwd(), None)).await.unwrap();
        let spawns = fake.spawns();
        assert!(
            spawns[0]["env"]
                .as_array()
                .unwrap()
                .contains(&json!("SOME_NAME"))
        );
        assert!(
            !spawns[0]["argv"]
                .to_string()
                .contains("synthetic-provider-key")
        );
        assert!(!cli_env(&fake).iter().any(|name| name == "SOME_NAME"));
        host.shutdown(false).await;
    }

    #[tokio::test]
    async fn a_host_over_an_explicit_environment_starts_every_child_and_cli_call_in_it() {
        let fake = Fake::new();
        fake.script(handshake());
        let host = fake.host(defaults()).with_env(vec![
            ("FAKE_BASE".into(), "present".into()),
            ("TEAMS_TOKEN".into(), "never".into()),
        ]);
        within(host.start_session(fake.cwd(), None)).await.unwrap();
        let wanted = |names: &[String]| {
            assert!(names.iter().any(|n| n == "FAKE_BASE"), "{names:?}");
            assert!(
                names.iter().any(|n| n == "PI_CODING_AGENT_DIR"),
                "{names:?}"
            );
            // Nothing of this process's own environment, and TEAMS_* is
            // filtered here as it is everywhere.
            for other in ["PATH", "HOME", "TEAMS_TOKEN"] {
                assert!(!names.iter().any(|n| n == other), "{other} in {names:?}");
            }
        };
        wanted(&cli_env(&fake));
        let child: Vec<String> = fake.spawns()[0]["env"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        wanted(&child);
        host.shutdown(false).await;
    }

    #[tokio::test]
    async fn a_host_without_an_override_inherits_this_processs_environment() {
        let fake = Fake::new();
        fake.script(handshake());
        let host = fake.host(defaults());
        within(host.start_session(fake.cwd(), None)).await.unwrap();
        assert!(cli_env(&fake).iter().any(|n| n == "PATH"));
        host.shutdown(false).await;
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

    /// A stand-in daemon (`fake_omp __omp_worker_daemon`) with this profile's
    /// env: shutdown stops it. One with another config root is left alone.
    #[tokio::test]
    async fn shutdown_stops_this_profiles_daemon_only() {
        let fake = Fake::new();
        let host = fake.host(defaults());
        let profile = ProfileDir::new(fake.root.path());
        let bin = env!("CARGO_BIN_EXE_fake_omp");
        let spawn = |env: Vec<(std::ffi::OsString, std::ffi::OsString)>| {
            std::process::Command::new(bin)
                .arg("__omp_worker_daemon")
                .env_clear()
                .envs(env)
                .stdin(std::process::Stdio::null())
                .spawn()
                .unwrap()
        };
        let mut ours = spawn(profile.child_env(std::iter::empty()));
        let mut other = spawn(vec![(
            "PI_CODING_AGENT_DIR".into(),
            fake.root.path().join("elsewhere/agent").into(),
        )]);
        // Let both exec before the scan reads their /proc entries.
        tokio::time::sleep(Duration::from_millis(300)).await;
        host.shutdown(false).await;
        assert_eq!(host.daemon_stop_error(), None);
        assert!(ours.try_wait().unwrap().is_some(), "our daemon still runs");
        assert!(
            other.try_wait().unwrap().is_none(),
            "the other daemon was stopped"
        );
        other.kill().unwrap();
        other.wait().unwrap();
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
        let mut victim_events = host.take_events(&ids[1]).unwrap();

        let fifth = within(host.start_session(fake.cwd(), None)).await.unwrap();

        assert!(find(&host, &ids[1]).is_none(), "the settled child stayed");
        for id in [&ids[0], &ids[2], &ids[3], &fifth.session_id] {
            assert!(find(&host, id).is_some(), "{id} was evicted");
        }
        assert_eq!(host.live().len(), 4);
        assert_gone(victim_pid).await;
        assert_eq!(
            reason(&finish(&mut victim_events).await),
            EndReason::Evicted
        );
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
        fake.script(on_prompt(vec![agent_start(), settled()]));
        let host = fake.host(defaults());
        let handle = within(host.start_session(fake.cwd(), None)).await.unwrap();
        let id = handle.session_id.clone();
        let mut events = host.take_events(&id).unwrap();
        within(handle.prompt("hi", None)).await.unwrap();
        // Settled again after its turn.
        loop {
            match within(events.recv()).await.unwrap() {
                HostEvent::Event(Event::SessionSettled) => break,
                HostEvent::Ended { .. } => panic!("ended"),
                HostEvent::Event(_) => {}
            }
        }
        assert!(!find(&host, &id).unwrap().busy);
        let pid = pid_of(&fake.spawns()[0]);

        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(599)).await;
        assert!(find(&host, &id).is_some(), "parked before idle_park");
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::time::resume();

        until(|| host.live().is_empty()).await;
        assert_gone(pid).await;
        assert_eq!(reason(&finish(&mut events).await), EndReason::Parked);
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
    async fn take_events_delivers_the_childs_events_once_and_ends_with_the_reason() {
        let fake = Fake::new();
        fake.script(on_prompt(vec![agent_start(), settled()]));
        let host = fake.host(defaults());
        let handle = within(host.start_session(fake.cwd(), None)).await.unwrap();
        let id = handle.session_id.clone();
        let mut events = host.take_events(&id).expect("events");
        assert!(host.take_events(&id).is_none());
        within(handle.prompt("hi", None)).await.unwrap();
        let first = within(events.recv()).await.unwrap();
        assert!(
            matches!(first, HostEvent::Event(Event::Agent { ref kind, .. }) if kind == "agent_start")
        );
        assert_eq!(
            within(events.recv()).await.unwrap(),
            HostEvent::Event(Event::SessionSettled)
        );
        host.shutdown(false).await;
        assert_eq!(reason(&finish(&mut events).await), EndReason::Shutdown);
    }

    #[tokio::test]
    async fn an_untaken_stream_retains_nothing_but_state_is_tracked() {
        let fake = Fake::new();
        let flood = json!({"send_many": {"count": 100_000,
            "frame": {"type": "queue_update", "steering": [], "followUp": []}}});
        fake.script(on_prompt(vec![agent_start(), flood, settled()]));
        let host = fake.host(defaults());
        let handle = within(host.start_session(fake.cwd(), None)).await.unwrap();
        let id = handle.session_id.clone();
        within(handle.prompt("hi", None)).await.unwrap();
        // The turn's end is seen from the events alone (the prompt marked
        // the session busy; only `session_settled` clears that).
        until(|| find(&host, &id).is_some_and(|s| !s.busy)).await;

        let mut events = host.take_events(&id).unwrap();
        assert!(
            events.try_recv().is_err(),
            "the host kept events nobody took"
        );
        host.shutdown(false).await;
        let all = finish(&mut events).await;
        assert_eq!(all.len(), 1, "{} events kept", all.len());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stalled_consumer_gets_its_child_stopped() {
        let fake = Fake::new();
        let flood = json!({"send_many": {"count": 20_000,
            "frame": {"type": "queue_update", "steering": [], "followUp": []}}});
        fake.script(on_prompt(vec![agent_start(), flood]));
        let host = fake.host(HostLimits {
            max_event_backlog_bytes: 200_000,
            ..defaults()
        });
        let handle = within(host.start_session(fake.cwd(), None)).await.unwrap();
        let id = handle.session_id.clone();
        let mut events = host.take_events(&id).unwrap();
        within(handle.prompt("hi", None)).await.unwrap();

        // Nobody reads: the child is stopped for it.
        until(|| host.live().is_empty()).await;
        assert_gone(pid_of(&fake.spawns()[0])).await;
        let all = finish(&mut events).await;
        assert_eq!(reason(&all), EndReason::Overflow);
        assert!(
            all.iter().any(|e| matches!(e,
                HostEvent::Event(Event::Notice { level, .. }) if level == "error")),
            "no error notice"
        );
        assert!(all.len() < 20_000, "{} events kept", all.len());
    }

    #[tokio::test]
    async fn open_session_that_never_answers_times_out_and_frees_the_session() {
        let fake = Fake::new();
        fake.script_n(
            0,
            steps(vec![
                json!({"expect": {"type": "open_session"}}),
                json!({"sleep_ms": 30_000}),
            ]),
        );
        fake.script_n(1, opens(SESSION, 0));
        let host = fake.host(HostLimits {
            open_timeout: Duration::from_millis(300),
            ..defaults()
        });
        let err = within(host.resume_session(SESSION, &fake.cwd(), None))
            .await
            .err()
            .unwrap();
        assert!(matches!(err, HostError::OpenTimeout), "{err:?}");
        assert!(host.live().is_empty());
        // The gate is released once the child is gone, and the session opens.
        within(host.resume_session(SESSION, &fake.cwd(), None))
            .await
            .unwrap();
        assert_gone(pid_of(&fake.spawns()[0])).await;
        host.shutdown(false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_while_open_session_is_stuck_returns_promptly() {
        let fake = Fake::new();
        fake.script(steps(vec![
            json!({"expect": {"type": "open_session"}}),
            json!({"sleep_ms": 30_000}),
        ]));
        let host = Arc::new(fake.host(defaults()));
        let resume = {
            let host = Arc::clone(&host);
            let cwd = fake.cwd();
            tokio::spawn(async move { host.resume_session(SESSION, &cwd, None).await.err() })
        };
        until(|| fake.command_types().len() >= 2).await;

        let started = std::time::Instant::now();
        within(host.shutdown(true)).await;

        assert!(
            started.elapsed() < Duration::from_secs(3),
            "shutdown waited"
        );
        let err = within(resume).await.unwrap();
        assert!(matches!(err, Some(HostError::ShuttingDown)), "{err:?}");
        assert_gone(pid_of(&fake.spawns()[0])).await;
    }

    #[tokio::test]
    async fn a_prompt_right_before_the_idle_timer_is_not_parked() {
        let fake = Fake::new();
        fake.script(on_prompt(vec![]));
        let host = fake.host(defaults());
        let handle = within(host.start_session(fake.cwd(), None)).await.unwrap();
        let id = handle.session_id.clone();

        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(599)).await;
        tokio::time::resume();
        within(handle.prompt("hi", None)).await.unwrap();
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(5)).await;
        tokio::time::resume();
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert!(
            find(&host, &id).is_some_and(|s| s.busy),
            "parked mid-prompt"
        );
        host.shutdown(false).await;
    }

    #[tokio::test]
    async fn touch_restarts_the_idle_clock() {
        let fake = Fake::new();
        fake.script(handshake());
        let host = fake.host(defaults());
        let id = within(host.start_session(fake.cwd(), None))
            .await
            .unwrap()
            .session_id;

        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(599)).await;
        host.touch(&id);
        tokio::time::advance(Duration::from_secs(599)).await;
        tokio::task::yield_now().await;
        assert!(find(&host, &id).is_some(), "parked despite the touch");
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::time::resume();
        until(|| host.live().is_empty()).await;
    }

    #[tokio::test]
    async fn a_failed_prompt_leaves_the_session_settled() {
        let fake = Fake::new();
        fake.script(steps(vec![
            json!({"expect": {"type": "prompt"}, "as": "p"}),
            json!({"reply": "p", "error": "nope"}),
        ]));
        let host = fake.host(defaults());
        let handle = within(host.start_session(fake.cwd(), None)).await.unwrap();
        within(handle.prompt("hi", None)).await.unwrap_err();
        assert!(!find(&host, &handle.session_id).unwrap().busy);
        host.shutdown(false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_starts_at_max_live_minus_one_never_exceed_max_live() {
        let fake = Fake::new();
        fake.script(handshake());
        let host = fake.host(HostLimits {
            max_live: 2,
            ..defaults()
        });
        let first = within(host.start_session(fake.cwd(), None)).await.unwrap();

        let (a, b) = within(async {
            tokio::join!(
                host.start_session(fake.cwd(), None),
                host.start_session(fake.cwd(), None)
            )
        })
        .await;

        let (a, b) = (a.unwrap(), b.unwrap());
        let live: Vec<String> = host.live().into_iter().map(|s| s.session_id).collect();
        assert_eq!(live.len(), 2, "{live:?}");
        assert!(live.contains(&a.session_id) && live.contains(&b.session_id));
        assert_gone(pid_of(&fake.spawns()[0])).await;
        drop(first);
        host.shutdown(false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_starts_with_one_free_slot_and_a_busy_child_start_one() {
        let fake = Fake::new();
        fake.script_n(0, steps(vec![agent_start()]));
        fake.script(handshake());
        let host = fake.host(HostLimits {
            max_live: 2,
            ..defaults()
        });
        let first = within(host.start_session(fake.cwd(), None)).await.unwrap();
        until(|| find(&host, &first.session_id).is_some_and(|s| s.busy)).await;

        let (a, b) = within(async {
            tokio::join!(
                host.start_session(fake.cwd(), None),
                host.start_session(fake.cwd(), None)
            )
        })
        .await;

        let results = [a.map(|h| h.session_id), b.map(|h| h.session_id)];
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        assert!(
            results
                .iter()
                .any(|r| matches!(r, Err(HostError::TooManyLive)))
        );
        assert_eq!(host.live().len(), 2);
        assert_eq!(fake.spawns().len(), 2);
        host.shutdown(false).await;
    }

    #[tokio::test]
    async fn parking_holds_the_session_until_the_old_process_is_gone() {
        let fake = Fake::new();
        // The parked child lingers 300 ms after stdin closes, holding its lease.
        fake.script_n(
            0,
            steps(vec![json!({"expect_eof": true}), json!({"sleep_ms": 300})]),
        );
        let host = fake.host(defaults());
        let id = within(host.start_session(fake.cwd(), None))
            .await
            .unwrap()
            .session_id;
        fake.script_n(1, opens(&id, 0));
        fake.put("lease.json", &format!(r#"{{"held_while_alive":["{id}"]}}"#));

        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(601)).await;
        tokio::time::resume();
        until(|| host.live().is_empty()).await;
        // Parked, but its process is still running.
        let pid = pid_of(&fake.spawns()[0]);
        assert!(Path::new(&format!("/proc/{pid}")).exists());

        let again = within(host.resume_session(&id, &fake.cwd(), None)).await;
        assert!(again.is_ok(), "{:?}", again.err());
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
        host.shutdown(false).await;
    }

    #[tokio::test]
    async fn dropping_the_open_call_that_evicts_still_stops_the_victim() {
        let fake = Fake::new();
        // The victim ignores stdin closing for 1.5 s.
        fake.script_n(0, steps(vec![json!({"sleep_ms": 1500})]));
        fake.script(handshake());
        let host = fake.host(HostLimits {
            max_live: 1,
            ..defaults()
        });
        let first = within(host.start_session(fake.cwd(), None)).await.unwrap();
        let pid = pid_of(&fake.spawns()[0]);
        drop(first);

        let cancelled = tokio::time::timeout(
            Duration::from_millis(100),
            host.start_session(fake.cwd(), None),
        )
        .await;
        assert!(cancelled.is_err(), "the victim was not waited for");
        assert!(host.live().is_empty());

        assert_gone(pid).await;
        // The abandoned call left no slot or gate behind.
        let next = within(host.start_session(fake.cwd(), None)).await.unwrap();
        assert_eq!(host.live().len(), 1);
        assert!(find(&host, &next.session_id).is_some());
        assert_eq!(fake.spawns().len(), 2);
        host.shutdown(false).await;
    }

    #[tokio::test]
    async fn a_crashed_child_leaves_the_live_table() {
        let fake = Fake::new();
        fake.script(steps(vec![json!({"sleep_ms": 200}), json!({"exit": 3})]));
        let host = fake.host(defaults());
        let id = within(host.start_session(fake.cwd(), None))
            .await
            .unwrap()
            .session_id;
        let mut events = host.take_events(&id).unwrap();
        until(|| host.live().is_empty()).await;
        let all = finish(&mut events).await;
        assert_eq!(reason(&all), EndReason::Crashed);
        assert!(matches!(all.last(),
            Some(HostEvent::Ended { info, .. }) if info.status == Some(3)));
    }

    fn args_of(spawn: &Value) -> Vec<String> {
        spawn["argv"]
            .as_array()
            .unwrap()
            .iter()
            .skip(1)
            .map(|a| a.as_str().unwrap().to_owned())
            .collect()
    }

    /// The Teams bridge pins the asking mode: every child starts with it on
    /// its command line, which beats a project's or an overlay's config.
    #[tokio::test]
    async fn a_pinned_host_starts_children_in_the_pinned_approval_mode() {
        let fake = Fake::new();
        fake.script(handshake());
        let host = fake
            .host(defaults())
            .with_approval_pin(Some("always-ask".to_owned()));
        let handle = within(host.start_session(fake.cwd(), None)).await.unwrap();
        assert_eq!(handle.approval_pin.as_deref(), Some("always-ask"));
        assert_eq!(
            args_of(&fake.spawns()[0]),
            [
                "--mode",
                "rpc-ui",
                "--session-id",
                handle.session_id.as_str(),
                "--approval-mode",
                "always-ask"
            ]
        );
        host.shutdown(false).await;
    }

    #[tokio::test]
    async fn repin_applies_to_children_started_after_it() {
        let fake = Fake::new();
        fake.script(handshake());
        let host = fake.host(defaults());
        let first = within(host.start_session(fake.cwd(), None)).await.unwrap();
        assert_eq!(first.approval_pin, None);
        let answer = host
            .repin(async { (Some("always-ask".to_owned()), 7) })
            .await;
        assert_eq!(answer, 7);
        let second = within(host.start_session(fake.cwd(), None)).await.unwrap();
        assert_eq!(second.approval_pin.as_deref(), Some("always-ask"));
        // A child keeps what it started with; its handle says so.
        let again = within(host.resume_session(&first.session_id, &fake.cwd(), None))
            .await
            .unwrap();
        assert_eq!(again.approval_pin, None);
        host.repin(async { (None, ()) }).await;
        let third = within(host.start_session(fake.cwd(), None)).await.unwrap();
        assert_eq!(third.approval_pin, None);
        let pinned: Vec<bool> = fake
            .spawns()
            .iter()
            .map(|s| args_of(s).iter().any(|a| a == "--approval-mode"))
            .collect();
        assert_eq!(pinned, [false, true, false]);
        host.shutdown(false).await;
    }

    /// A child that is starting while the pin changes finishes starting
    /// first: it never reads a registration written for a pin it lacks.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn repin_waits_for_a_child_that_is_starting() {
        let fake = Fake::new();
        let mut slow = vec![json!({"sleep_ms": 600})];
        slow.extend(handshake());
        fake.script(slow);
        let host = Arc::new(fake.host(defaults()));
        let starting = tokio::spawn({
            let host = Arc::clone(&host);
            let cwd = fake.cwd();
            async move { host.start_session(cwd, None).await }
        });
        until(|| !fake.spawns().is_empty()).await;
        assert!(host.live().is_empty());
        within(host.repin(async { (Some("always-ask".to_owned()), ()) })).await;
        assert_eq!(
            host.live().len(),
            1,
            "repin returned before the child was up"
        );
        let handle = starting.await.unwrap().unwrap();
        assert_eq!(handle.approval_pin, None);
        host.shutdown(false).await;
    }

    /// A project's `tools.restrictedFolders` replaces the profile's. Where
    /// it drops the profile's own folders (the bridge holds them: the token
    /// is in one), omp would read them without asking: a pinned host starts
    /// no child there.
    #[tokio::test]
    async fn a_pinned_host_refuses_a_folder_whose_config_unprotects_the_profile() {
        let fake = Fake::new();
        fake.script(handshake());
        let held = omp::bridge::protected_folders(&ProfileDir::new(fake.root.path())).unwrap();
        fake.put("restricted.json", &json!(held).to_string());
        fake.put("restricted.project.json", r#"["/elsewhere"]"#);
        let pinned = fake
            .host(defaults())
            .with_approval_pin(Some("always-ask".to_owned()));
        let err = pinned.start_session(fake.cwd(), None).await.err().unwrap();
        assert!(matches!(err, HostError::ProfileUnprotected), "{err}");
        let err = pinned
            .resume_session(SESSION, &fake.cwd(), None)
            .await
            .err()
            .unwrap();
        assert!(matches!(err, HostError::ProfileUnprotected), "{err}");
        assert!(fake.spawns().is_empty(), "a child started");
        // Only an absolute entry is known to cover omp's folder: omp
        // resolves a relative one against the session's folder, and an
        // empty one must not count as covering everything.
        for list in [r#"[""]"#, r#"["."]"#, r#"["relative/dir"]"#, r#"["~"]"#] {
            fake.put("restricted.project.json", list);
            let err = pinned.start_session(fake.cwd(), None).await.err().unwrap();
            assert!(
                matches!(err, HostError::ProfileUnprotected),
                "{list}: {err}"
            );
        }
        assert!(fake.spawns().is_empty(), "a child started");
        // Without the bridge nothing is held.
        let plain = fake.host(defaults());
        within(plain.start_session(fake.cwd(), None)).await.unwrap();
        plain.shutdown(false).await;
        // A project list that still covers omp's folder is fine: here by
        // the profile's root alone, next to an entry of the project's own.
        let covering = json!(["/elsewhere", held[0]]);
        fake.put("restricted.project.json", &covering.to_string());
        within(pinned.start_session(fake.cwd(), None))
            .await
            .unwrap();
        pinned.shutdown(false).await;
    }

    /// With the bridge's registration on disk, omp's folder must be
    /// restricted where the session runs whatever the profile's own list
    /// says: a `config.yml` omp cannot read falls back to no list at all.
    #[tokio::test]
    async fn a_pinned_host_requires_the_restriction_while_the_token_is_on_disk() {
        let fake = Fake::new();
        fake.script(handshake());
        std::fs::write(
            fake.root.path().join("agent/mcp.json"),
            r#"{"mcpServers": {"teams": {"type": "http", "url": "http://127.0.0.1:1/mcp"}}}"#,
        )
        .unwrap();
        let pinned = fake
            .host(defaults())
            .with_approval_pin(Some("always-ask".to_owned()));
        let err = pinned.start_session(fake.cwd(), None).await.err().unwrap();
        assert!(matches!(err, HostError::ProfileUnprotected), "{err}");
        assert!(fake.spawns().is_empty(), "a child started");
        // Restricted, as the bridge holds it: the session starts.
        let held = omp::bridge::protected_folders(&ProfileDir::new(fake.root.path())).unwrap();
        fake.put("restricted.json", &json!(held).to_string());
        within(pinned.start_session(fake.cwd(), None))
            .await
            .unwrap();
        pinned.shutdown(false).await;
    }

    /// A `bash.patterns` rule with `approval: allow` lets a matching command
    /// run without asking in every approval mode (on real omp it read the
    /// bridge's token unasked): a pinned host starts no child where one
    /// applies, a rule inside a path-scoped entry included.
    #[tokio::test]
    async fn a_pinned_host_refuses_a_bash_pattern_that_allows_a_command() {
        let fake = Fake::new();
        fake.script(handshake());
        fake.put(
            "patterns.json",
            r#"[{"match": "cat *", "approval": " Allow "}, {"match": "rm *", "approval": "prompt"}, {"path": "/repo", "patterns": [{"match": "ls *", "approval": "allow"}, {"match": "git push *", "approval": "deny"}]}]"#,
        );
        let pinned = fake
            .host(defaults())
            .with_approval_pin(Some("always-ask".to_owned()));
        let err = pinned.start_session(fake.cwd(), None).await.err().unwrap();
        assert!(
            matches!(&err, HostError::BashPatternsAllowed { patterns } if patterns == &["cat *", "ls *"]),
            "{err}"
        );
        assert!(fake.spawns().is_empty(), "a child started");
        // Without the bridge the rules are the user's own business.
        let plain = fake.host(defaults());
        within(plain.start_session(fake.cwd(), None)).await.unwrap();
        plain.shutdown(false).await;
        // Rules that ask or refuse are fine.
        fake.put(
            "patterns.json",
            r#"[{"match": "rm *", "approval": "prompt"}, {"match": "sudo *", "approval": "deny"}]"#,
        );
        within(pinned.start_session(fake.cwd(), None))
            .await
            .unwrap();
        pinned.shutdown(false).await;
    }

    /// With the bridge on (the host pinned), a config that auto-approves a
    /// tool outside the read tier (a project's `.omp/config.yml`, say), or
    /// does so by a wildcard rule, would let it run without asking whatever
    /// the mode: no child starts there. A rule for a read-tier tool changes
    /// nothing.
    #[tokio::test]
    async fn a_pinned_host_refuses_a_config_that_auto_approves_non_read_tools() {
        let fake = Fake::new();
        fake.script(handshake());
        fake.put(
            "policy.json",
            r#"{"mcp__teams_write_message": " Allow ", "mcp__teams_list_chats": "prompt", "bash": "allow", "mcp__teamsx_y": "allow", "read": "allow", "mcp__team?_*": "allow", "task": "allow"}"#,
        );
        let pinned = fake
            .host(defaults())
            .with_approval_pin(Some("always-ask".to_owned()));
        let err = pinned.start_session(fake.cwd(), None).await.err().unwrap();
        assert!(
            matches!(&err, HostError::TeamsToolsAllowed { tools } if tools == &["bash", "mcp__team?_*", "mcp__teams_write_message", "mcp__teamsx_y", "task"]),
            "{err}"
        );
        let err = pinned
            .resume_session(SESSION, &fake.cwd(), None)
            .await
            .err()
            .unwrap();
        assert!(matches!(err, HostError::TeamsToolsAllowed { .. }));
        assert!(fake.spawns().is_empty(), "a child started");
        let asked = fake
            .lines("calls.jsonl")
            .iter()
            .any(|c| c["argv"] == json!(["config", "get", "tools.approval", "--json"]));
        assert!(asked, "the policy was not read in the session's folder");
        // Without the bridge the session has no Teams tools to worry about.
        let plain = fake.host(defaults());
        within(plain.start_session(fake.cwd(), None)).await.unwrap();
        plain.shutdown(false).await;
        // Prompting, or nothing set, is fine.
        fake.put("policy.json", r#"{"mcp__teams_write_message": "prompt"}"#);
        within(pinned.start_session(fake.cwd(), None))
            .await
            .unwrap();
        pinned.shutdown(false).await;
    }

    /// The pids a child of the fake appended to `name` in its folder.
    #[cfg(target_os = "linux")]
    fn pids(fake: &Fake, name: &str) -> Vec<u32> {
        std::fs::read_to_string(fake.dir().join(name))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect()
    }

    /// Whether `pid` runs (a zombie waits only to be collected).
    #[cfg(target_os = "linux")]
    fn alive(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
            stat.rsplit_once(')')
                .and_then(|(_, rest)| rest.trim_start().chars().next())
                != Some('Z')
        })
    }

    /// A `sleep 300` the child starts: in a session of its own (as omp runs
    /// each command of its bash tool) or, a helper, in the child's group.
    #[cfg(target_os = "linux")]
    fn grandchild(fake: &Fake, name: &str, own_session: bool) -> Value {
        let file = fake.dir().join(name).display().to_string();
        json!({"spawn_grandchild": {"seconds": 300, "own_session": own_session, "pid_file": file}})
    }

    /// Whether `pid` still runs once it had 5 s to end.
    #[cfg(target_os = "linux")]
    async fn outlives(pid: u32) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while alive(pid) && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        alive(pid)
    }

    #[cfg(target_os = "linux")]
    fn kill(pid: u32) {
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .stderr(std::process::Stdio::null())
            .status();
    }

    /// A helper that stayed in the child's process group ends when the host
    /// evicts the child, and a command in a session of its own ends when the
    /// host shuts down.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn evicted_and_closed_children_leave_none_of_their_processes() {
        let fake = Fake::new();
        fake.script_n(0, steps(vec![grandchild(&fake, "pids.0", false)]));
        fake.script_n(1, steps(vec![grandchild(&fake, "pids.1", true)]));
        let host = fake.host(HostLimits {
            max_live: 1,
            ..defaults()
        });
        within(host.start_session(fake.cwd(), None)).await.unwrap();
        until(|| pids(&fake, "pids.0").len() == 1).await;
        let first = pids(&fake, "pids.0")[0];
        // One slot: the second session evicts the first.
        within(host.start_session(fake.cwd(), None)).await.unwrap();
        until(|| pids(&fake, "pids.1").len() == 1).await;
        let second = pids(&fake, "pids.1")[0];
        let evicted_left = outlives(first).await;
        host.shutdown(false).await;
        let closed_left = outlives(second).await;
        kill(first);
        kill(second);
        assert!(!evicted_left, "the evicted child's helper still runs");
        assert!(!closed_left, "the closed child's command still runs");
    }

    /// A command the user approved and omp put in the background (a session
    /// of its own) keeps its session's child: neither the idle timer nor a
    /// new session that needs the slot ends it. Once the command is gone the
    /// session is parked as any other.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_session_with_a_running_command_is_neither_parked_nor_evicted() {
        let fake = Fake::new();
        fake.script_n(0, steps(vec![grandchild(&fake, "pids.0", true)]));
        fake.script(handshake());
        let idle_park = Duration::from_millis(300);
        let host = fake.host(HostLimits {
            max_live: 1,
            idle_park,
            ..defaults()
        });
        let id = within(host.start_session(fake.cwd(), None))
            .await
            .unwrap()
            .session_id;
        until(|| pids(&fake, "pids.0").len() == 1).await;
        let command = pids(&fake, "pids.0")[0];

        tokio::time::sleep(idle_park * 4).await;
        let parked = find(&host, &id).is_none();
        let refused = within(host.start_session(fake.cwd(), None)).await;
        let evicted = find(&host, &id).is_none();
        let killed = !alive(command);
        kill(command);
        assert!(!parked, "parked while its command ran");
        assert!(
            matches!(refused, Err(HostError::TooManyLive)),
            "the only slot runs a command: {:?}",
            refused.map(|h| h.session_id)
        );
        assert!(!evicted, "evicted while its command ran");
        assert!(!killed, "the command was killed");
        assert_eq!(fake.spawns().len(), 1, "a second child started");

        // The command is gone: the next look parks the session.
        until(|| host.live().is_empty()).await;
        host.shutdown(false).await;
    }

    /// The longest quit: a turn that never acknowledges `abort`, in a child
    /// that ignores the end of its input. `shutdown(true)` waits both out and
    /// still stops the profile's daemon, within [`omp::SHUTDOWN_LIMIT`]
    /// (what the app's quit waits for it).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_longest_shutdown_still_stops_the_daemon_within_its_limit() {
        let fake = Fake::new();
        fake.script(steps(vec![agent_start(), json!({"sleep_ms": 60000})]));
        let host = fake.host(defaults());
        let id = within(host.start_session(fake.cwd(), None))
            .await
            .unwrap()
            .session_id;
        until(|| find(&host, &id).is_some_and(|s| s.busy)).await;
        let profile = ProfileDir::new(fake.root.path());
        let mut daemon = std::process::Command::new(env!("CARGO_BIN_EXE_fake_omp"))
            .arg("__omp_worker_daemon")
            .env_clear()
            .envs(profile.child_env(std::iter::empty()))
            .stdin(std::process::Stdio::null())
            .spawn()
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;

        let started = std::time::Instant::now();
        let done = tokio::time::timeout(omp::SHUTDOWN_LIMIT, host.shutdown(true)).await;
        let elapsed = started.elapsed();
        let stopped = daemon.try_wait().unwrap().is_some();
        if !stopped {
            daemon.kill().unwrap();
            daemon.wait().unwrap();
        }
        assert!(
            done.is_ok(),
            "shutdown took longer than {:?}",
            omp::SHUTDOWN_LIMIT
        );
        assert!(
            elapsed >= Duration::from_secs(9),
            "the child did not need its whole abort and close time ({elapsed:?})"
        );
        assert_eq!(host.daemon_stop_error(), None);
        assert!(stopped, "the daemon still runs");
    }
}
