//! View-model tests. Transcript tests replay frames recorded from a real
//! omp 19.7.1 (`crates/omp/tests/fixtures`) through `Event::from_frame`.

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use tokio::time::Instant;

use omp::{Event, LiveSession, SessionSummary, UiRequest};
use serde_json::{Value, json};
use state::omp::{
    ApprovalQueue, GroupKind, Row, SessionListModel, TodoStatus, ToolStatus, TranscriptModel,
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
