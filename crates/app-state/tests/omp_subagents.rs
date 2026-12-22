//! Subagent rows and session actions. The frames and answers come from a real
//! omp 19.8.1 run (`crates/omp/tests/fixtures/subagents.jsonl`): a prompt whose
//! scripted `task` call started one subagent, then the session commands this
//! panel sends. Shapes the recording could not produce (a subagent that
//! calls a tool) are written by hand in the tests that use them.

use omp::Event;
use serde_json::{Value, json};
use state::omp::{
    Outcome, Picker, SessionAction, SessionActions, SubagentRow, SubagentStatus, TailLine,
    TranscriptModel, branch_rows, outcome, tree_rows,
};

fn recorded() -> Vec<Value> {
    let path = format!(
        "{}/../omp/tests/fixtures/subagents.jsonl",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// The data of the recorded answer to `command` (the first one).
fn answer(command: &str) -> Value {
    recorded()
        .into_iter()
        .find(|l| l["kind"] == "response" && l["command"] == command)
        .unwrap_or_else(|| panic!("no recorded {command}"))["data"]
        .clone()
}

fn frame(kind: &str, payload: Value) -> Event {
    Event::from_frame(json!({ "type": kind, "payload": payload }))
}

fn row(id: &str, status: SubagentStatus, task: &str, tool: Option<&str>) -> SubagentRow {
    SubagentRow {
        id: id.to_owned(),
        status,
        task: task.to_owned(),
        tool: tool.map(str::to_owned),
    }
}

#[test]
fn subagent_lifecycle_and_progress_build_rows() {
    let task = "Read src/lex.rs and report its public functions.";
    let mut model = TranscriptModel::default();
    let mut seen = Vec::new();
    for line in recorded() {
        if line["kind"] != "event"
            || !line["frame"]["type"]
                .as_str()
                .unwrap()
                .starts_with("subagent_")
        {
            continue;
        }
        model.apply(&Event::from_frame(line["frame"].clone()));
        let rows = model.subagents().to_vec();
        if seen.last() != Some(&rows) {
            seen.push(rows);
        }
    }
    // Started (named by its agent), then known by its assignment, then done.
    assert_eq!(
        seen,
        [
            vec![row("Lexer", SubagentStatus::Running, "task", None)],
            vec![row("Lexer", SubagentStatus::Running, task, None)],
            vec![row("Lexer", SubagentStatus::Completed, task, None)],
        ]
    );
    // Its own session events fill the tail, though the row did not change.
    assert_eq!(
        model.subagent_tail("Lexer"),
        [TailLine::Said("done".into())]
    );
    // The main transcript is not touched.
    assert!(model.rows().is_empty());

    // A subagent that runs a tool shows it, and loses it when it ends.
    let mut live = TranscriptModel::default();
    live.apply(&frame(
        "subagent_lifecycle",
        json!({"id":"a1","agent":"task","agentSource":"bundled","index":0,"status":"started"}),
    ));
    live.apply(&frame(
        "subagent_progress",
        json!({"index":0,"agent":"task","agentSource":"bundled","task":"x",
            "assignment":"Map the call sites\nand list them",
            "progress":{"id":"a1","status":"running","currentTool":"grep"}}),
    ));
    assert_eq!(
        live.subagents(),
        [row(
            "a1",
            SubagentStatus::Running,
            "Map the call sites",
            Some("grep")
        )]
    );
    live.apply(&frame(
        "subagent_progress",
        json!({"index":0,"agent":"task","agentSource":"bundled","task":"x",
            "progress":{"id":"a1","status":"completed"}}),
    ));
    live.apply(&frame(
        "subagent_progress",
        json!({"index":0,"agent":"task","agentSource":"bundled","task":"x",
            "progress":{"id":"a1","status":"running","currentTool":"read"}}),
    ));
    assert_eq!(
        live.subagents(),
        [row(
            "a1",
            SubagentStatus::Completed,
            "Map the call sites",
            None
        )],
        "a progress frame that arrives after the end does not bring it back"
    );
}

#[test]
fn subagent_frames_the_model_does_not_know_change_nothing() {
    let mut model = TranscriptModel::default();
    for ev in [
        frame("subagent_lifecycle", json!({"status":"started"})),
        frame(
            "subagent_lifecycle",
            json!({"id":"a","status":"from_the_future"}),
        ),
        frame("subagent_lifecycle", json!(null)),
        frame(
            "subagent_progress",
            json!({"progress":{"status":"running"}}),
        ),
        frame("subagent_progress", json!(7)),
        frame(
            "subagent_event",
            json!({"id":"never-started","event":{"type":"message_end"}}),
        ),
        frame(
            "subagent_event",
            json!({"event":{"type":"tool_execution_start"}}),
        ),
        Event::from_frame(json!({"type":"subagent_lifecycle"})),
    ] {
        model.apply(&ev);
    }
    assert!(model.subagents().is_empty());
    assert!(model.subagent_tail("a").is_empty());
    // A frame of a type the model does not know of is ignored the same way.
    model.apply(&Event::from_frame(
        json!({"type":"subagent_telepathy","payload":{"id":"a"}}),
    ));
    assert!(model.subagents().is_empty() && model.rows().is_empty());
}

#[test]
fn get_subagents_and_subagent_messages_fill_rows_and_tail() {
    let mut model = TranscriptModel::default();
    let listed = answer("get_subagents");
    assert!(
        listed["subagents"].as_array().unwrap().is_empty(),
        "idle: no subagents"
    );
    // The snapshot taken while it ran.
    let running = recorded()
        .into_iter()
        .find(|l| {
            l["command"] == "get_subagents"
                && !l["data"]["subagents"].as_array().unwrap().is_empty()
        })
        .expect("a snapshot with the running subagent")["data"]
        .clone();
    model.load_subagents(running["subagents"].as_array().unwrap());
    assert_eq!(model.subagents().len(), 1);
    assert_eq!(model.subagents()[0].id, "Lexer");
    assert_eq!(model.subagents()[0].status, SubagentStatus::Running);

    let messages = answer("get_subagent_messages");
    model.load_subagent_messages("Lexer", messages["messages"].as_array().unwrap());
    assert_eq!(
        model.subagent_tail("Lexer"),
        [TailLine::Said("done".into())]
    );

    // A tool call of the subagent shows with what it works on.
    model.load_subagent_messages(
        "Lexer",
        &[json!({"role":"assistant","content":[
            {"type":"text","text":"Looking."},
            {"type":"toolCall","id":"c","name":"read","arguments":{"path":"src/lex.rs"}}
        ]})],
    );
    assert_eq!(
        model.subagent_tail("Lexer"),
        [
            TailLine::Said("Looking.".into()),
            TailLine::Tool {
                name: "read".into(),
                summary: "src/lex.rs".into()
            }
        ]
    );
}

#[test]
fn mutating_actions_are_disabled_while_session_busy() {
    use SessionAction::{Branch, Compact, Export, Fork, Handoff, Rename, Tree};
    let mutating = [Fork, Branch, Tree, Compact, Handoff];
    let mut actions = SessionActions::default();
    for action in mutating.into_iter().chain([Export, Rename]) {
        assert!(
            actions.enabled(action, false),
            "{action:?} on an idle session"
        );
    }

    // A turn runs: everything that changes the conversation waits.
    for action in mutating {
        assert!(!actions.enabled(action, true), "{action:?} during a turn");
        assert!(!actions.begin(action, true));
    }
    assert!(
        actions.running().is_none(),
        "a refused action is not marked as running"
    );
    assert!(actions.enabled(Export, true) && actions.enabled(Rename, true));

    // omp says the session is busy (background work the panel cannot see).
    actions.refused(Some("session_busy"));
    for action in mutating {
        assert!(
            !actions.enabled(action, false),
            "{action:?} after session_busy"
        );
    }
    assert!(actions.enabled(Rename, false));
    actions.settled();
    assert!(mutating.into_iter().all(|a| actions.enabled(a, false)));

    // Another refusal says nothing about the session.
    actions.refused(Some("entry_not_found"));
    assert!(actions.enabled(Fork, false));

    // One action at a time.
    assert!(actions.begin(Compact, false));
    assert_eq!(actions.running(), Some(Compact));
    assert!(!actions.enabled(Rename, false) && !actions.enabled(Fork, false));
    actions.finish();
    assert!(actions.enabled(Fork, false));
}

#[test]
fn fork_result_switches_the_panel_to_the_new_session_id() {
    let note = recorded()
        .into_iter()
        .find(|l| l["kind"] == "note" && l["before"].is_string())
        .expect("recorded get_state before and after the fork");
    let (old, new) = (
        note["before"].as_str().unwrap(),
        note["after"].as_str().unwrap(),
    );
    assert_ne!(old, new, "omp gives a fork its own session id");
    let reply = answer("fork");
    let state = json!({ "sessionId": new });

    assert_eq!(
        outcome(SessionAction::Fork, old, &reply, Some(&state)),
        Outcome::Switch {
            session_id: new.to_owned(),
            composer: None
        }
    );
    // The same id means the session did not move.
    assert_eq!(
        outcome(SessionAction::Fork, new, &reply, Some(&state)),
        Outcome::Reload { composer: None }
    );
    // A cancelled fork moves nothing, whatever the state says.
    assert_eq!(
        outcome(
            SessionAction::Fork,
            old,
            &json!({"cancelled":true}),
            Some(&state)
        ),
        Outcome::Cancelled
    );
    // The fork happened but the new id is unknown: the panel must not keep
    // showing the old one as if nothing changed.
    assert_eq!(
        outcome(SessionAction::Fork, old, &reply, None),
        Outcome::Unknown
    );

    // A branch also moves to a new session and hands back the message text.
    let branch = answer("branch");
    assert_eq!(
        outcome(SessionAction::Branch, old, &branch, Some(&state)),
        Outcome::Switch {
            session_id: new.to_owned(),
            composer: Some("Use a subagent to look at src/lex.rs".to_owned())
        }
    );
    // Navigating the tree stays in the session and may hand back text.
    let nav = answer("navigate_tree");
    assert_eq!(
        outcome(SessionAction::Tree, old, &nav, None),
        Outcome::Reload {
            composer: Some("Use a subagent to look at src/lex.rs".to_owned())
        }
    );
    assert_eq!(
        outcome(
            SessionAction::Tree,
            old,
            &json!({"cancelled":false,"aborted":true}),
            None
        ),
        Outcome::Cancelled
    );
    // A handoff may or may not start a new session.
    assert_eq!(
        outcome(SessionAction::Handoff, old, &json!({}), Some(&state)),
        Outcome::Switch {
            session_id: new.to_owned(),
            composer: None
        }
    );
    assert_eq!(
        outcome(SessionAction::Handoff, old, &json!({}), None),
        Outcome::Reload { composer: None }
    );
    assert_eq!(
        outcome(
            SessionAction::Compact,
            old,
            &json!({"summary":"s","tokensBefore":1234}),
            None
        ),
        Outcome::Compacted {
            tokens_before: Some(1234)
        }
    );
    assert_eq!(
        outcome(SessionAction::Export, old, &answer("export_html"), None),
        Outcome::Exported {
            path: "/tmp/omp-demo/work/export.html".to_owned()
        }
    );
}

#[test]
fn the_pickers_list_user_messages_and_the_session_tree() {
    let branch = branch_rows(&answer("get_branch_messages")["messages"]);
    assert_eq!(branch.len(), 1);
    assert_eq!(branch[0].entry_id, "083e0be0");
    assert_eq!(branch[0].label, "Use a subagent to look at src/lex.rs");

    let rows = tree_rows(&answer("get_tree"));
    let labels: Vec<&str> = rows.iter().map(|r| r.label.as_str()).collect();
    assert_eq!(
        labels,
        [
            "▸ Use a subagent to look at src/lex.rs",
            "⚙ task",
            "done",
            "done",
        ],
        "messages only: the model, title and extension entries have no row"
    );
    assert!(rows.iter().all(|r| r.depth == 0), "a chain does not nest");
    // The leaf is a title change: the last row before it is current.
    let current: Vec<&str> = rows
        .iter()
        .filter(|r| r.current)
        .map(|r| r.label.as_str())
        .collect();
    assert_eq!(current, ["done"]);

    // Depth grows where the session branched; a leaf with a row is current.
    let tree = json!({"leafId":"b2","tree":[{"entry":{"id":"u1","type":"message","message":{"role":"user","content":"hi"}},
    "children":[
        {"entry":{"id":"b1","type":"message","message":{"role":"assistant","content":[{"type":"text","text":"one"}]}},"children":[]},
        {"entry":{"id":"b2","type":"message","message":{"role":"assistant","content":[{"type":"text","text":"two"}]}},"children":[]}
    ]}]});
    let rows = tree_rows(&tree);
    assert_eq!(
        rows.iter()
            .map(|r| (r.entry_id.as_str(), r.depth, r.current))
            .collect::<Vec<_>>(),
        [("u1", 0, false), ("b1", 1, false), ("b2", 1, true)]
    );
    assert!(tree_rows(&json!({})).is_empty());
}

#[test]
fn a_picker_takes_rows_only_for_the_action_it_was_opened_for() {
    let mut actions = SessionActions::default();
    actions.open_picker(SessionAction::Branch);
    assert_eq!(
        actions.picker(),
        Some(&Picker::Loading(SessionAction::Branch))
    );
    // The answer of an earlier, closed picker arrives late.
    actions.set_picker_rows(SessionAction::Tree, Vec::new());
    assert_eq!(
        actions.picker(),
        Some(&Picker::Loading(SessionAction::Branch))
    );
    actions.fail_picker(SessionAction::Branch, "boom".into());
    assert_eq!(
        actions.picker(),
        Some(&Picker::Failed {
            action: SessionAction::Branch,
            error: "boom".into()
        })
    );
    actions.close_picker();
    actions.set_picker_rows(SessionAction::Branch, Vec::new());
    assert!(actions.picker().is_none(), "a closed picker stays closed");
}
