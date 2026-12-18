use ::omp::{Event, PromptStatus};
use serde_json::Value;

use super::subagents::{SubagentModel, SubagentRow, TailLine};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    /// The model has written the call; omp has not started it (it may be
    /// waiting for approval).
    Pending,
    Running,
    Done,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
    Abandoned,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TodoItem {
    pub phase: String,
    pub content: String,
    pub status: TodoStatus,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Row {
    User {
        text: String,
    },
    Assistant {
        text: String,
        thinking: Option<String>,
        streaming: bool,
    },
    Tool {
        call_id: String,
        name: String,
        summary: String,
        status: ToolStatus,
        /// At most the last [`TOOL_OUTPUT_LIMIT`] bytes; a longer output
        /// keeps its tail behind [`OUTPUT_CUT_MARKER`].
        output: Option<String>,
    },
    /// The session's todo list; at most one row, replaced in place.
    Todos(Vec<TodoItem>),
    Notice {
        level: String,
        text: String,
    },
}

/// Bytes of a tool's output a row keeps: the end of it, where results and
/// errors are.
pub const TOOL_OUTPUT_LIMIT: usize = 64 * 1024;
/// Starts a tool output whose beginning was cut to [`TOOL_OUTPUT_LIMIT`].
pub const OUTPUT_CUT_MARKER: &str = "[…]\n";

/// Transcript rows built by replaying omp's event stream.
///
/// A tool call's events name it by its tool-call id, and some providers give
/// several calls the same id (a local llama.cpp engine named every call
/// `call_1`). So each call the model writes gets a row of its own, and
/// omp's events about a call go to the oldest row of that id that has not
/// reached their stage yet: a start to the oldest call not started, an
/// update or an end to the oldest one running (or, without a start, not
/// started), first in, first out. Only the rows of the current assistant
/// message's calls take part (`tool_floor`): a later message's call that
/// reuses an id never changes a row further up.
#[derive(Debug, Default)]
pub struct TranscriptModel {
    rows: Vec<Row>,
    /// The session's subagents; not part of the transcript rows, which stay
    /// the main agent's own.
    subagents: SubagentModel,
    /// Row of the assistant message being streamed.
    streaming: Option<usize>,
    /// `messageId` of the last assistant message that ended, so a repeated
    /// `message_end` is recognised.
    last_ended: Option<String>,
    /// First row of the current assistant message: the tool calls an event
    /// can belong to are at or after it (calls of earlier messages have
    /// ended, or never will).
    tool_floor: usize,
    /// The calls the current message announced, by id and content index, so
    /// a repeated announcement updates its row instead of adding one.
    announced: Vec<(String, u64)>,
}

const SUMMARY_MAX_CHARS: usize = 120;

/// What an event says about a tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// The model wrote the call (content block `index` of its message).
    Announced(Option<u64>),
    /// omp started running it.
    Started,
    /// Output while it runs.
    Progress,
    /// It ended (`Done` or `Failed`).
    Ended(ToolStatus),
}

impl TranscriptModel {
    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    /// Subagents the session started, in the order they began.
    pub fn subagents(&self) -> &[SubagentRow] {
        self.subagents.rows()
    }

    /// The newest lines of subagent `id`'s own transcript.
    pub fn subagent_tail(&self, id: &str) -> &[TailLine] {
        self.subagents.tail(id)
    }

    /// Takes the `subagents` of a `get_subagents` answer.
    pub fn load_subagents(&mut self, subagents: &[Value]) {
        self.subagents.load_snapshot(subagents);
    }

    /// Takes the `messages` of a `get_subagent_messages` answer for `id`.
    pub fn load_subagent_messages(&mut self, id: &str, messages: &[Value]) {
        self.subagents.load_messages(id, messages);
    }

    /// Forgets the subagents: the child that ran them is gone.
    pub fn clear_subagents(&mut self) {
        self.subagents.clear();
    }

    pub fn apply(&mut self, ev: &Event) {
        match ev {
            Event::Agent { kind, raw } => self.apply_agent(kind, raw),
            Event::Notice { level, message } => self.rows.push(Row::Notice {
                level: level.clone(),
                text: message.clone(),
            }),
            Event::PromptResult {
                status: PromptStatus::Error,
                error: Some(error),
                ..
            } => self.push_error(error),
            Event::Exited(_) => {
                self.finish_streaming();
                self.close_tool_calls();
            }
            _ => {}
        }
    }

    fn apply_agent(&mut self, kind: &str, raw: &Value) {
        match kind {
            "message_start" => self.message_start(&raw["message"]),
            "message_update" => self.message_update(raw),
            "message_end" => self.message_end(raw),
            "agent_end" => {
                self.finish_streaming();
                self.close_tool_calls();
            }
            "tool_execution_start" => self.tool_start(raw),
            "tool_execution_update" => self.tool_update(raw),
            "tool_execution_end" => self.tool_end(raw),
            "todo_auto_clear" => self.set_todos(Vec::new()),
            "subagent_lifecycle" | "subagent_progress" | "subagent_event" => {
                self.subagents.apply(kind, raw)
            }
            _ => {}
        }
    }

    /// A new assistant message, or the end of a run: the tool calls so far
    /// take no more events, so an id a later call reuses starts a row of its
    /// own.
    fn close_tool_calls(&mut self) {
        self.tool_floor = self.rows.len();
        self.announced.clear();
    }

    fn message_start(&mut self, message: &Value) {
        match message["role"].as_str() {
            Some("user") => self.rows.push(Row::User {
                text: join_blocks(message, "text", "text"),
            }),
            Some("assistant") => {
                self.finish_streaming();
                self.close_tool_calls();
                self.rows.push(assistant_row(message, true));
                self.streaming = Some(self.rows.len() - 1);
            }
            _ => {}
        }
    }

    /// Each update carries the message so far (`partial`), so the row is
    /// rebuilt from it; that stays correct when omp merges deltas under
    /// backpressure. Tool calls become rows as soon as they are complete.
    fn message_update(&mut self, raw: &Value) {
        let event = &raw["assistantMessageEvent"];
        if self.streaming.is_none() {
            // Attached mid-message: no message_start was seen.
            self.close_tool_calls();
            self.rows.push(assistant_row(&event["partial"], true));
            self.streaming = Some(self.rows.len() - 1);
        }
        if let (Some(at), true) = (self.streaming, event["partial"].is_object()) {
            self.rows[at] = assistant_row(&event["partial"], true);
        }
        if event["type"] == "toolcall_end" {
            let call = &event["toolCall"];
            if let Some(id) = call["id"].as_str() {
                let summary = summarize_args(&call["arguments"]);
                let index = event["contentIndex"].as_u64();
                self.tool_event(id, call["name"].as_str(), summary, Stage::Announced(index));
            }
        }
    }

    fn message_end(&mut self, raw: &Value) {
        let message = &raw["message"];
        if message["role"] != "assistant" {
            return;
        }
        let id = raw["messageId"].as_str();
        let row = assistant_row(message, false);
        if self.streaming.is_none() && self.is_repeat(id, &row) {
            return;
        }
        self.last_ended = id.map(str::to_owned);
        // A message of only tool calls has no text and no thinking to show.
        let empty = matches!(&row, Row::Assistant { text, thinking: None, .. } if text.is_empty());
        match (self.streaming.take(), empty) {
            (Some(at), true) => {
                self.remove_row(at);
            }
            (Some(at), false) => self.rows[at] = row,
            (None, true) => {}
            (None, false) => self.rows.push(row),
        }
        if message["stopReason"] == "error"
            && let Some(error) = message["errorMessage"].as_str()
        {
            self.push_error(error);
        }
    }

    /// Removes row `at`, keeping the indexes that point past it right.
    fn remove_row(&mut self, at: usize) {
        self.rows.remove(at);
        if let Some(streaming) = &mut self.streaming
            && *streaming > at
        {
            *streaming -= 1;
        }
        if self.tool_floor > at {
            self.tool_floor -= 1;
        }
    }

    /// Whether a `message_end` that finds no streaming row repeats the end
    /// of the last message: the same `messageId`, or without one, the same
    /// content as the last assistant row.
    fn is_repeat(&self, id: Option<&str>, row: &Row) -> bool {
        match id {
            Some(id) => self.last_ended.as_deref() == Some(id),
            None => self
                .rows
                .iter()
                .rev()
                .find(|r| matches!(r, Row::Assistant { .. } | Row::User { .. }))
                .is_some_and(|last| last == row),
        }
    }

    /// An error notice, unless the last row already says the same (omp
    /// reports a failed turn on the message and again on the prompt).
    fn push_error(&mut self, error: &str) {
        let repeated = matches!(self.rows.last(), Some(Row::Notice { level, text }) if level == "error" && text == error);
        if !repeated {
            self.rows.push(Row::Notice {
                level: "error".to_owned(),
                text: error.to_owned(),
            });
        }
    }

    fn finish_streaming(&mut self) {
        if let Some(at) = self.streaming.take()
            && let Row::Assistant { streaming, .. } = &mut self.rows[at]
        {
            *streaming = false;
        }
    }

    fn tool_start(&mut self, raw: &Value) {
        let Some(id) = raw["toolCallId"].as_str() else {
            return;
        };
        let summary = summarize_args(&raw["args"]);
        self.tool_event(id, raw["toolName"].as_str(), summary, Stage::Started);
    }

    fn tool_update(&mut self, raw: &Value) {
        let Some(id) = raw["toolCallId"].as_str() else {
            return;
        };
        let output = output_tail(&raw["partialResult"]);
        let at = self.tool_event(id, raw["toolName"].as_str(), String::new(), Stage::Progress);
        if let Row::Tool { output: slot, .. } = &mut self.rows[at] {
            *slot = Some(output);
        }
    }

    fn tool_end(&mut self, raw: &Value) {
        let Some(id) = raw["toolCallId"].as_str() else {
            return;
        };
        let failed = raw["isError"].as_bool() == Some(true)
            || raw["result"]["isError"].as_bool() == Some(true);
        let status = if failed {
            ToolStatus::Failed
        } else {
            ToolStatus::Done
        };
        let output = output_tail(&raw["result"]);
        let at = self.tool_event(
            id,
            raw["toolName"].as_str(),
            String::new(),
            Stage::Ended(status),
        );
        if let Row::Tool { output: slot, .. } = &mut self.rows[at] {
            *slot = Some(output);
        }
        if !failed
            && raw["toolName"] == "todo"
            && let Some(phases) = raw["result"]["details"]["phases"].as_array()
        {
            self.set_todos(todo_items(phases));
        }
    }

    /// Replaces the rows with the transcript of a saved session, from its
    /// messages as `get_messages_page` returns them.
    pub fn load_messages(&mut self, messages: &[Value]) {
        self.rows.clear();
        self.streaming = None;
        self.last_ended = None;
        self.close_tool_calls();
        for message in messages {
            match message["role"].as_str() {
                Some("user") => self.rows.push(Row::User {
                    text: join_blocks(message, "text", "text"),
                }),
                Some("assistant") => self.load_assistant(message),
                Some("toolResult") => self.load_tool_result(message),
                _ => {}
            }
        }
    }

    fn load_assistant(&mut self, message: &Value) {
        // Its calls' results follow it; the calls before it have theirs.
        self.close_tool_calls();
        let row = assistant_row(message, false);
        if !matches!(&row, Row::Assistant { text, thinking: None, .. } if text.is_empty()) {
            self.rows.push(row);
        }
        for (index, call) in message["content"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            if call["type"] == "toolCall"
                && let Some(id) = call["id"].as_str()
            {
                let summary = summarize_args(&call["arguments"]);
                let stage = Stage::Announced(Some(index as u64));
                self.tool_event(id, call["name"].as_str(), summary, stage);
            }
        }
        if message["stopReason"] == "error"
            && let Some(error) = message["errorMessage"].as_str()
        {
            self.push_error(error);
        }
    }

    fn load_tool_result(&mut self, message: &Value) {
        let Some(id) = message["toolCallId"].as_str() else {
            return;
        };
        let failed = message["isError"].as_bool() == Some(true);
        let status = if failed {
            ToolStatus::Failed
        } else {
            ToolStatus::Done
        };
        let at = self.tool_event(
            id,
            message["toolName"].as_str(),
            String::new(),
            Stage::Ended(status),
        );
        if let Row::Tool { output, .. } = &mut self.rows[at] {
            *output = Some(output_tail(message));
        }
        if !failed
            && message["toolName"] == "todo"
            && let Some(phases) = message["details"]["phases"].as_array()
        {
            self.set_todos(todo_items(phases));
        }
    }

    /// Takes what an event says about call `id` to the call's row (see
    /// [`TranscriptModel`]), creating the row when no row of the current
    /// message's calls is waiting for it. Returns the row's index. A status
    /// never goes back, and an empty `summary` keeps the one already known.
    fn tool_event(&mut self, id: &str, name: Option<&str>, summary: String, stage: Stage) -> usize {
        let status = match stage {
            Stage::Announced(_) => ToolStatus::Pending,
            Stage::Started | Stage::Progress => ToolStatus::Running,
            Stage::Ended(status) => status,
        };
        let at = match stage {
            Stage::Announced(index) => self.announced_row(id, index),
            Stage::Started => self.oldest_tool(id, ToolStatus::Pending),
            Stage::Progress | Stage::Ended(_) => self
                .oldest_tool(id, ToolStatus::Running)
                .or_else(|| self.oldest_tool(id, ToolStatus::Pending)),
        };
        let Some(at) = at else {
            self.rows.push(Row::Tool {
                call_id: id.to_owned(),
                name: name.unwrap_or_default().to_owned(),
                summary,
                status,
                output: None,
            });
            return self.rows.len() - 1;
        };
        if let Row::Tool {
            name: n,
            summary: s,
            status: st,
            ..
        } = &mut self.rows[at]
        {
            if n.is_empty()
                && let Some(name) = name
            {
                *n = name.to_owned();
            }
            if s.is_empty() {
                *s = summary;
            }
            if status_rank(status) > status_rank(*st) {
                *st = status;
            }
        }
        at
    }

    /// The row of a call the current message announced before, as block
    /// `index` with id `id`; `None` for a new call, which it records.
    fn announced_row(&mut self, id: &str, index: Option<u64>) -> Option<usize> {
        let index = index?;
        let known = self
            .announced
            .iter()
            .any(|(call, at)| call == id && *at == index);
        if !known {
            self.announced.push((id.to_owned(), index));
            return None;
        }
        // The calls of `id` are in the order they were announced.
        let nth = self
            .announced
            .iter()
            .filter(|(call, _)| call == id)
            .position(|(_, at)| *at == index)?;
        self.rows[self.tool_floor..]
            .iter()
            .enumerate()
            .filter(|(_, row)| matches!(row, Row::Tool { call_id, .. } if call_id == id))
            .nth(nth)
            .map(|(at, _)| self.tool_floor + at)
    }

    /// The oldest row of the current message's calls with id `id` at `status`.
    fn oldest_tool(&self, id: &str, status: ToolStatus) -> Option<usize> {
        self.rows[self.tool_floor..]
            .iter()
            .position(|row| {
                matches!(row, Row::Tool { call_id, status: s, .. } if call_id == id && *s == status)
            })
            .map(|at| self.tool_floor + at)
    }

    /// Replaces the todo list in place; an empty list removes the row.
    fn set_todos(&mut self, items: Vec<TodoItem>) {
        let at = self.rows.iter().position(|r| matches!(r, Row::Todos(_)));
        match (at, items.is_empty()) {
            (Some(at), true) => self.remove_row(at),
            (Some(at), false) => self.rows[at] = Row::Todos(items),
            (None, false) => self.rows.push(Row::Todos(items)),
            (None, true) => {}
        }
    }
}

fn status_rank(s: ToolStatus) -> u8 {
    match s {
        ToolStatus::Pending => 0,
        ToolStatus::Running => 1,
        ToolStatus::Done | ToolStatus::Failed => 2,
    }
}

/// Concatenates the `field` of every content block of type `ty` in
/// `message.content` (a plain string content counts as one text block).
fn join_blocks(message: &Value, ty: &str, field: &str) -> String {
    match &message["content"] {
        Value::String(s) if ty == "text" => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b["type"] == ty)
            .filter_map(|b| b[field].as_str())
            .collect(),
        _ => String::new(),
    }
}

/// The text blocks of `result.content` joined, cut to their last
/// [`TOOL_OUTPUT_LIMIT`] bytes behind [`OUTPUT_CUT_MARKER`]. Copies only what
/// it keeps: omp resends the whole partial output with every update.
fn output_tail(result: &Value) -> String {
    let parts: Vec<&str> = match &result["content"] {
        Value::String(s) => vec![s.as_str()],
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect(),
        _ => Vec::new(),
    };
    let total: usize = parts.iter().map(|p| p.len()).sum();
    if total <= TOOL_OUTPUT_LIMIT {
        return parts.concat();
    }
    let mut skip = total - TOOL_OUTPUT_LIMIT;
    let mut kept = String::with_capacity(OUTPUT_CUT_MARKER.len() + TOOL_OUTPUT_LIMIT);
    kept.push_str(OUTPUT_CUT_MARKER);
    for part in parts {
        if skip >= part.len() {
            skip -= part.len();
            continue;
        }
        let mut start = skip;
        while !part.is_char_boundary(start) {
            start += 1;
        }
        kept.push_str(&part[start..]);
        skip = 0;
    }
    kept
}

fn assistant_row(message: &Value, streaming: bool) -> Row {
    let thinking = join_blocks(message, "thinking", "thinking");
    Row::Assistant {
        text: join_blocks(message, "text", "text"),
        thinking: (!thinking.is_empty()).then_some(thinking),
        streaming,
    }
}

/// One line describing a tool call: the command or path it works on.
fn summarize_args(args: &Value) -> String {
    let Some(map) = args.as_object() else {
        return String::new();
    };
    let preferred = ["command", "path", "file", "url", "query", "pattern"];
    let value = preferred
        .iter()
        .find_map(|k| map.get(*k).and_then(Value::as_str))
        .or_else(|| map.values().find_map(Value::as_str));
    let line = value.unwrap_or_default().lines().next().unwrap_or_default();
    match line.char_indices().nth(SUMMARY_MAX_CHARS) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line.to_owned(),
    }
}

fn todo_items(phases: &[Value]) -> Vec<TodoItem> {
    phases
        .iter()
        .flat_map(|phase| {
            let name = phase["name"].as_str().unwrap_or_default();
            phase["tasks"]
                .as_array()
                .into_iter()
                .flatten()
                .map(move |t| TodoItem {
                    phase: name.to_owned(),
                    content: t["content"].as_str().unwrap_or_default().to_owned(),
                    status: match t["status"].as_str() {
                        Some("in_progress") => TodoStatus::InProgress,
                        Some("completed") => TodoStatus::Completed,
                        Some("abandoned") => TodoStatus::Abandoned,
                        _ => TodoStatus::Pending,
                    },
                })
        })
        .collect()
}
