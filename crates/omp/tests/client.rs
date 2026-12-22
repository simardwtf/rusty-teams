//! `RpcClient` against the scripted fake omp (`src/bin/fake_omp.rs`).
//! Run with `cargo test -p omp --features fake-omp client`.
#![cfg(feature = "fake-omp")]

mod client {
    use omp::frame::{FrameError, MAX_FRAME_BYTES};
    use omp::{
        Event, ExitInfo, MAX_PROMPT_BYTES, NoModelCause, PromptStatus, RpcClient, RpcError,
        SpawnConfig, StreamingBehavior, UiAnswer,
    };
    use serde_json::{Value, json};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tokio::sync::mpsc::Receiver;

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");

    /// One frame per line. `startup.jsonl`, `get_state.jsonl` and
    /// `turn.jsonl` were recorded from omp 19.7.1 in a throwaway profile.
    fn fixture(name: &str) -> Vec<Value> {
        std::fs::read_to_string(Path::new(FIXTURES).join(name))
            .unwrap()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    struct Fake {
        dir: tempfile::TempDir,
    }

    impl Fake {
        fn new(steps: Vec<Value>) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let script: String = steps.iter().map(|s| format!("{s}\n")).collect();
            std::fs::write(dir.path().join("script.jsonl"), script).unwrap();
            Self { dir }
        }

        fn config(&self) -> SpawnConfig {
            SpawnConfig {
                binary: PathBuf::from(env!("CARGO_BIN_EXE_fake_omp")),
                args: vec!["--mode".into(), "rpc-ui".into()],
                env: vec![
                    (
                        "FAKE_OMP_SCRIPT".into(),
                        self.dir.path().join("script.jsonl").into(),
                    ),
                    (
                        "FAKE_OMP_CAPTURE".into(),
                        self.dir.path().join("capture.jsonl").into(),
                    ),
                ],
                cwd: self.dir.path().to_path_buf(),
                ..SpawnConfig::default()
            }
        }

        fn records(&self) -> Vec<Value> {
            std::fs::read_to_string(self.dir.path().join("capture.jsonl"))
                .unwrap_or_default()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect()
        }

        /// Commands the fake read from stdin, in arrival order.
        fn commands(&self) -> Vec<Value> {
            self.records()
                .into_iter()
                .filter_map(|r| r.get("frame").cloned())
                .collect()
        }
    }

    /// The recorded ready frame, then the `negotiate_protocol` exchange.
    fn handshake() -> Vec<Value> {
        let startup = fixture("startup.jsonl");
        let mut reply = startup.last().unwrap().clone();
        reply["id"] = json!("$negotiate_protocol");
        vec![
            json!({"send": startup[0]}),
            json!({"expect": {"type": "negotiate_protocol", "protocolVersion": 2}}),
            json!({"send": reply}),
        ]
    }

    /// A frame that never merges with another.
    fn filler(seq: u64) -> Value {
        json!({"type": "queue_update", "steering": [], "followUp": [], "seq": seq})
    }

    /// A child that writes `stderr`, then exits with `code` before any frame.
    async fn start_failure(stderr: &[&str], code: i64) -> RpcError {
        let mut steps: Vec<Value> = stderr.iter().map(|l| json!({"stderr": l})).collect();
        steps.push(json!({"exit": code}));
        let fake = Fake::new(steps);
        match RpcClient::spawn(fake.config()).await {
            Ok(_) => panic!("a child that exits at once was handed out"),
            Err(err) => err,
        }
    }

    /// What omp 19.8.1 writes after its first line when it has no model, the
    /// profile path replaced.
    const NO_MODEL_TAIL: [&str; 5] = [
        "",
        "Set an API key environment variable:",
        "  ANTHROPIC_API_KEY, OPENAI_API_KEY, GEMINI_API_KEY, etc.",
        "",
        "Or create /profile/agent/models.yml",
    ];

    #[tokio::test]
    async fn a_start_without_a_model_is_told_from_every_other_exit() {
        let with_tail = |first: &'static str| {
            let mut lines = vec![first];
            lines.extend(NO_MODEL_TAIL);
            lines
        };
        for first in [
            "No default model selected. Use /login, set an API key environment variable, or select a local model with /model or --model.",
            // With colours forced on.
            "\u{1b}[31mNo default model selected. Use /login, set an API key environment variable, or select a local model with /model or --model.\u{1b}[39m",
            "No model available matching enabledModels (anthropic/*) with usable credentials. Configure auth for an allowed provider or adjust enabledModels.",
        ] {
            let err = start_failure(&with_tail(first), 1).await;
            assert!(err.no_model(), "{first}: {err:?}");
            // The two are told apart: a new profile is told to sign in, a
            // profile whose enabledModels matches nothing to adjust that.
            let cause = if first.contains("enabledModels") {
                NoModelCause::EnabledModels
            } else {
                NoModelCause::NoModel
            };
            assert_eq!(err.no_model_cause(), Some(cause), "{first}");
        }
        // A model that is named and gone, a crash, and the same words under
        // another status are not that state.
        let err = start_failure(&with_tail("Model \"nosuch/model\" not found"), 1).await;
        assert!(!err.no_model(), "{err:?}");
        let err = start_failure(&["panic: something else"], 1).await;
        assert!(!err.no_model(), "{err:?}");
        let err = start_failure(&with_tail("No default model selected."), 2).await;
        assert!(!err.no_model(), "{err:?}");
        let refused = RpcError::Command {
            code: None,
            message: "No default model selected".to_owned(),
        };
        assert!(!refused.no_model());
        assert_eq!(refused.no_model_cause(), None);
    }

    /// More frames than the event channel holds: whatever follows waits in
    /// the reader's backlog while nobody consumes.
    const OVER_CAPACITY: u64 = 300;

    /// Waits until the fake's process is gone (checked on Linux only).
    async fn assert_child_gone(fake: &Fake) {
        #[cfg(target_os = "linux")]
        {
            let pid = fake.records()[0]["pid"].as_u64().unwrap();
            let proc_dir = PathBuf::from(format!("/proc/{pid}"));
            within(async {
                while proc_dir.exists() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await;
        }
        #[cfg(not(target_os = "linux"))]
        let _ = fake;
    }

    async fn within<F: Future>(f: F) -> F::Output {
        tokio::time::timeout(Duration::from_secs(20), f)
            .await
            .expect("timed out")
    }

    async fn spawn(fake: &Fake) -> (RpcClient, Receiver<Event>) {
        within(RpcClient::spawn(fake.config()))
            .await
            .expect("spawn")
    }

    async fn next(rx: &mut Receiver<Event>) -> Event {
        within(rx.recv()).await.expect("event stream ended")
    }

    async fn drain(rx: &mut Receiver<Event>) -> Vec<Event> {
        let mut events = Vec::new();
        while let Some(ev) = within(rx.recv()).await {
            events.push(ev);
        }
        events
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spawn_waits_for_ready_and_negotiates_v2() {
        // The whole recorded startup: ready, the frames omp sent while it
        // started, then its answer to negotiate_protocol.
        let startup = fixture("startup.jsonl");
        let (ready, rest) = startup.split_first().unwrap();
        let (reply, early) = rest.split_last().unwrap();
        let mut reply = reply.clone();
        reply["id"] = json!("$negotiate_protocol");
        let mut steps = vec![
            json!({"sleep_ms": 300}),
            json!({"send": ready}),
            json!({"expect": {"type": "negotiate_protocol", "protocolVersion": 2}}),
        ];
        steps.extend(early.iter().map(|f| json!({"send": f})));
        steps.push(json!({"send": reply}));
        let fake = Fake::new(steps);

        let (client, mut rx) = spawn(&fake).await;

        let records = fake.records();
        let started = &records[0];
        assert_eq!(
            started["env"],
            json!([
                "FAKE_OMP_CAPTURE",
                "FAKE_OMP_SCRIPT",
                "RUSTY_TEAMS_OMP_TREE"
            ]),
            "the child gets the configured environment and the mark of its processes, \
             nothing of this process's"
        );
        assert_eq!(
            started["argv"].as_array().unwrap()[1..],
            [json!("--mode"), json!("rpc-ui")]
        );
        assert_eq!(
            Path::new(started["cwd"].as_str().unwrap()),
            fake.dir.path().canonicalize().unwrap()
        );
        let negotiate = &records[1];
        assert_eq!(negotiate["frame"]["type"], "negotiate_protocol");
        assert_eq!(negotiate["frame"]["protocolVersion"], 2);
        assert!(
            negotiate["sent"].as_u64().unwrap() >= 1,
            "negotiate_protocol went out before ready"
        );

        match next(&mut rx).await {
            Event::UiRequest(req) => {
                assert_eq!(req.method, "setWidget");
                assert!(!req.expects_answer());
            }
            other => panic!("{other:?}"),
        }
        for expected in ["advisor_cost_changed", "available_commands_update"] {
            match next(&mut rx).await {
                Event::Agent { kind, .. } => assert_eq!(kind, expected),
                other => panic!("{other:?}"),
            }
        }
        let info = within(client.close(Duration::from_secs(10))).await;
        assert_eq!(info.status, Some(0));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ready_without_v2_is_no_ready() {
        let mut ready = fixture("startup.jsonl").remove(0);
        ready["supportedProtocolVersions"] = json!([1]);
        let fake = Fake::new(vec![json!({"send": ready})]);
        let err = within(RpcClient::spawn(fake.config()))
            .await
            .err()
            .expect("spawn must fail");
        assert!(matches!(err, RpcError::NoReady), "{err:?}");
        assert!(fake.commands().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spawn_gives_up_when_ready_never_comes() {
        let fake = Fake::new(vec![json!({"sleep_ms": 30000})]);
        let timeout = Duration::from_millis(300);
        let start = Instant::now();
        let err = within(RpcClient::spawn(SpawnConfig {
            startup_timeout: timeout,
            ..fake.config()
        }))
        .await
        .err()
        .expect("spawn must fail");
        assert!(matches!(err, RpcError::NoReady), "{err:?}");
        assert!(start.elapsed() >= timeout);
        assert_child_gone(&fake).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spawn_gives_up_when_negotiate_is_never_answered() {
        let ready = fixture("startup.jsonl").remove(0);
        let fake = Fake::new(vec![
            json!({"send": ready}),
            json!({"expect": {"type": "negotiate_protocol", "protocolVersion": 2}}),
            json!({"sleep_ms": 30000}),
        ]);
        let timeout = Duration::from_millis(300);
        let start = Instant::now();
        let err = within(RpcClient::spawn(SpawnConfig {
            startup_timeout: timeout,
            ..fake.config()
        }))
        .await
        .err()
        .expect("spawn must fail");
        assert!(matches!(err, RpcError::NoReady), "{err:?}");
        assert!(start.elapsed() >= timeout);
        assert_eq!(fake.commands().len(), 1, "negotiate_protocol went out");
        assert_child_gone(&fake).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn responses_correlate_by_id_out_of_order() {
        let state = fixture("get_state.jsonl").remove(0);
        let mut steps = handshake();
        steps.extend([
            json!({"expect": {"type": "get_state"}, "as": "a"}),
            json!({"expect": {"type": "get_session_stats"}, "as": "b"}),
            json!({"reply": "b", "data": {"tokens": 7}}),
            json!({"reply": "a", "data": state["data"]}),
        ]);
        let fake = Fake::new(steps);
        let (client, _rx) = spawn(&fake).await;

        let (a, b) = within(async {
            tokio::join!(
                client.request("get_state", json!({})),
                client.request("get_session_stats", json!({}))
            )
        })
        .await;
        assert_eq!(a.unwrap(), state["data"]);
        assert_eq!(b.unwrap(), json!({"tokens": 7}));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_busy_code_is_surfaced() {
        let mut steps = handshake();
        steps.extend([
            json!({"expect": {"type": "fork"}}),
            json!({"reply": "fork", "error": "Cannot fork while a response is streaming", "code": "session_busy"}),
        ]);
        let fake = Fake::new(steps);
        let (client, _rx) = spawn(&fake).await;

        match within(client.request("fork", json!({}))).await {
            Err(RpcError::Command { code, message }) => {
                assert_eq!(code.as_deref(), Some("session_busy"));
                assert_eq!(message, "Cannot fork while a response is streaming");
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn child_exit_fails_all_pending_requests() {
        let mut steps = handshake();
        steps.extend([
            json!({"expect": {"type": "get_state"}}),
            json!({"expect": {"type": "get_tree"}}),
            json!({"expect": {"type": "get_session_stats"}}),
            json!({"stderr": "boom: first"}),
            json!({"stderr": "boom: second"}),
            json!({"exit": 3}),
        ]);
        let fake = Fake::new(steps);
        let (client, mut rx) = spawn(&fake).await;

        let (a, b, c) = within(async {
            tokio::join!(
                client.request("get_state", json!({})),
                client.request("get_tree", json!({})),
                client.request("get_session_stats", json!({}))
            )
        })
        .await;
        for result in [a, b, c] {
            match result {
                Err(RpcError::Exited(info)) => {
                    assert_eq!(info.status, Some(3));
                    assert_eq!(info.stderr_tail, ["boom: first", "boom: second"]);
                }
                other => panic!("{other:?}"),
            }
        }
        let exits: Vec<Event> = drain(&mut rx)
            .await
            .into_iter()
            .filter(|ev| matches!(ev, Event::Exited(_)))
            .collect();
        assert_eq!(exits.len(), 1, "{exits:?}");
        assert!(matches!(
            within(client.request("get_state", json!({}))).await,
            Err(RpcError::Exited(_))
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exited_comes_last_behind_a_backlog() {
        let mut steps = handshake();
        steps.push(json!({"expect": {"type": "get_state"}}));
        steps.extend((0..OVER_CAPACITY).map(|i| json!({"send": filler(i)})));
        steps.extend([
            json!({"reply": "get_state", "data": {}}),
            json!({"stderr": "bye"}),
            json!({"exit": 4}),
        ]);
        let fake = Fake::new(steps);
        let (client, mut rx) = spawn(&fake).await;

        // Answered after every frame was read; the child exits right after,
        // while most frames still wait for a consumer that sleeps.
        within(client.request("get_state", json!({})))
            .await
            .unwrap();
        for i in 0..OVER_CAPACITY {
            assert_eq!(
                next(&mut rx).await,
                Event::Agent {
                    kind: "queue_update".into(),
                    raw: filler(i),
                }
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(
            next(&mut rx).await,
            Event::Exited(ExitInfo {
                status: Some(4),
                stderr_tail: vec!["bye".into()],
            })
        );
        assert_eq!(within(rx.recv()).await, None, "Exited comes once, last");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exit_is_reported_while_a_descendant_holds_stdout() {
        let mut steps = handshake();
        steps.extend([
            json!({"expect": {"type": "get_state"}}),
            json!({"stderr": "bye"}),
            // Keeps stdout and stderr open for 10 s after the fake exits.
            json!({"spawn_sleeper_s": 10}),
            json!({"exit": 5}),
        ]);
        let fake = Fake::new(steps);
        let (client, _rx) = spawn(&fake).await;

        let start = Instant::now();
        match within(client.request("get_state", json!({}))).await {
            Err(RpcError::Exited(info)) => {
                assert_eq!(info.status, Some(5));
                assert_eq!(info.stderr_tail, ["bye"]);
            }
            other => panic!("{other:?}"),
        }
        assert!(
            start.elapsed() < Duration::from_secs(8),
            "reported before the descendant let go of stdout"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prompt_text_with_dash_newline_and_nul_is_a_json_field() {
        let tricky = "-rf\n\0x";
        let largest = "a".repeat(MAX_PROMPT_BYTES);
        let mut steps = handshake();
        steps.extend([
            json!({"expect": {"type": "prompt", "message": tricky}, "as": "p1"}),
            json!({"reply": "p1"}),
            json!({"expect": {"type": "prompt", "message": largest}, "as": "p2"}),
            json!({"reply": "p2"}),
            json!({"expect": {"type": "prompt", "message": "later", "streamingBehavior": "followUp"}, "as": "p3"}),
            json!({"reply": "p3"}),
            json!({"expect": {"type": "get_state"}}),
            json!({"reply": "get_state", "data": {}}),
        ]);
        let fake = Fake::new(steps);
        let (client, _rx) = spawn(&fake).await;

        within(client.prompt(tricky, None)).await.unwrap();
        within(client.prompt(&largest, None)).await.unwrap();
        for size in [MAX_PROMPT_BYTES + 1, MAX_FRAME_BYTES + 1] {
            let err = within(client.prompt(&"a".repeat(size), None))
                .await
                .unwrap_err();
            assert!(
                matches!(err, RpcError::Frame(FrameError::TooLarge)),
                "{err:?}"
            );
        }
        within(client.prompt("later", Some(StreamingBehavior::FollowUp)))
            .await
            .unwrap();
        within(client.request("get_state", json!({})))
            .await
            .unwrap();

        let commands = fake.commands();
        let types: Vec<&str> = commands
            .iter()
            .map(|c| c["type"].as_str().unwrap())
            .collect();
        assert_eq!(
            types,
            [
                "negotiate_protocol",
                "prompt",
                "prompt",
                "prompt",
                "get_state"
            ],
            "the oversized prompts never reached the child"
        );
        assert_eq!(commands[1]["message"], tricky);
        assert!(!fake.records()[0]["argv"].to_string().contains("-rf"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ui_cancel_event_and_late_answer() {
        let approval = fixture("turn.jsonl")
            .into_iter()
            .find(|f| f["approval"] == true)
            .unwrap();
        let id = approval["id"].as_str().unwrap().to_owned();
        let cancel = json!({"type": "extension_ui_request", "id": "cancel-1", "method": "cancel", "targetId": id});
        let confirm = json!({"type": "extension_ui_request", "id": "ui-2", "method": "confirm", "title": "Confirm", "message": "Continue?", "timeout": 30000});
        let mut steps = handshake();
        steps.extend([
            json!({"send": approval}),
            json!({"send": cancel}),
            json!({"send": confirm}),
            json!({"expect": {"type": "extension_ui_response", "id": "ui-2", "confirmed": true}}),
            json!({"expect": {"type": "get_state"}}),
            json!({"reply": "get_state", "data": {}}),
        ]);
        let fake = Fake::new(steps);
        let (client, mut rx) = spawn(&fake).await;

        let req = match next(&mut rx).await {
            Event::UiRequest(req) => req,
            other => panic!("{other:?}"),
        };
        assert_eq!(req.id, id);
        assert_eq!(req.method, "select");
        assert!(req.approval);
        assert!(req.expects_answer());
        assert_eq!(req.title.as_deref(), approval["title"].as_str());
        assert_eq!(
            req.options,
            ["Approve", "Approve bash for this session", "Deny"]
        );
        assert_eq!(req.tool_call_id.as_deref(), approval["toolCallId"].as_str());
        assert_eq!(req.raw, approval);
        assert_eq!(
            next(&mut rx).await,
            Event::UiCancel {
                target_id: id.clone()
            }
        );
        within(client.answer_ui(&id, UiAnswer::Value("Approve".into())))
            .await
            .unwrap();
        within(client.answer_ui(&id, UiAnswer::Cancelled))
            .await
            .unwrap();

        let second = match next(&mut rx).await {
            Event::UiRequest(req) => req,
            other => panic!("{other:?}"),
        };
        within(client.answer_ui(&second.id, UiAnswer::Confirmed(true)))
            .await
            .unwrap();
        within(client.answer_ui(&second.id, UiAnswer::Confirmed(false)))
            .await
            .unwrap();
        within(client.request("get_state", json!({})))
            .await
            .unwrap();

        let answers: Vec<Value> = fake
            .commands()
            .into_iter()
            .filter(|c| c["type"] == "extension_ui_response")
            .collect();
        assert_eq!(
            answers,
            [json!({"type": "extension_ui_response", "id": "ui-2", "confirmed": true})]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unknown_ui_method_can_be_answered() {
        let unknown = json!({"type": "extension_ui_request", "id": "ui-9", "method": "pick_color", "title": "Pick a colour"});
        let notify = json!({"type": "extension_ui_request", "id": "ui-10", "method": "notify", "message": "done"});
        let mut steps = handshake();
        steps.extend([
            json!({"send": unknown}),
            json!({"send": notify}),
            json!({"expect": {"type": "extension_ui_response", "id": "ui-9", "value": "red"}}),
            json!({"expect": {"type": "get_state"}}),
            json!({"reply": "get_state", "data": {}}),
        ]);
        let fake = Fake::new(steps);
        let (client, mut rx) = spawn(&fake).await;

        match next(&mut rx).await {
            Event::UiRequest(req) => {
                assert_eq!(req.method, "pick_color");
                assert!(req.expects_answer(), "a method newer than the client");
            }
            other => panic!("{other:?}"),
        }
        match next(&mut rx).await {
            Event::UiRequest(req) => assert!(!req.expects_answer(), "notify is fire-and-forget"),
            other => panic!("{other:?}"),
        }
        within(client.answer_ui("ui-9", UiAnswer::Value("red".into())))
            .await
            .unwrap();
        within(client.answer_ui("ui-9", UiAnswer::Value("blue".into())))
            .await
            .unwrap();
        within(client.answer_ui("ui-10", UiAnswer::Cancelled))
            .await
            .unwrap();
        within(client.request("get_state", json!({})))
            .await
            .unwrap();

        let answers: Vec<Value> = fake
            .commands()
            .into_iter()
            .filter(|c| c["type"] == "extension_ui_response")
            .collect();
        assert_eq!(
            answers,
            [json!({"type": "extension_ui_response", "id": "ui-9", "value": "red"})]
        );
    }

    /// What omp reads from an answered form and an answered ask dialog: the
    /// values by control name under `data`, and one answer per question
    /// under `answers`, in camelCase and without `customInput` when nothing
    /// was typed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn form_and_ask_answers_go_out_as_data_and_answers() {
        let form = fixture("form.jsonl").remove(0);
        let form_id = form["id"].as_str().unwrap().to_owned();
        let ask = json!({"type": "extension_ui_request", "id": "ask-1", "method": "ask", "questions": [
            {"id": "color", "question": "Which colour?", "options": [{"label": "Green"}, {"label": "Blue"}]},
            {"id": "why", "question": "Why?", "options": [{"label": "Taste"}], "multi": true},
        ]});
        let mut steps = handshake();
        steps.extend([
            json!({"send": form}),
            json!({"send": ask}),
            json!({"expect": {"type": "extension_ui_response", "id": form_id}}),
            json!({"expect": {"type": "extension_ui_response", "id": "ask-1"}}),
            json!({"expect": {"type": "get_state"}}),
            json!({"reply": "get_state", "data": {}}),
        ]);
        let fake = Fake::new(steps);
        let (client, mut rx) = spawn(&fake).await;
        for _ in 0..2 {
            match next(&mut rx).await {
                Event::UiRequest(req) => assert!(req.expects_answer(), "{}", req.method),
                other => panic!("{other:?}"),
            }
        }
        let data = json!({"project": "demo", "checks": ["lint", "test"], "replicas": 3});
        within(client.answer_ui(&form_id, UiAnswer::Data(data.as_object().unwrap().clone())))
            .await
            .unwrap();
        let answers = vec![
            omp::AskAnswer {
                id: "color".into(),
                selected_options: vec!["Green".into()],
                custom_input: None,
            },
            omp::AskAnswer {
                id: "why".into(),
                selected_options: Vec::new(),
                custom_input: Some("It was asked for".into()),
            },
        ];
        within(client.answer_ui("ask-1", UiAnswer::Ask(answers)))
            .await
            .unwrap();
        within(client.request("get_state", json!({})))
            .await
            .unwrap();

        let sent: Vec<Value> = fake
            .commands()
            .into_iter()
            .filter(|c| c["type"] == "extension_ui_response")
            .collect();
        assert_eq!(
            sent,
            [
                json!({"type": "extension_ui_response", "id": form_id, "data": data}),
                json!({"type": "extension_ui_response", "id": "ask-1", "answers": [
                    {"id": "color", "selectedOptions": ["Green"]},
                    {"id": "why", "selectedOptions": [], "customInput": "It was asked for"},
                ]}),
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unknown_frame_becomes_unknown_event() {
        let mut turn = fixture("turn.jsonl");
        // The recorded turn starts with the ack of prompt "p1"; replay it with
        // the id the client chose.
        for frame in &mut turn {
            if frame["id"] == "p1" {
                frame["id"] = json!("$prompt");
            }
        }
        let future = json!({"type": "future_frame_kind", "x": 1});
        let no_id = json!({"type": "extension_ui_request", "method": "select", "options": ["a"]});
        let bad_status = json!({"type": "prompt_result", "id": "x", "status": "exploded"});
        let notice = json!({"type": "notice", "level": "warning", "message": "config reloaded", "source": "config"});
        let failed = json!({"type": "prompt_result", "id": "x2", "agentInvoked": true, "status": "error", "error": {"message": "rate limited", "retryable": true}, "sessionSettled": true});
        let mut steps = handshake();
        steps.push(json!({"expect": {"type": "prompt"}}));
        steps.push(json!({"send": turn[0]}));
        for frame in [&future, &no_id, &bad_status] {
            steps.push(json!({"send": frame}));
        }
        steps.extend(turn[1..].iter().map(|f| json!({"send": f})));
        steps.push(json!({"send": failed}));
        steps.push(json!({"send": notice}));
        let fake = Fake::new(steps);
        let (client, mut rx) = spawn(&fake).await;

        within(client.prompt(
            "Use the bash tool to run exactly this command: echo fixture-ok",
            None,
        ))
        .await
        .unwrap();
        let prompt_id = fake.commands()[1]["id"].as_str().unwrap().to_owned();

        for frame in [future, no_id, bad_status] {
            assert_eq!(next(&mut rx).await, Event::Unknown(frame));
        }
        for frame in &turn[1..] {
            let event = next(&mut rx).await;
            match frame["type"].as_str().unwrap() {
                "extension_ui_request" => match event {
                    Event::UiRequest(req) => assert_eq!(&req.raw, frame),
                    other => panic!("{other:?}"),
                },
                "prompt_result" => assert_eq!(
                    event,
                    Event::PromptResult {
                        id: Some(prompt_id.clone()),
                        status: PromptStatus::Completed,
                        error: None,
                    }
                ),
                "session_settled" => assert_eq!(event, Event::SessionSettled),
                kind => assert_eq!(
                    event,
                    Event::Agent {
                        kind: kind.to_owned(),
                        raw: frame.clone(),
                    }
                ),
            }
        }
        assert_eq!(
            next(&mut rx).await,
            Event::PromptResult {
                id: Some("x2".into()),
                status: PromptStatus::Error,
                error: Some("rate limited".into()),
            }
        );
        assert_eq!(
            next(&mut rx).await,
            Event::Notice {
                level: "warning".into(),
                message: "config reloaded".into(),
            }
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn slow_consumer_does_not_block_reader() {
        const N: u64 = 10_000;
        let mut steps = handshake();
        steps.push(json!({"expect": {"type": "get_state"}}));
        let mut expected = String::new();
        for i in 0..N {
            let delta = format!("{i},");
            expected.push_str(&delta);
            steps.push(json!({"send": {
                "type": "message_update",
                "messageId": "msg-2",
                "message": {"role": "assistant"},
                "assistantMessageEvent": {"type": "text_delta", "contentIndex": 0, "delta": delta, "partial": {"seq": i}},
            }}));
        }
        steps.push(json!({"reply": "get_state", "data": {}}));
        steps.push(json!({"send": {"type": "message_end", "messageId": "msg-2", "message": {"role": "assistant"}}}));
        let fake = Fake::new(steps);
        let (client, mut rx) = spawn(&fake).await;

        // Nothing has consumed an event yet, and the reply comes after all
        // the deltas: it only arrives if the reader keeps draining.
        within(client.request("get_state", json!({})))
            .await
            .unwrap();

        let mut seen = 0;
        let mut text = String::new();
        let mut last_seq = None;
        loop {
            match next(&mut rx).await {
                Event::Agent { kind, raw } if kind == "message_update" => {
                    seen += 1;
                    let ev = &raw["assistantMessageEvent"];
                    text.push_str(ev["delta"].as_str().unwrap());
                    last_seq = ev["partial"]["seq"].as_u64();
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                Event::Agent { kind, .. } if kind == "message_end" => break,
                other => panic!("{other:?}"),
            }
        }
        assert!(seen < N, "deltas were not coalesced: {seen} events");
        assert_eq!(text, expected);
        assert_eq!(
            last_seq,
            Some(N - 1),
            "a merged delta keeps the latest snapshot"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn backlog_merges_only_consecutive_deltas_of_one_block() {
        let delta = |seq: u64, message: &str, index: u64, kind: &str, text: &str| {
            json!({
                "type": "message_update",
                "messageId": message,
                "message": {"role": "assistant"},
                "assistantMessageEvent": {"type": kind, "contentIndex": index, "delta": text, "partial": {"seq": seq}},
            })
        };
        let text_start = json!({"type": "message_update", "messageId": "msg-1", "message": {"role": "assistant"}, "assistantMessageEvent": {"type": "text_start", "contentIndex": 2, "partial": {"seq": 6}}});
        let tool_update = json!({"type": "tool_execution_update", "toolCallId": "call-1", "toolName": "bash", "partialResult": {"content": [{"type": "text", "text": "..."}]}});
        let message_end =
            json!({"type": "message_end", "messageId": "msg-2", "message": {"role": "assistant"}});
        let sent = [
            delta(1, "msg-1", 0, "thinking_delta", "a"),
            delta(2, "msg-1", 0, "thinking_delta", "b"),
            delta(3, "msg-1", 1, "text_delta", "c"),
            delta(4, "msg-1", 1, "text_delta", "d"),
            delta(5, "msg-1", 0, "thinking_delta", "e"),
            text_start.clone(),
            delta(7, "msg-1", 2, "text_delta", "f"),
            tool_update.clone(),
            delta(9, "msg-1", 2, "text_delta", "g"),
            delta(10, "msg-2", 2, "text_delta", "h"),
            delta(11, "msg-2", 2, "text_delta", "i"),
            delta(12, "msg-2", 3, "text_delta", "j"),
            delta(13, "msg-2", 3, "toolcall_delta", "k"),
            message_end.clone(),
        ];
        let mut steps = handshake();
        steps.push(json!({"expect": {"type": "get_state"}}));
        steps.extend((0..OVER_CAPACITY).map(|i| json!({"send": filler(i)})));
        steps.extend(sent.iter().map(|f| json!({"send": f})));
        steps.push(json!({"reply": "get_state", "data": {}}));
        let fake = Fake::new(steps);
        let (client, mut rx) = spawn(&fake).await;

        // Answered only after the reader has read every frame, and nothing
        // has been consumed: all of `sent` waited in the backlog.
        within(client.request("get_state", json!({})))
            .await
            .unwrap();
        for i in 0..OVER_CAPACITY {
            assert_eq!(
                next(&mut rx).await,
                Event::Agent {
                    kind: "queue_update".into(),
                    raw: filler(i),
                }
            );
        }
        // Each run of same-block deltas becomes its last frame carrying the
        // run's text; every other frame passes unchanged and in order.
        let expected = [
            delta(2, "msg-1", 0, "thinking_delta", "ab"),
            delta(4, "msg-1", 1, "text_delta", "cd"),
            delta(5, "msg-1", 0, "thinking_delta", "e"),
            text_start,
            delta(7, "msg-1", 2, "text_delta", "f"),
            tool_update,
            delta(9, "msg-1", 2, "text_delta", "g"),
            delta(11, "msg-2", 2, "text_delta", "hi"),
            delta(12, "msg-2", 3, "text_delta", "j"),
            delta(13, "msg-2", 3, "toolcall_delta", "k"),
            message_end,
        ];
        for frame in expected {
            let kind = frame["type"].as_str().unwrap().to_owned();
            assert_eq!(next(&mut rx).await, Event::Agent { kind, raw: frame });
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn requests_work_after_the_event_receiver_is_dropped() {
        let mut steps = handshake();
        steps.push(json!({"expect": {"type": "get_state"}}));
        steps.extend((0..OVER_CAPACITY).map(|i| json!({"send": filler(i)})));
        steps.push(json!({"reply": "get_state", "data": {"n": 1}}));
        steps.push(json!({"expect": {"type": "get_tree"}}));
        steps.extend((0..OVER_CAPACITY).map(|i| json!({"send": filler(i)})));
        steps.push(json!({"reply": "get_tree", "data": {"n": 2}}));
        let fake = Fake::new(steps);
        let (client, rx) = spawn(&fake).await;

        // A backlog has formed when the receiver goes away.
        assert_eq!(
            within(client.request("get_state", json!({})))
                .await
                .unwrap(),
            json!({"n": 1})
        );
        drop(rx);
        assert_eq!(
            within(client.request("get_tree", json!({}))).await.unwrap(),
            json!({"n": 2})
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn close_closes_stdin_then_kills_after_grace() {
        // A child that exits once stdin closes is not killed.
        let fake = Fake::new(handshake());
        let (client, _rx) = spawn(&fake).await;
        let start = Instant::now();
        let info = within(client.close(Duration::from_secs(10))).await;
        assert_eq!(info.status, Some(0));
        assert!(start.elapsed() < Duration::from_secs(5));

        // A child that ignores it is killed once the grace period is over.
        let mut steps = handshake();
        steps.extend([
            json!({"expect_eof": true}),
            json!({"stderr": "stdin closed"}),
            json!({"sleep_ms": 30000}),
        ]);
        let fake = Fake::new(steps);
        let (client, mut rx) = spawn(&fake).await;
        let grace = Duration::from_millis(300);
        let start = Instant::now();
        let info = within(client.close(grace)).await;
        assert!(start.elapsed() >= grace);
        assert_eq!(info.stderr_tail, ["stdin closed"]);
        #[cfg(unix)]
        assert_eq!(info.status, None, "killed by a signal");
        assert_eq!(drain(&mut rx).await.last(), Some(&Event::Exited(info)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn close_shared_works_through_an_arc() {
        let fake = Fake::new(handshake());
        let (client, mut rx) = spawn(&fake).await;
        let client = Arc::new(client);
        let other = Arc::clone(&client);

        let info = within(other.close_shared(Duration::from_secs(10))).await;
        assert_eq!(
            info.status,
            Some(0),
            "omp exited on its own once stdin closed"
        );
        assert!(matches!(
            within(client.request("get_state", json!({}))).await,
            Err(RpcError::Exited(_))
        ));
        assert_eq!(drain(&mut rx).await, [Event::Exited(info)]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn messages_restarts_on_stale_cursor() {
        let m = |n: u32| json!({"role": "user", "content": [{"type": "text", "text": format!("m{n}")}]});
        let mut steps = handshake();
        steps.extend([
            json!({"expect": {"type": "get_messages_page", "limit": 100}, "as": "a"}),
            json!({"reply": "a", "data": {"messages": [m(1), m(2)], "totalMessages": 4, "nextCursor": "c1"}}),
            json!({"expect": {"type": "get_messages_page", "limit": 100, "cursor": "c1"}, "as": "b"}),
            json!({"reply": "b", "error": "Message cursor is stale", "code": "stale_cursor"}),
            json!({"expect": {"type": "get_messages_page", "limit": 100}, "as": "c"}),
            json!({"reply": "c", "data": {"messages": [m(1), m(2)], "totalMessages": 4, "nextCursor": "c2"}}),
            json!({"expect": {"type": "get_messages_page", "limit": 100, "cursor": "c2"}, "as": "d"}),
            json!({"reply": "d", "data": {"messages": [m(3), m(4)], "totalMessages": 4}}),
        ]);
        let fake = Fake::new(steps);
        let (client, _rx) = spawn(&fake).await;

        let messages = within(client.messages()).await.unwrap();
        assert_eq!(messages, [m(1), m(2), m(3), m(4)]);
        let pages: Vec<Value> = fake
            .commands()
            .into_iter()
            .filter(|c| c["type"] == "get_messages_page")
            .collect();
        assert_eq!(pages.len(), 4);
        assert!(
            pages[2].get("cursor").is_none(),
            "the restart begins at the first page"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn messages_reports_session_busy() {
        let mut steps = handshake();
        steps.extend([
            json!({"expect": {"type": "get_messages_page", "limit": 100}}),
            json!({"reply": "get_messages_page", "error": "Session is streaming", "code": "session_busy"}),
            // A retry would arrive here instead and fail the script.
            json!({"expect": {"type": "get_state"}}),
            json!({"reply": "get_state", "data": {}}),
        ]);
        let fake = Fake::new(steps);
        let (client, _rx) = spawn(&fake).await;

        let err = within(client.messages()).await.unwrap_err();
        assert!(
            matches!(&err, RpcError::Command { code: Some(code), .. } if code == "session_busy"),
            "{err:?}"
        );
        within(client.request("get_state", json!({})))
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn local_prompt_completion_emits_prompt_result() {
        let mut steps = handshake();
        steps.extend([
            json!({"expect": {"type": "prompt"}}),
            json!({"reply": "prompt", "data": {"agentInvoked": false}}),
        ]);
        let fake = Fake::new(steps);
        let (client, mut rx) = spawn(&fake).await;

        within(client.prompt("/session", None)).await.unwrap();
        let prompt_id = fake.commands()[1]["id"].as_str().unwrap().to_owned();
        let info = within(client.close(Duration::from_secs(10))).await;
        assert_eq!(
            drain(&mut rx).await,
            [
                Event::PromptResult {
                    id: Some(prompt_id),
                    status: PromptStatus::Completed,
                    error: None,
                },
                Event::Exited(info),
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stray_stdout_line_is_a_warning() {
        let mut steps = handshake();
        steps.extend([
            json!({"expect": {"type": "get_state"}}),
            json!({"send_raw": "some library said hello\n"}),
            json!({"reply": "get_state", "data": {"ok": true}}),
        ]);
        let fake = Fake::new(steps);
        let (client, mut rx) = spawn(&fake).await;

        assert_eq!(
            within(client.request("get_state", json!({})))
                .await
                .unwrap(),
            json!({"ok": true}),
            "the session goes on past the stray line"
        );
        let info = within(client.close(Duration::from_secs(10))).await;
        assert_eq!(info.status, Some(0), "not killed");
        let events = drain(&mut rx).await;
        assert!(
            matches!(&events[..], [Event::Notice { level, .. }, Event::Exited(_)] if level == "warning"),
            "{events:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn broken_chunk_sequence_fails_closed() {
        let first_chunk = json!({"type": "rpc_chunk", "chunkId": "rpc-1", "index": 0, "count": 2, "byteLength": 4, "data": "e30="});
        let mut steps = handshake();
        steps.extend([
            json!({"expect": {"type": "get_state"}}),
            json!({"send": first_chunk}),
            // Interrupts the sequence: this frame and the chunked one are lost.
            json!({"send": {"type": "agent_start"}}),
            json!({"sleep_ms": 30000}),
        ]);
        let fake = Fake::new(steps);
        let (client, mut rx) = spawn(&fake).await;

        let err = within(client.request("get_state", json!({})))
            .await
            .unwrap_err();
        assert!(matches!(err, RpcError::Exited(_)), "{err:?}");
        let events = drain(&mut rx).await;
        assert!(
            matches!(&events[..], [Event::Notice { level, .. }, Event::Exited(_)] if level == "error"),
            "{events:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_client_kills_child() {
        let mut steps = handshake();
        steps.push(json!({"sleep_ms": 30000}));
        let fake = Fake::new(steps);
        let (client, mut rx) = spawn(&fake).await;
        let pid = fake.records()[0]["pid"].as_u64().unwrap();
        assert!(PathBuf::from(format!("/proc/{pid}")).exists());

        drop(client);

        let info = loop {
            if let Event::Exited(info) = next(&mut rx).await {
                break info;
            }
        };
        assert_eq!(info.status, None, "killed by a signal");
        assert_child_gone(&fake).await;
    }

    /// The processes a child started, read back from `pids`.
    #[cfg(target_os = "linux")]
    fn pids_in(path: &Path) -> Vec<u32> {
        std::fs::read_to_string(path)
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

    /// Waits for every process in `pids` to be gone; fails naming those left.
    #[cfg(target_os = "linux")]
    async fn assert_all_gone(pids: &[u32]) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while pids.iter().any(|pid| alive(*pid)) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let left: Vec<u32> = pids.iter().copied().filter(|pid| alive(*pid)).collect();
        for pid in &left {
            let _ = std::process::Command::new("kill")
                .args(["-KILL", &pid.to_string()])
                .status();
        }
        assert!(left.is_empty(), "still running: {left:?}");
    }

    /// A child that starts two processes, `sleep` in a session of its own (as
    /// omp 19.8.2 runs each command of its bash tool) and `sleep` in its own
    /// process group, then runs `then`. The pids go to `pids`.
    #[cfg(target_os = "linux")]
    fn with_grandchildren(pids: &Path, then: Vec<Value>) -> Fake {
        let file = pids.display().to_string();
        let mut steps = handshake();
        steps.extend([
            json!({"spawn_grandchild": {"seconds": 300, "own_session": true, "pid_file": file}}),
            json!({"spawn_grandchild": {"seconds": 300, "own_session": false, "pid_file": file}}),
        ]);
        steps.extend(then);
        Fake::new(steps)
    }

    #[cfg(target_os = "linux")]
    async fn started(pids: &Path, count: usize) -> Vec<u32> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let found = pids_in(pids);
            if found.len() == count {
                return found;
            }
            assert!(Instant::now() < deadline, "the child started {found:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_closed_child_leaves_none_of_its_processes() {
        let dir = tempfile::tempdir().unwrap();
        let pids = dir.path().join("pids");
        // The fake exits by itself once its stdin closes.
        let fake = with_grandchildren(&pids, Vec::new());
        let (client, _rx) = spawn(&fake).await;
        let grandchildren = started(&pids, 2).await;
        let info = within(client.close(Duration::from_secs(5))).await;
        assert_eq!(info.status, Some(0), "it closed, it was not killed");
        assert_all_gone(&grandchildren).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_child_killed_after_its_grace_leaves_none_of_its_processes() {
        let dir = tempfile::tempdir().unwrap();
        let pids = dir.path().join("pids");
        // Ignores the end of its stdin.
        let fake = with_grandchildren(&pids, vec![json!({"sleep_ms": 30000})]);
        let (client, _rx) = spawn(&fake).await;
        let grandchildren = started(&pids, 2).await;
        let info = within(client.close(Duration::from_millis(200))).await;
        assert_eq!(info.status, None, "killed by a signal");
        assert_all_gone(&grandchildren).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_crashed_child_leaves_none_of_its_processes() {
        let dir = tempfile::tempdir().unwrap();
        let pids = dir.path().join("pids");
        let fake = with_grandchildren(&pids, vec![json!({"exit": 3})]);
        let (_client, mut rx) = spawn(&fake).await;
        let info = loop {
            if let Event::Exited(info) = next(&mut rx).await {
                break info;
            }
        };
        assert_eq!(info.status, Some(3));
        assert_all_gone(&pids_in(&pids)).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dropped_client_leaves_none_of_its_processes() {
        let dir = tempfile::tempdir().unwrap();
        let pids = dir.path().join("pids");
        let fake = with_grandchildren(&pids, vec![json!({"sleep_ms": 30000})]);
        let (client, mut rx) = spawn(&fake).await;
        let grandchildren = started(&pids, 2).await;
        drop(client);
        while !matches!(next(&mut rx).await, Event::Exited(_)) {}
        assert_all_gone(&grandchildren).await;
    }

    /// omp's daemon serves every child of the profile: the child that started
    /// it goes without it (the host stops it when it shuts down).
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_daemon_a_child_started_outlives_the_child() {
        let dir = tempfile::tempdir().unwrap();
        let pids = dir.path().join("pids");
        let mut steps = handshake();
        steps.push(json!({"spawn_daemon": {"pid_file": pids.display().to_string()}}));
        let fake = Fake::new(steps);
        let (client, _rx) = spawn(&fake).await;
        let daemon = started(&pids, 1).await[0];
        within(client.close(Duration::from_secs(5))).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let survived = alive(daemon);
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &daemon.to_string()])
            .status();
        assert!(survived, "the daemon went with the child");
    }
}
