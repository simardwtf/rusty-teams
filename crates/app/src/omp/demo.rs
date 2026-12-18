//! `--demo` data for the omp panel: made-up sessions, one of them busy and
//! waiting for a tool approval. Nothing here starts a process.

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use ::omp::{Event, SessionSummary, UiAnswer, UiRequest};
use serde_json::{Value, json};
use state::omp::{PickerRow, SessionAction, branch_rows, tree_rows};

use super::workspace::{ModelRow, OmpSession, OmpWorkspace, Phase};

pub const DEFAULT_MODEL: &str = "Sonnet 4.5 · anthropic";
const BUSY_ID: &str = "01a2861c-0000-7000-8000-00000000d001";
const IDLE_ID: &str = "01a2861c-0000-7000-8000-00000000d002";
const APPROVAL_ID: &str = "demo-approval-1";
const BASH_CALL: &str = "demo-call-bash";
const DENY: &str = "Deny";

fn ago(hours: u64) -> SystemTime {
    SystemTime::now() - Duration::from_secs(hours * 3600)
}

fn summary(id: &str, title: &str, cwd: &str, modified: SystemTime) -> SessionSummary {
    SessionSummary {
        id: id.to_owned(),
        path: PathBuf::from(format!("/demo/sessions/{id}.jsonl")),
        cwd: PathBuf::from(cwd),
        title: Some(title.to_owned()),
        modified,
        parent: None,
    }
}

fn user(text: &str) -> Value {
    json!({"role":"user","content":[{"type":"text","text":text}]})
}

fn assistant(content: Value) -> Value {
    json!({"role":"assistant","content":content,"stopReason":"stop"})
}

fn tool_call(id: &str, name: &str, arguments: Value) -> Value {
    json!({"type":"toolCall","id":id,"name":name,"arguments":arguments})
}

fn tool_result(id: &str, name: &str, text: &str, details: Value) -> Value {
    json!({"role":"toolResult","toolCallId":id,"toolName":name,"isError":false,
        "content":[{"type":"text","text":text}],"details":details})
}

/// The open sessions, the saved ones, and the session shown first.
pub fn sessions() -> (Vec<OmpSession>, Vec<SessionSummary>, String) {
    let mut busy = OmpSession::new(BUSY_ID.to_owned(), "/work/parser".into(), Phase::Ready);
    busy.model = Some(DEFAULT_MODEL.to_owned());
    busy.transcript.load_messages(&[
        user("Split lex() out of parse.rs into its own module and keep the tests green."),
        assistant(json!([
            {"type":"thinking","thinking":"parse.rs mixes tokenising and parsing. Read it first, then move lex() and its helpers."},
            {"type":"text","text":"I'll start by reading `parse.rs` to see where `lex()` is used."},
            tool_call("demo-call-read", "read", json!({"path":"src/parse.rs"})),
        ])),
        tool_result("demo-call-read", "read", "pub fn parse(input: &str) -> Ast {\n    let tokens = lex(input);\n    …\n}", json!({})),
        assistant(json!([
            tool_call("demo-call-todo", "todo", json!({"op":"set"})),
            tool_call("demo-call-edit", "edit", json!({"path":"src/lex.rs"})),
        ])),
        tool_result("demo-call-todo", "todo", "ok", json!({"phases":[{"name":"Refactor","tasks":[
            {"content":"Move lex() to src/lex.rs","status":"completed"},
            {"content":"Update the imports","status":"completed"},
            {"content":"Run cargo test","status":"in_progress"}
        ]}]})),
        tool_result("demo-call-edit", "edit", "Created src/lex.rs (84 lines)", json!({})),
        assistant(json!([
            {"type":"text","text":"Moved `lex()` to **src/lex.rs** and updated the imports:\n\n- `parse.rs` now calls `lex::lex()`\n- the tests import from `crate::lex`\n\nRunning the tests next."},
            tool_call(BASH_CALL, "bash", json!({"command":"cargo test -p parser"})),
        ])),
    ]);
    // Two subagents the turn started: one still reading, one done.
    for frame in [
        json!({"type":"subagent_lifecycle","payload":{"id":"Imports","agent":"task","agentSource":"bundled","index":0,"status":"started"}}),
        json!({"type":"subagent_progress","payload":{"index":0,"agent":"task","agentSource":"bundled","task":"Complete assignment thoroughly:\n\nList every file that imports parse::lex","assignment":"List every file that imports parse::lex","progress":{"id":"Imports","status":"running","currentTool":"grep"}}}),
        json!({"type":"subagent_lifecycle","payload":{"id":"Docs","agent":"task","agentSource":"bundled","index":1,"status":"started"}}),
        json!({"type":"subagent_progress","payload":{"index":1,"agent":"task","agentSource":"bundled","task":"Complete assignment thoroughly:\n\nCheck the docs for mentions of the old lexer path","assignment":"Check the docs for mentions of the old lexer path","progress":{"id":"Docs","status":"completed"}}}),
        json!({"type":"subagent_lifecycle","payload":{"id":"Docs","agent":"task","agentSource":"bundled","index":1,"status":"completed"}}),
    ] {
        busy.transcript.apply(&agent(frame));
    }
    busy.transcript.load_subagent_messages(
        "Imports",
        &[assistant(json!([
            {"type":"text","text":"Searching the workspace for uses of `parse::lex`."},
            tool_call("demo-sub-grep", "grep", json!({"pattern":"parse::lex"})),
        ]))],
    );
    busy.transcript.load_subagent_messages(
        "Docs",
        &[assistant(
            json!([{"type":"text","text":"No page mentions the old path. Nothing to change."}]),
        )],
    );
    busy.set_busy(true);
    busy.approvals.push(UiRequest {
        id: APPROVAL_ID.to_owned(),
        method: "select".to_owned(),
        title: Some("Allow tool: bash\nCommand: cargo test -p parser".to_owned()),
        options: vec![
            "Approve".to_owned(),
            "Approve bash for this session".to_owned(),
            DENY.to_owned(),
        ],
        approval: true,
        tool_call_id: Some(BASH_CALL.to_owned()),
        raw: Value::Null,
    });

    let mut idle = OmpSession::new(IDLE_ID.to_owned(), "/work/uploader".into(), Phase::Ready);
    idle.model = Some(DEFAULT_MODEL.to_owned());
    idle.transcript.load_messages(&[
        user("Why does upload_retries_on_timeout fail on CI only?"),
        assistant(json!([{"type":"text","text":"The test sleeps for a fixed **200 ms** and the CI runners are slower. Waiting on the retry counter instead of the clock fixes it."}])),
    ]);

    let history = vec![
        summary(BUSY_ID, "Refactor the parser", "/work/parser", ago(0)),
        summary(
            IDLE_ID,
            "Fix the flaky upload test",
            "/work/uploader",
            ago(1),
        ),
        summary(
            "01a2861c-0000-7000-8000-00000000d003",
            "Release notes for 0.10",
            "/work/site",
            ago(2),
        ),
        summary(
            "01a2861c-0000-7000-8000-00000000d004",
            "Bump the dependencies",
            "/work/parser",
            ago(26),
        ),
        summary(
            "01a2861c-0000-7000-8000-00000000d005",
            "Spike: wasm build",
            "/work/wasm-spike",
            ago(24 * 5),
        ),
    ];
    (vec![busy, idle], history, BUSY_ID.to_owned())
}

/// A saved session opened from the list.
pub fn history_session(id: &str, cwd: PathBuf) -> OmpSession {
    let mut session = OmpSession::new(id.to_owned(), cwd, Phase::Ready);
    session.model = Some(DEFAULT_MODEL.to_owned());
    session.transcript.load_messages(&[
        user("Summarise what changed since the last release."),
        assistant(json!([{"type":"text","text":"Three user-visible changes: faster start, a new **Calls** page and fixed reminders."}])),
    ]);
    session
}

fn agent(frame: Value) -> Event {
    Event::from_frame(frame)
}

/// A sent message shows, and a canned answer follows: nothing leaves the app.
pub fn send(workspace: &mut OmpWorkspace, id: &str, text: &str) {
    let Some(session) = workspace.session_mut(id) else {
        return;
    };
    session
        .transcript
        .apply(&agent(json!({"type":"message_start",
        "message":{"role":"user","content":[{"type":"text","text":text}]}})));
    let reply = uuid::Uuid::new_v4().to_string();
    session.transcript.apply(&agent(json!({"type":"message_end","messageId":reply,
        "message":{"role":"assistant","content":[{"type":"text","text":"This is the demo: the message stayed in the app."}],"stopReason":"stop"}})));
}

pub fn stop(workspace: &mut OmpWorkspace, id: &str) {
    let Some(session) = workspace.session_mut(id) else {
        return;
    };
    session.approvals.clear();
    session.set_busy(false);
    session
        .transcript
        .apply(&agent(json!({"type":"agent_end","messages":[]})));
}

/// The approved (or denied) demo command finishes at once.
pub fn answered(session: &mut OmpSession, request: &UiRequest, answer: &UiAnswer) {
    let Some(call) = request.tool_call_id.as_deref() else {
        return;
    };
    let denied = !matches!(answer, UiAnswer::Value(label) if label != DENY);
    let (text, end) = if denied {
        (
            "Tool call denied by user: bash",
            "Denied, so the tests did not run.",
        )
    } else {
        (
            "test result: ok. 42 passed; 0 failed",
            "All 42 tests pass. `lex()` now lives in **src/lex.rs**.",
        )
    };
    session.transcript.apply(&agent(
        json!({"type":"tool_execution_end","toolCallId":call,
        "toolName":"bash","result":{"content":[{"type":"text","text":text}]},"isError":denied}),
    ));
    session.transcript.apply(&agent(json!({"type":"message_end","messageId":"demo-done",
        "message":{"role":"assistant","content":[{"type":"text","text":end}],"stopReason":"stop"}})));
    session.set_busy(false);
}

pub fn models() -> Vec<ModelRow> {
    [
        ("anthropic", "claude-sonnet-4-5", "Sonnet 4.5", true),
        ("openai", "gpt-5.2", "GPT-5.2", false),
        ("llama.cpp", "qwen3-coder", "qwen3-coder", false),
    ]
    .into_iter()
    .map(|(provider, id, name, current)| ModelRow {
        provider: provider.to_owned(),
        id: id.to_owned(),
        name: name.to_owned(),
        current,
        thinking: ["off", "low", "medium", "high"].map(str::to_owned).to_vec(),
        thinking_level: Some("medium".to_owned()),
        roles: if current {
            vec!["default".to_owned()]
        } else {
            Vec::new()
        },
        ..ModelRow::default()
    })
    .collect()
}

/// The settings the demo page shows: a few of omp's real keys across the
/// curated pages, a configured credential and two terminal-UI keys.
pub fn settings() -> Vec<::omp::SettingEntry> {
    let json = json!({
        "modelRoles": {"value": {"default": "anthropic/claude-sonnet-4-5"}, "type": "record", "description": "Which model each role uses"},
        "modelRoleStorage": {"value": "global", "type": "enum", "description": "Where model selector role assignments are saved"},
        "defaultThinkingLevel": {"value": "medium", "type": "enum", "description": "How much the model thinks by default"},
        "temperature": {"value": 0.7, "type": "number", "description": "Sampling temperature"},
        "disabledProviders": {"value": ["ollama"], "type": "array", "description": "Providers omp does not use"},
        "usage.refreshInterval": {"value": "5m", "type": "enum", "description": "How often omp polls provider usage endpoints"},
        "tools.approvalMode": {"value": "always-ask", "type": "enum", "description": "Default approval behavior for tool calls. 'Always ask' auto-approves read-only tools only."},
        "tools.approval": {"value": {"bash": "prompt"}, "type": "record", "description": "Per-tool approval policies"},
        "tools.maxTimeout": {"value": 0, "type": "number", "description": "Maximum timeout in seconds the agent can set for any tool (0 = no limit)"},
        "bash.direnv": {"value": "auto", "type": "enum", "description": "Load direnv for bash commands"},
        "compaction.enabled": {"value": true, "type": "boolean", "description": "Compact the context when it grows too large"},
        "compaction.thresholdTokens": {"value": 150000, "type": "number", "description": "Context size that triggers compaction"},
        "retry.enabled": {"value": true, "type": "boolean", "description": "Retry a request that failed"},
        "retry.maxRetries": {"value": 3, "type": "number", "description": "How many times a failed request is retried"},
        "retry.baseDelayMs": {"value": 2000, "type": "number", "description": "First wait before a retry"},
        "memories.fallbackTokenLimit": {"value": 2000, "type": "number", "description": "Memory tokens injected when no budget is known"},
        "hindsight.apiToken": {"redacted": true, "type": "string", "description": "Token for the hindsight memory service"},
        "mcp.startupTimeoutMs": {"value": 30000, "type": "number", "description": "How long an MCP server may take to start"},
        "mcp.notifications": {"value": true, "type": "boolean", "description": "Show MCP server notifications"},
        "tui.mouse": {"value": true, "type": "boolean", "description": "Mouse support in the terminal screen"},
        "theme.dark": {"value": "dark", "type": "string", "description": "Terminal color theme"}
    });
    ::omp::parse_list(&json.to_string()).expect("the demo settings parse")
}

/// The entries the demo's Branch and Tree pickers offer.
pub fn picker_rows(action: SessionAction) -> Vec<PickerRow> {
    match action {
        SessionAction::Tree => tree_rows(&json!({
            "leafId": "a3",
            "tree": [{
                "entry": {"id":"u1","type":"message","message":{"role":"user","content":"Split lex() out of parse.rs into its own module."}},
                "children": [{
                    "entry": {"id":"a1","type":"message","message":{"role":"assistant","content":[{"type":"text","text":"I'll start by reading parse.rs."}]}},
                    "children": [
                        {"entry":{"id":"a2","type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Moved lex() to src/lex.rs and updated the imports."}]}},"children":[]},
                        {"entry":{"id":"a3","type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Kept lex() in place and added a lex module that re-exports it."}]}},"children":[]}
                    ]
                }]
            }]
        })),
        _ => branch_rows(&json!([
            {"entryId":"u1","text":"Split lex() out of parse.rs into its own module and keep the tests green."},
            {"entryId":"u2","text":"Run the tests again"}
        ])),
    }
}
