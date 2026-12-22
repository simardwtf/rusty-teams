//! `omp -p --mode json`: a session header, then one JSON event per line.
//!
//! `message_update` events carry only deltas, so they are ignored. A completed message
//! arrives in `message_end`, and `agent_end` carries the whole conversation, whose last
//! assistant message is the answer.

use std::time::Duration;

use serde_json::Value;

use super::{RunEvent, truncate};

const DETAIL_LIMIT: usize = 60;

pub(super) fn parse_line(line: &str) -> Vec<RunEvent> {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return Vec::new();
    };
    match value.get("type").and_then(Value::as_str) {
        Some("session") => value
            .get("id")
            .and_then(Value::as_str)
            .map(|id| RunEvent::SessionId(id.to_string()))
            .into_iter()
            .collect(),
        Some("tool_execution_start") => vec![RunEvent::Step(step_label(&value))],
        Some("auto_retry_start") => vec![RunEvent::ApiRetry {
            message: value
                .get("errorMessage")
                .and_then(Value::as_str)
                .unwrap_or("request failed")
                .to_string(),
            retry_in: value
                .get("delayMs")
                .and_then(Value::as_f64)
                .filter(|millis| millis.is_finite() && *millis >= 0.0)
                .map(|millis| Duration::from_secs_f64(millis / 1000.0)),
        }],
        Some("message_end") => message_events(value.get("message")),
        Some("agent_end") => final_events(&value),
        _ => Vec::new(),
    }
}

fn message_events(message: Option<&Value>) -> Vec<RunEvent> {
    let Some(message) = message.filter(|message| is_assistant(message)) else {
        return Vec::new();
    };
    if let Some(failure) = failure(message) {
        return vec![RunEvent::Failed(failure)];
    }
    let text = message_text(message);
    if text.trim().is_empty() {
        Vec::new()
    } else {
        vec![RunEvent::Text(text)]
    }
}

/// A run can retry after an error message, so a failure here is not final: the runner
/// only reports it when the process also ends without an answer.
fn final_events(value: &Value) -> Vec<RunEvent> {
    if value.get("isTerminal").and_then(Value::as_bool) == Some(false) {
        return Vec::new();
    }
    let last = value
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|messages| messages.iter().rev().find(|message| is_assistant(message)));
    let Some(last) = last else {
        return vec![RunEvent::Failed("agent returned no answer".to_string())];
    };
    if let Some(failure) = failure(last) {
        return vec![RunEvent::Failed(failure)];
    }
    let text = message_text(last);
    if text.trim().is_empty() {
        vec![RunEvent::Failed("agent returned no answer".to_string())]
    } else {
        vec![RunEvent::Final(text)]
    }
}

fn is_assistant(message: &Value) -> bool {
    message.get("role").and_then(Value::as_str) == Some("assistant")
}

fn failure(message: &Value) -> Option<String> {
    let reason = message.get("stopReason").and_then(Value::as_str)?;
    if reason != "error" && reason != "aborted" {
        return None;
    }
    Some(
        message
            .get("errorMessage")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map_or_else(|| format!("agent run {reason}"), str::to_string),
    )
}

fn message_text(message: &Value) -> String {
    message
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

fn step_label(value: &Value) -> String {
    let name = value
        .get("toolName")
        .and_then(Value::as_str)
        .unwrap_or("tool");
    let detail = value
        .get("args")
        .and_then(Value::as_object)
        .and_then(|args| {
            ["path", "command"]
                .iter()
                .find_map(|key| args.get(*key).and_then(Value::as_str))
                .or_else(|| args.values().find_map(Value::as_str))
        });
    match detail {
        Some(detail) => format!("{name}: {}", truncate(detail, DETAIL_LIMIT)),
        None => name.to_string(),
    }
}
