//! Typed view of the frames an omp child writes to stdout.

use serde_json::{Map, Value};

/// How a child ended: its exit code (`None` when it was killed by a signal
/// or the code could not be read) and the last lines it wrote to stderr.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExitInfo {
    pub status: Option<i32>,
    pub stderr_tail: Vec<String>,
}

/// Why omp has no model to start on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoModelCause {
    /// Nothing is signed in, no provider key is in the environment and no
    /// local engine answers: sign in to a provider or add a model.
    NoModel,
    /// `enabledModels` is set and matches no model with credentials: the
    /// profile may well be signed in, and the setting is what to adjust.
    EnabledModels,
}

/// The fixed parts of the two messages omp writes to stderr before it exits
/// with status 1 because it has no model to start on (checked on omp 19.8.1,
/// in rpc-ui mode with and without `--no-session`).
const NO_MODEL_MESSAGES: [(&str, NoModelCause); 2] = [
    ("No default model selected", NoModelCause::NoModel),
    (
        "No model available matching enabledModels",
        NoModelCause::EnabledModels,
    ),
];

impl ExitInfo {
    /// Whether omp refused to start because the profile has no usable model:
    /// see [`ExitInfo::no_model_cause`].
    pub fn no_model(&self) -> bool {
        self.no_model_cause().is_some()
    }

    /// Why omp refused to start for want of a usable model: exit status 1
    /// and one of omp's two messages for it in the stderr tail. A model that
    /// was named and is gone (`Model "..." not found`) and every other exit
    /// give `None`.
    pub fn no_model_cause(&self) -> Option<NoModelCause> {
        if self.status != Some(1) {
            return None;
        }
        self.stderr_tail.iter().find_map(|line| {
            NO_MODEL_MESSAGES
                .iter()
                .find(|(fixed, _)| line.contains(fixed))
                .map(|(_, cause)| *cause)
        })
    }
}

/// Outcome of a prompt, from its `prompt_result` frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptStatus {
    Completed,
    Aborted,
    Error,
}

/// An `extension_ui_request` other than `cancel`.
#[derive(Debug, Clone, PartialEq)]
pub struct UiRequest {
    pub id: String,
    pub method: String,
    pub title: Option<String>,
    pub options: Vec<String>,
    /// Set on tool-approval selects.
    pub approval: bool,
    pub tool_call_id: Option<String>,
    pub raw: Value,
}

/// Methods that take no `extension_ui_response`: the presentation methods
/// and `open_url` (rpc.md, "Outbound request"). omp may wait on any other
/// method, including ones newer than this list.
const FIRE_AND_FORGET: &[&str] = &[
    "notify",
    "setStatus",
    "setWidget",
    "setTitle",
    "set_editor_text",
    "open_url",
];

impl UiRequest {
    /// Whether omp may be waiting for an answer: true for every method but
    /// the fire-and-forget ones. Answer each such request, with
    /// [`UiAnswer::Cancelled`] when it cannot be shown, so omp is not left
    /// waiting.
    pub fn expects_answer(&self) -> bool {
        !FIRE_AND_FORGET.contains(&self.method.as_str())
    }
}

/// Answer to a `UiRequest` that expects one.
#[derive(Debug, Clone, PartialEq)]
pub enum UiAnswer {
    Value(String),
    Confirmed(bool),
    Cancelled,
    /// Submitted values of a `form` request, by control name.
    Data(Map<String, Value>),
    /// The ordered answers to an extension `ask` dialog.
    Ask(Vec<AskAnswer>),
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AskAnswer {
    pub id: String,
    pub selected_options: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_input: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// A session or agent event (`agent_start`, `message_update`,
    /// `tool_execution_end`, `subagent_event`, ...); `kind` is its `type`.
    Agent {
        kind: String,
        raw: Value,
    },
    /// Completion of a prompt. `error` is the error message when `status`
    /// is `Error`.
    PromptResult {
        id: Option<String>,
        status: PromptStatus,
        error: Option<String>,
    },
    SessionSettled,
    UiRequest(UiRequest),
    /// omp closed the dialog `target_id`; a later answer to it is dropped.
    UiCancel {
        target_id: String,
    },
    Notice {
        level: String,
        message: String,
    },
    /// The child is gone. Always the last event.
    Exited(ExitInfo),
    /// A frame of an undocumented type, or a documented one missing a
    /// required field or carrying an unknown enum value.
    Unknown(Value),
}

/// Documented frame types delivered as [`Event::Agent`]: the session event
/// stream plus the other notifications `rpc.md` lists. Frames of features
/// this client never enables (host tools and URIs, live voice, dictation)
/// are not among them.
const AGENT_KINDS: &[&str] = &[
    "agent_start",
    "agent_end",
    "turn_start",
    "turn_end",
    "message_start",
    "message_update",
    "message_end",
    "tool_execution_start",
    "tool_execution_update",
    "tool_stream_update",
    "tool_execution_end",
    "auto_compaction_start",
    "auto_compaction_end",
    "manual_compaction_start",
    "manual_compaction_end",
    "auto_retry_start",
    "auto_retry_end",
    "cache_warming_start",
    "cache_warming_end",
    "retry_fallback_applied",
    "retry_fallback_succeeded",
    "model_changed",
    "thinking_level_changed",
    "config_warnings_changed",
    "advisor_cost_changed",
    "advisor_yielded",
    "advisor_catchup_start",
    "advisor_catchup_end",
    "ttsr_triggered",
    "todo_reminder",
    "todo_auto_clear",
    "irc_message",
    "goal_updated",
    "queue_update",
    "extension_error",
    "available_commands_update",
    "subagent_lifecycle",
    "subagent_progress",
    "subagent_event",
    "btw_delta",
    "btw_record",
    "command_output",
    "session_info_update",
    "config_update",
    "rpc_frame_error",
];

impl Event {
    /// Classifies one decoded stdout frame. Command responses and the
    /// `ready` frame are consumed by the client and never reach this.
    pub fn from_frame(frame: Value) -> Event {
        let kind = match frame.get("type").and_then(Value::as_str) {
            Some(kind) => kind.to_owned(),
            None => return Event::Unknown(frame),
        };
        match kind.as_str() {
            "prompt_result" => prompt_result(frame),
            "session_settled" => Event::SessionSettled,
            "extension_ui_request" => ui_request(frame),
            "notice" => notice(frame),
            k if AGENT_KINDS.contains(&k) => Event::Agent { kind, raw: frame },
            _ => Event::Unknown(frame),
        }
    }
}

fn str_field(frame: &Value, key: &str) -> Option<String> {
    frame.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn prompt_result(frame: Value) -> Event {
    let status = match frame.get("status").and_then(Value::as_str) {
        Some("completed") => PromptStatus::Completed,
        Some("aborted") => PromptStatus::Aborted,
        Some("error") => PromptStatus::Error,
        _ => return Event::Unknown(frame),
    };
    let error = match frame.get("error") {
        Some(Value::String(message)) => Some(message.clone()),
        Some(error) => str_field(error, "message"),
        None => None,
    };
    Event::PromptResult {
        id: str_field(&frame, "id"),
        status,
        error,
    }
}

fn ui_request(frame: Value) -> Event {
    let Some(method) = str_field(&frame, "method") else {
        return Event::Unknown(frame);
    };
    if method == "cancel" {
        return match str_field(&frame, "targetId") {
            Some(target_id) => Event::UiCancel { target_id },
            None => Event::Unknown(frame),
        };
    }
    let Some(id) = str_field(&frame, "id") else {
        return Event::Unknown(frame);
    };
    let options = frame
        .get("options")
        .and_then(Value::as_array)
        .map(|options| {
            options
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Event::UiRequest(UiRequest {
        id,
        method,
        title: str_field(&frame, "title"),
        options,
        approval: frame.get("approval").and_then(Value::as_bool) == Some(true),
        tool_call_id: str_field(&frame, "toolCallId"),
        raw: frame,
    })
}

fn notice(frame: Value) -> Event {
    match (str_field(&frame, "level"), str_field(&frame, "message")) {
        (Some(level), Some(message)) => Event::Notice { level, message },
        _ => Event::Unknown(frame),
    }
}
