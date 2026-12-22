//! View-model tests. Transcript tests replay frames recorded from a real
//! omp 19.7.1 (`crates/omp/tests/fixtures`) through `Event::from_frame`.

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use tokio::time::Instant;

use omp::{Event, LiveSession, SessionSummary, UiRequest};
use serde_json::{Value, json};
use state::omp::{
    ApprovalQueue, GroupKind, OUTPUT_CUT_MARKER, Row, SessionListModel, TOOL_OUTPUT_LIMIT,
    TodoStatus, ToolStatus, TranscriptModel,
};

fn fixture(name: &str) -> Vec<Value> {
    let path = format!(
        "{}/../omp/tests/fixtures/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// Event frames of the recorded turn (command responses are consumed by the client).
fn turn_events() -> Vec<Event> {
    fixture("turn.jsonl")
        .into_iter()
        .filter(|f| f["type"] != "response")
        .map(Event::from_frame)
        .collect()
}

fn agent(frame: Value) -> Event {
    Event::from_frame(frame)
}

fn assistant_rows(model: &TranscriptModel) -> Vec<(String, Option<String>, bool)> {
    model
        .rows()
        .iter()
        .filter_map(|r| match r {
            Row::Assistant {
                text,
                thinking,
                streaming,
            } => Some((text.clone(), thinking.clone(), *streaming)),
            _ => None,
        })
        .collect()
}

#[test]
fn message_update_deltas_build_one_streaming_row_then_finalise_on_message_end() {
    let mut model = TranscriptModel::default();
    let mut text_deltas = 0;
    let mut last_len = 0;
    for ev in &turn_events() {
        model.apply(ev);
        if let Event::Agent { kind, raw } = ev
            && kind == "message_update"
            && raw["assistantMessageEvent"]["type"] == "text_delta"
        {
            text_deltas += 1;
            let rows = assistant_rows(&model);
            // The first (thinking + tool call) message is already final; the
            // answer streams in exactly one extra row that only grows.
            assert_eq!(rows.len(), 2, "one row for the streaming message");
            let (text, _, streaming) = rows.last().unwrap();
            assert!(*streaming);
            // omp serialises the live message, so a snapshot can already hold the
            // next delta: the row never shrinks but may repeat.
            assert!(text.len() >= last_len);
            last_len = text.len();
        }
    }
    assert_eq!(text_deltas, 28);
    let rows = assistant_rows(&model);
    let (text, _, streaming) = rows.last().unwrap();
    assert!(text.starts_with("The user requested to run `echo fixture-ok`"));
    assert!(text.ends_with("denied.\n"));
    assert!(!streaming, "message_end finalises the row");
    assert!(rows.iter().all(|(_, _, s)| !s));
    assert!(matches!(&model.rows()[0], Row::User { text } if text.contains("echo fixture-ok")));
}

#[test]
fn tool_execution_events_update_the_same_tool_row() {
    let mut model = TranscriptModel::default();
    for ev in turn_events() {
        model.apply(&ev);
    }
    let tools: Vec<_> = model
        .rows()
        .iter()
        .filter(|r| matches!(r, Row::Tool { .. }))
        .collect();
    assert_eq!(
        tools.len(),
        1,
        "toolcall_end, execution start and end share one row"
    );
    let Row::Tool {
        call_id,
        name,
        summary,
        status,
        output,
    } = tools[0]
    else {
        unreachable!()
    };
    assert!(call_id.starts_with("call_nU0ous"));
    assert_eq!(name, "bash");
    assert_eq!(summary, "echo fixture-ok");
    assert_eq!(*status, ToolStatus::Failed);
    assert_eq!(output.as_deref(), Some("Tool call denied by user: bash"));

    // Start -> update -> successful end, on synthetic frames.
    let mut model = TranscriptModel::default();
    model.apply(&agent(json!({"type":"tool_execution_start","toolCallId":"c1","toolName":"read","args":{"path":"a.rs"}})));
    assert!(
        matches!(&model.rows()[0], Row::Tool { status: ToolStatus::Running, summary, .. } if summary == "a.rs")
    );
    model.apply(&agent(json!({"type":"tool_execution_update","toolCallId":"c1","toolName":"read","partialResult":{"content":[{"type":"text","text":"par"}]}})));
    assert!(matches!(&model.rows()[0], Row::Tool { output: Some(o), .. } if o == "par"));
    model.apply(&agent(json!({"type":"tool_execution_end","toolCallId":"c1","toolName":"read","result":{"content":[{"type":"text","text":"done"}]},"isError":false})));
    assert_eq!(model.rows().len(), 1);
    assert!(
        matches!(&model.rows()[0], Row::Tool { status: ToolStatus::Done, output: Some(o), .. } if o == "done")
    );
}

#[test]
fn thinking_goes_into_the_assistant_row_not_a_new_row() {
    let mut model = TranscriptModel::default();
    for ev in turn_events() {
        model.apply(&ev);
        if let Event::Agent { kind, raw } = &ev
            && kind == "message_end"
            && raw["message"]["role"] == "assistant"
        {
            break;
        }
    }
    let rows = assistant_rows(&model);
    assert_eq!(rows.len(), 1, "thinking shares the message's row");
    let (text, thinking, streaming) = &rows[0];
    assert_eq!(text, "");
    assert!(!streaming);
    assert_eq!(
        thinking.as_deref(),
        Some(
            "The user wants to run the command `echo fixture-ok` using the `bash` tool.\nI need to call `bash` with `command=\"echo fixture-ok\"`."
        )
    );
}

#[test]
fn todo_updates_replace_the_list() {
    let todo_end = |phases: Value, id: &str| {
        agent(
            json!({"type":"tool_execution_end","toolCallId":id,"toolName":"todo",
            "result":{"content":[{"type":"text","text":"ok"}],"details":{"phases":phases,"storage":"session"}},"isError":false}),
        )
    };
    let mut model = TranscriptModel::default();
    model.apply(&todo_end(
        json!([{"name":"Plan","tasks":[{"content":"a","status":"in_progress"},{"content":"b","status":"pending"}]}]),
        "t1",
    ));
    model.apply(&todo_end(
        json!([{"name":"Plan","tasks":[{"content":"a","status":"completed"}]},{"name":"Ship","tasks":[{"content":"c","status":"abandoned"}]}]),
        "t2",
    ));
    let todos: Vec<_> = model
        .rows()
        .iter()
        .filter_map(|r| match r {
            Row::Todos(items) => Some(items),
            _ => None,
        })
        .collect();
    assert_eq!(todos.len(), 1, "one list, replaced in place");
    assert_eq!(todos[0].len(), 2);
    assert_eq!(todos[0][0].phase, "Plan");
    assert_eq!(todos[0][0].content, "a");
    assert_eq!(todos[0][0].status, TodoStatus::Completed);
    assert_eq!(todos[0][1].phase, "Ship");
    assert_eq!(todos[0][1].status, TodoStatus::Abandoned);

    model.apply(&agent(json!({"type":"todo_auto_clear"})));
    assert!(!model.rows().iter().any(|r| matches!(r, Row::Todos(_))));
}

fn approval(id: &str) -> UiRequest {
    UiRequest {
        id: id.into(),
        method: "select".into(),
        title: Some("Run bash?".into()),
        options: vec!["Allow".into(), "Deny".into()],
        approval: true,
        tool_call_id: Some("c1".into()),
        raw: json!({}),
    }
}

#[test]
fn approval_cancel_removes_the_card_and_late_answer_returns_none() {
    let mut q = ApprovalQueue::default();
    q.push(approval("a"));
    q.push(approval("b"));
    q.push(approval("a")); // a re-delivered request is not a second card
    assert_eq!(q.pending().len(), 2);

    q.cancel("a");
    assert_eq!(
        q.pending()
            .iter()
            .map(|r| r.id.as_str())
            .collect::<Vec<_>>(),
        ["b"]
    );
    assert!(
        q.answer("a").is_none(),
        "late answer to a cancelled dialog is dropped"
    );

    assert_eq!(q.answer("b").map(|r| r.id), Some("b".to_owned()));
    assert!(q.answer("b").is_none(), "second answer returns None");
    assert!(q.pending().is_empty());
    q.cancel("never-seen"); // harmless
}

fn summary(id: &str, title: Option<&str>, cwd: &str, modified: SystemTime) -> SessionSummary {
    SessionSummary {
        id: id.into(),
        path: PathBuf::from(format!("/sessions/{id}.jsonl")),
        cwd: PathBuf::from(cwd),
        title: title.map(str::to_owned),
        modified,
        parent: None,
    }
}

fn utc() -> chrono::FixedOffset {
    chrono::FixedOffset::east_opt(0).unwrap()
}

/// 2026-06-15 12:00:00 UTC.
fn noon() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_781_524_800)
}

#[test]
fn session_list_puts_live_first_and_groups_history_by_day() {
    let now = noon();
    let hours = |h: u64| now - Duration::from_secs(h * 3600);
    let history = vec![
        summary("today", Some("Fix bug"), "/p/a", hours(1)),
        summary("yday", Some("Refactor"), "/p/b", hours(14)), // 22:00 the day before
        summary("old", Some("Ancient"), "/p/c", hours(24 * 5)),
        summary("live", Some("Running one"), "/p/live", hours(30)),
        summary("today2", None, "/p/d", hours(11)), // 01:00 today
    ];
    let t0 = Instant::now();
    let live = vec![
        LiveSession {
            session_id: "live".into(),
            cwd: "/p/live".into(),
            busy: true,
            last_activity: t0,
        },
        LiveSession {
            session_id: "fresh".into(),
            cwd: "/p/fresh".into(),
            busy: false,
            last_activity: t0 + Duration::from_secs(5),
        },
    ];
    let model = SessionListModel::build_at(&live, &history, now, utc());
    let kinds: Vec<_> = model.groups().iter().map(|g| g.kind).collect();
    assert_eq!(
        kinds,
        [
            GroupKind::Live,
            GroupKind::Today,
            GroupKind::Yesterday,
            GroupKind::Older
        ]
    );
    let ids = |k: GroupKind| -> Vec<&str> {
        model
            .groups()
            .iter()
            .find(|g| g.kind == k)
            .unwrap()
            .entries
            .iter()
            .map(|e| e.id.as_str())
            .collect()
    };
    // Most recently active live session first; a live session is not repeated in history.
    assert_eq!(ids(GroupKind::Live), ["fresh", "live"]);
    assert_eq!(ids(GroupKind::Today), ["today", "today2"]);
    assert_eq!(ids(GroupKind::Yesterday), ["yday"]);
    assert_eq!(ids(GroupKind::Older), ["old"]);
    let live_group = &model.groups()[0];
    let running = live_group.entries.iter().find(|e| e.id == "live").unwrap();
    assert!(running.live && running.busy);
    assert_eq!(
        running.title.as_deref(),
        Some("Running one"),
        "title borrowed from history"
    );
    assert!(
        live_group
            .entries
            .iter()
            .find(|e| e.id == "fresh")
            .unwrap()
            .title
            .is_none()
    );
}

#[test]
fn session_list_omits_empty_groups() {
    let model = SessionListModel::build_at(&[], &[], noon(), utc());
    assert!(model.groups().is_empty());
}

#[test]
fn search_matches_title_and_cwd_case_insensitively() {
    let now = noon();
    let history = vec![
        summary("1", Some("Fix Login BUG"), "/work/alpha", now),
        summary("2", None, "/work/Beta-Service", now),
        summary("3", Some("Docs"), "/work/gamma", now),
    ];
    let model = SessionListModel::build_at(&[], &history, now, utc());
    let ids = |q: &str| {
        model
            .search(q)
            .iter()
            .map(|e| e.id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids("login bug"), ["1"]);
    assert_eq!(ids("BETA"), ["2"]);
    assert_eq!(ids("/WORK/"), ["1", "2", "3"]);
    assert_eq!(ids("  "), ["1", "2", "3"], "blank query lists everything");
    assert!(ids("nomatch").is_empty());
}

#[test]
fn unknown_event_changes_nothing() {
    let mut model = TranscriptModel::default();
    for ev in turn_events().iter().take(8) {
        model.apply(ev);
    }
    let before = model.rows().to_vec();
    model.apply(&Event::Unknown(json!({"type":"from_the_future","x":1})));
    model.apply(&agent(json!({"type":"subagent_progress","id":"s"})));
    model.apply(&agent(
        json!({"type":"queue_update","steering":[],"followUp":[]}),
    ));
    assert_eq!(model.rows(), before.as_slice());
}

#[test]
fn notices_and_prompt_errors_become_rows() {
    let mut model = TranscriptModel::default();
    model.apply(&Event::Notice {
        level: "warn".into(),
        message: "careful".into(),
    });
    model.apply(&Event::PromptResult {
        id: Some("p1".into()),
        status: omp::PromptStatus::Error,
        error: Some("rate limited".into()),
    });
    model.apply(&Event::PromptResult {
        id: None,
        status: omp::PromptStatus::Completed,
        error: None,
    });
    assert_eq!(
        model.rows(),
        [
            Row::Notice {
                level: "warn".into(),
                text: "careful".into()
            },
            Row::Notice {
                level: "error".into(),
                text: "rate limited".into()
            },
        ]
    );
}

fn tool_update(id: &str, text: &str) -> Event {
    agent(
        json!({"type":"tool_execution_update","toolCallId":id,"toolName":"bash",
        "partialResult":{"content":[{"type":"text","text":text}]}}),
    )
}

fn tool_output(model: &TranscriptModel, id: &str) -> Option<String> {
    model.rows().iter().find_map(|r| match r {
        Row::Tool {
            call_id, output, ..
        } if call_id == id => output.clone(),
        _ => None,
    })
}

#[test]
fn tool_output_keeps_the_last_64_kib_behind_a_marker() {
    let mut model = TranscriptModel::default();
    let small = "x".repeat(TOOL_OUTPUT_LIMIT);
    model.apply(&tool_update("c1", &small));
    assert_eq!(
        tool_output(&model, "c1").as_deref(),
        Some(small.as_str()),
        "output at the limit is kept whole"
    );

    // 100 KiB of two-byte characters with a recognisable end: the cut lands
    // on a character boundary and only the tail survives.
    let big = format!("{}TAIL", "é".repeat(50 * 1024));
    model.apply(&tool_update("c1", &big));
    let kept = tool_output(&model, "c1").unwrap();
    let rest = kept
        .strip_prefix(OUTPUT_CUT_MARKER)
        .expect("a cut output starts with the marker");
    assert!(rest.ends_with("éTAIL"));
    assert!(rest.len() <= TOOL_OUTPUT_LIMIT && rest.len() >= TOOL_OUTPUT_LIMIT - 1);
    assert!(big.ends_with(rest));

    // The end result is capped the same way, across several text blocks.
    let end = agent(
        json!({"type":"tool_execution_end","toolCallId":"c1","toolName":"bash",
        "result":{"content":[
            {"type":"text","text":"a".repeat(TOOL_OUTPUT_LIMIT)},
            {"type":"image","data":"…"},
            {"type":"text","text":"last block"}
        ]},"isError":false}),
    );
    model.apply(&end);
    let kept = tool_output(&model, "c1").unwrap();
    let rest = kept.strip_prefix(OUTPUT_CUT_MARKER).unwrap();
    assert_eq!(rest.len(), TOOL_OUTPUT_LIMIT);
    assert!(rest.ends_with("alast block"));
}

#[test]
fn a_repeated_message_end_adds_no_second_row() {
    let mut model = TranscriptModel::default();
    let events = turn_events();
    for ev in &events {
        model.apply(ev);
    }
    let before = model.rows().to_vec();
    let last_end = events
        .iter()
        .rev()
        .find(|ev| matches!(ev, Event::Agent { kind, raw } if kind == "message_end" && raw["message"]["role"] == "assistant"))
        .unwrap()
        .clone();
    model.apply(&last_end);
    assert_eq!(model.rows(), before.as_slice(), "same messageId again");

    // Without a messageId, an end equal to the last assistant row is a repeat too.
    let mut anonymous = last_end.clone();
    if let Event::Agent { raw, .. } = &mut anonymous {
        raw.as_object_mut().unwrap().remove("messageId");
    }
    model.apply(&anonymous);
    assert_eq!(model.rows(), before.as_slice(), "same content again");

    // The end of a message whose start was never seen (attached late) still shows.
    model.apply(&agent(json!({"type":"message_end","messageId":"msg-late",
        "message":{"role":"assistant","content":[{"type":"text","text":"late answer"}],"stopReason":"stop"}})));
    assert_eq!(model.rows().len(), before.len() + 1);
    assert!(
        matches!(model.rows().last(), Some(Row::Assistant { text, streaming: false, .. }) if text == "late answer")
    );
}

#[test]
fn an_assistant_error_stop_becomes_one_error_notice() {
    let mut model = TranscriptModel::default();
    let message = json!({"role":"assistant","content":[],"stopReason":"error",
        "errorMessage":"401 invalid api key"});
    model.apply(&agent(
        json!({"type":"message_start","messageId":"m1","message":message}),
    ));
    model.apply(&agent(
        json!({"type":"message_end","messageId":"m1","message":message}),
    ));
    model.apply(&Event::PromptResult {
        id: Some("p1".into()),
        status: omp::PromptStatus::Error,
        error: Some("401 invalid api key".into()),
    });
    assert_eq!(
        model.rows(),
        [Row::Notice {
            level: "error".into(),
            text: "401 invalid api key".into()
        }],
        "no empty assistant row, and the prompt's copy of the error is not repeated"
    );

    // Text before the error stays, the notice follows it.
    let mut model = TranscriptModel::default();
    model.apply(&agent(json!({"type":"message_end","messageId":"m2",
        "message":{"role":"assistant","content":[{"type":"text","text":"partial"}],
            "stopReason":"error","errorMessage":"stream cut"}})));
    assert!(matches!(&model.rows()[0], Row::Assistant { text, .. } if text == "partial"));
    assert_eq!(
        model.rows()[1],
        Row::Notice {
            level: "error".into(),
            text: "stream cut".into()
        }
    );
}

#[test]
fn cleared_and_resolved_requests_never_come_back() {
    let mut q = ApprovalQueue::default();
    q.push(approval("a"));
    assert!(q.answer("a").is_some());
    q.push(approval("a"));
    assert!(q.pending().is_empty(), "an answered id is not reopened");

    q.push(approval("b"));
    q.cancel("b");
    q.push(approval("b"));
    assert!(q.pending().is_empty(), "a cancelled id is not reopened");

    q.push(approval("c"));
    q.push(approval("d"));
    q.clear();
    assert!(q.pending().is_empty(), "the child ended: every card goes");
    assert!(q.answer("c").is_none(), "nothing to answer after clear");
    q.push(approval("d"));
    assert!(q.pending().is_empty(), "a cleared id is not reopened");

    q.push(approval("e"));
    assert_eq!(q.pending().len(), 1, "new requests still open cards");
}

#[test]
fn parallel_tool_calls_keep_one_row_each() {
    let call = |id: &str, cmd: &str| json!({"type":"toolCall","id":id,"name":"bash","arguments":{"command":cmd}});
    let partial = json!({"role":"assistant","content":[call("c1","ls"), call("c2","pwd")]});
    let mut model = TranscriptModel::default();
    model.apply(&agent(json!({"type":"message_start","messageId":"m1",
        "message":{"role":"assistant","content":[]}})));
    for (id, cmd) in [("c1", "ls"), ("c2", "pwd")] {
        model.apply(&agent(
            json!({"type":"message_update","messageId":"m1","assistantMessageEvent":{
            "type":"toolcall_end","toolCall":call(id, cmd),"partial":partial}}),
        ));
    }
    model.apply(&agent(
        json!({"type":"message_end","messageId":"m1","message":partial}),
    ));
    for (id, cmd) in [("c1", "ls"), ("c2", "pwd")] {
        model.apply(&agent(
            json!({"type":"tool_execution_start","toolCallId":id,
            "toolName":"bash","args":{"command":cmd}}),
        ));
    }
    model.apply(&tool_update("c2", "/work"));
    model.apply(&tool_update("c1", "a.rs"));
    model.apply(&agent(
        json!({"type":"tool_execution_end","toolCallId":"c2","toolName":"bash",
        "result":{"content":[{"type":"text","text":"/work"}]},"isError":false}),
    ));
    assert_eq!(tool_output(&model, "c1").as_deref(), Some("a.rs"));
    model.apply(&agent(
        json!({"type":"tool_execution_end","toolCallId":"c1","toolName":"bash",
        "result":{"content":[{"type":"text","text":"denied"}]},"isError":true}),
    ));

    let tools: Vec<_> = model
        .rows()
        .iter()
        .filter_map(|r| match r {
            Row::Tool {
                call_id,
                summary,
                status,
                output,
                ..
            } => Some((
                call_id.as_str(),
                summary.as_str(),
                *status,
                output.as_deref(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        tools,
        [
            ("c1", "ls", ToolStatus::Failed, Some("denied")),
            ("c2", "pwd", ToolStatus::Done, Some("/work")),
        ]
    );
    assert_eq!(model.rows().len(), 2, "the tool-only message leaves no row");
}

#[test]
fn the_streaming_row_is_exactly_the_latest_partial() {
    let text_partial =
        |text: &str| json!({"role":"assistant","content":[{"type":"text","text":text}]});
    let update = |delta: &str, partial: Value| {
        agent(
            json!({"type":"message_update","messageId":"m1","assistantMessageEvent":{
            "type":"text_delta","contentIndex":0,"delta":delta,"partial":partial}}),
        )
    };
    let streamed = |model: &TranscriptModel| match model.rows() {
        [
            Row::Assistant {
                text,
                streaming: true,
                thinking: None,
            },
        ] => text.clone(),
        other => panic!("unexpected rows {other:?}"),
    };
    let mut model = TranscriptModel::default();
    model.apply(&agent(json!({"type":"message_start","messageId":"m1",
        "message":{"role":"assistant","content":[]}})));
    model.apply(&update("Hel", text_partial("Hel")));
    assert_eq!(streamed(&model), "Hel");
    // Merged under backpressure: the delta is not the difference, the partial is the truth.
    model.apply(&update("lo", text_partial("Hello, wor")));
    assert_eq!(streamed(&model), "Hello, wor");
    // An update without a partial changes nothing.
    model.apply(&agent(json!({"type":"message_update","messageId":"m1",
        "assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"ld"}})));
    assert_eq!(streamed(&model), "Hello, wor");
}

#[test]
fn saved_messages_rebuild_the_rows_the_events_built() {
    let events = turn_events();
    let mut live = TranscriptModel::default();
    for ev in &events {
        live.apply(ev);
    }
    let messages = events
        .iter()
        .find_map(|ev| match ev {
            Event::Agent { kind, raw } if kind == "agent_end" => {
                Some(raw["messages"].as_array().unwrap().clone())
            }
            _ => None,
        })
        .unwrap();
    let mut loaded = TranscriptModel::default();
    loaded.load_messages(&messages);
    assert_eq!(loaded.rows(), live.rows());

    // Loading replaces what was there, and a todo result restores the list.
    let todo_messages = vec![
        json!({"role":"user","content":"plan it"}),
        json!({"role":"assistant","content":[{"type":"toolCall","id":"t1","name":"todo","arguments":{"op":"set"}}],"stopReason":"toolUse"}),
        json!({"role":"toolResult","toolCallId":"t1","toolName":"todo","isError":false,
            "content":[{"type":"text","text":"ok"}],
            "details":{"phases":[{"name":"Plan","tasks":[{"content":"a","status":"in_progress"}]}]}}),
    ];
    loaded.load_messages(&todo_messages);
    assert!(matches!(&loaded.rows()[0], Row::User { text } if text == "plan it"));
    assert!(
        matches!(&loaded.rows()[1], Row::Tool { name, status: ToolStatus::Done, output: Some(o), .. } if name == "todo" && o == "ok")
    );
    assert!(
        matches!(&loaded.rows()[2], Row::Todos(items) if items.len() == 1 && items[0].status == TodoStatus::InProgress)
    );
    assert_eq!(loaded.rows().len(), 3);
}

/// A run recorded from omp with a local llama.cpp engine
/// (`crates/agents/tests/fixtures/omp-json.jsonl`): the model gave three
/// different `read` calls the same tool-call id, `call_1`.
fn recorded_shared_ids() -> Vec<Value> {
    let path = format!(
        "{}/../agents/tests/fixtures/omp-json.jsonl",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|frame| frame["type"] != "session")
        .collect()
}

fn tool_rows(model: &TranscriptModel) -> Vec<(String, String, ToolStatus, String)> {
    model
        .rows()
        .iter()
        .filter_map(|r| match r {
            Row::Tool {
                call_id,
                summary,
                status,
                output,
                ..
            } => Some((
                call_id.clone(),
                summary.clone(),
                *status,
                output.clone().unwrap_or_default(),
            )),
            _ => None,
        })
        .collect()
}

fn assert_recorded_reads(tools: &[(String, String, ToolStatus, String)]) {
    let seen: Vec<(&str, &str, ToolStatus)> = tools
        .iter()
        .map(|(id, summary, status, _)| (id.as_str(), summary.as_str(), *status))
        .collect();
    assert_eq!(
        seen[..3],
        [
            ("call_1", "skill://brainstorming", ToolStatus::Done),
            ("call_1", "skill://engineer", ToolStatus::Failed),
            ("call_1", "skill://cloud-engineer", ToolStatus::Failed),
        ]
    );
    assert!(tools[0].3.starts_with("[Skill file]"), "{tools:?}");
    assert!(
        tools[1].3.starts_with("Unknown skill: engineer"),
        "{tools:?}"
    );
    assert!(
        tools[2].3.starts_with("Unknown skill: cloud-engineer"),
        "{tools:?}"
    );
}

/// A second turn that gives its call the id `call_1` again.
fn second_turn_reusing_call_1() -> Vec<Event> {
    let call =
        json!({"type":"toolCall","id":"call_1","name":"read","arguments":{"path":"README.md"}});
    let partial = json!({"role":"assistant","content":[call]});
    [
        json!({"type":"agent_start"}),
        json!({"type":"message_start","message":{"role":"user","content":"and the readme?"}}),
        json!({"type":"message_start","messageId":"m2","message":{"role":"assistant","content":[]}}),
        json!({"type":"message_update","messageId":"m2","assistantMessageEvent":{
            "type":"toolcall_end","contentIndex":0,"toolCall":call,"partial":partial}}),
        json!({"type":"message_end","messageId":"m2","message":partial}),
        json!({"type":"tool_execution_start","toolCallId":"call_1","toolName":"read",
            "args":{"path":"README.md"}}),
        json!({"type":"tool_execution_update","toolCallId":"call_1","toolName":"read",
            "partialResult":{"content":[{"type":"text","text":"# Read"}]}}),
        json!({"type":"tool_execution_end","toolCallId":"call_1","toolName":"read",
            "result":{"content":[{"type":"text","text":"# Readme"}]},"isError":false}),
        json!({"type":"agent_end","messages":[]}),
    ]
    .into_iter()
    .map(Event::from_frame)
    .collect()
}

#[test]
fn tool_calls_that_share_an_id_keep_a_row_each() {
    let mut model = TranscriptModel::default();
    for frame in recorded_shared_ids() {
        model.apply(&Event::from_frame(frame));
    }
    let tools = tool_rows(&model);
    assert_eq!(tools.len(), 3, "{tools:?}");
    assert_recorded_reads(&tools);

    // A later turn's `call_1` gets a row of its own, at the bottom, and
    // leaves the rows of the first turn as they were.
    for ev in second_turn_reusing_call_1() {
        model.apply(&ev);
    }
    let tools = tool_rows(&model);
    assert_eq!(tools.len(), 4, "{tools:?}");
    assert_recorded_reads(&tools);
    assert_eq!(
        tools[3],
        (
            "call_1".to_owned(),
            "README.md".to_owned(),
            ToolStatus::Done,
            "# Readme".to_owned()
        )
    );
    assert!(
        matches!(model.rows().last(), Some(Row::Tool { summary, .. }) if summary == "README.md")
    );
}

#[test]
fn saved_calls_that_share_an_id_load_a_row_each() {
    let frames = recorded_shared_ids();
    let assistant = frames
        .iter()
        .find(|f| {
            f["type"] == "message_end"
                && f["message"]["role"] == "assistant"
                && f["message"]["stopReason"] != "stop"
        })
        .map(|f| f["message"].clone())
        .unwrap();
    let mut messages = vec![
        json!({"role":"user","content":[{"type":"text","text":"reply with the word ok"}]}),
        assistant,
    ];
    for end in frames.iter().filter(|f| f["type"] == "tool_execution_end") {
        let mut result = end["result"].clone();
        result["role"] = json!("toolResult");
        result["toolCallId"] = end["toolCallId"].clone();
        result["toolName"] = end["toolName"].clone();
        messages.push(result);
    }
    messages.extend([
        json!({"role":"assistant","content":[{"type":"text","text":"ok"}],"stopReason":"stop"}),
        json!({"role":"user","content":"and the readme?"}),
        json!({"role":"assistant","content":[{"type":"toolCall","id":"call_1","name":"read",
            "arguments":{"path":"README.md"}}],"stopReason":"toolUse"}),
        json!({"role":"toolResult","toolCallId":"call_1","toolName":"read","isError":false,
            "content":[{"type":"text","text":"# Readme"}]}),
    ]);
    let mut model = TranscriptModel::default();
    model.load_messages(&messages);
    let tools = tool_rows(&model);
    assert_eq!(tools.len(), 4, "{tools:?}");
    assert_recorded_reads(&tools);
    assert_eq!(tools[3].1, "README.md");
    assert_eq!(tools[3].2, ToolStatus::Done);
    assert_eq!(tools[3].3, "# Readme");
}
