use ::omp::{Event, PromptStatus};
use serde_json::Value;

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
        output: Option<String>,
    },
    /// The session's todo list; at most one row, replaced in place.
    Todos(Vec<TodoItem>),
    Notice {
        level: String,
        text: String,
    },
}

/// Transcript rows built by replaying omp's event stream.
#[derive(Debug, Default)]
pub struct TranscriptModel {
    rows: Vec<Row>,
    /// Row of the assistant message being streamed.
    streaming: Option<usize>,
}

const SUMMARY_MAX_CHARS: usize = 120;

impl TranscriptModel {
    pub fn rows(&self) -> &[Row] {
        &self.rows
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
            } => self.rows.push(Row::Notice {
                level: "error".to_owned(),
                text: error.clone(),
            }),
            Event::Exited(_) => self.finish_streaming(),
            _ => {}
        }
    }

    fn apply_agent(&mut self, kind: &str, raw: &Value) {
        match kind {
            "message_start" => self.message_start(&raw["message"]),
            "message_update" => self.message_update(raw),
            "message_end" => self.message_end(&raw["message"]),
            "agent_end" => self.finish_streaming(),
            "tool_execution_start" => self.tool_start(raw),
            "tool_execution_update" => self.tool_update(raw),
            "tool_execution_end" => self.tool_end(raw),
            "todo_auto_clear" => self.set_todos(Vec::new()),
            _ => {}
        }
    }

    fn message_start(&mut self, message: &Value) {
        match message["role"].as_str() {
            Some("user") => self.rows.push(Row::User {
                text: join_blocks(message, "text", "text"),
            }),
            Some("assistant") => {
                self.finish_streaming();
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
                self.upsert_tool(id, call["name"].as_str(), summary, ToolStatus::Pending);
            }
        }
    }

    fn message_end(&mut self, message: &Value) {
        if message["role"] != "assistant" {
            return;
        }
        let row = assistant_row(message, false);
        // A message of only tool calls has no text and no thinking to show.
        let empty = matches!(&row, Row::Assistant { text, thinking: None, .. } if text.is_empty());
        if empty {
            if let Some(at) = self.streaming.take() {
                self.rows.remove(at);
            }
            return;
        }
        match self.streaming.take() {
            Some(at) => self.rows[at] = row,
            None => self.rows.push(row),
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
        self.upsert_tool(id, raw["toolName"].as_str(), summary, ToolStatus::Running);
    }

    fn tool_update(&mut self, raw: &Value) {
        let Some(id) = raw["toolCallId"].as_str() else {
            return;
        };
        let output = join_blocks(&raw["partialResult"], "text", "text");
        self.upsert_tool(
            id,
            raw["toolName"].as_str(),
            String::new(),
            ToolStatus::Running,
        );
        if let Some(Row::Tool { output: slot, .. }) = self.tool_row(id) {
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
        self.upsert_tool(id, raw["toolName"].as_str(), String::new(), status);
        let output = join_blocks(&raw["result"], "text", "text");
        if let Some(Row::Tool {
            output: slot,
            status: slot_status,
            ..
        }) = self.tool_row(id)
        {
            *slot = Some(output);
            *slot_status = status;
        }
        if !failed
            && raw["toolName"] == "todo"
            && let Some(phases) = raw["result"]["details"]["phases"].as_array()
        {
            self.set_todos(todo_items(phases));
        }
    }

    /// Creates the row for call `id` or advances the existing one. A later
    /// event never sets a status back (`Pending` after `Running`), and an
    /// empty `summary` keeps the one already known.
    fn upsert_tool(&mut self, id: &str, name: Option<&str>, summary: String, status: ToolStatus) {
        match self.tool_row(id) {
            Some(Row::Tool {
                name: n,
                summary: s,
                status: st,
                ..
            }) => {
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
            _ => self.rows.push(Row::Tool {
                call_id: id.to_owned(),
                name: name.unwrap_or_default().to_owned(),
                summary,
                status,
                output: None,
            }),
        }
    }

    fn tool_row(&mut self, id: &str) -> Option<&mut Row> {
        self.rows
            .iter_mut()
            .rev()
            .find(|r| matches!(r, Row::Tool { call_id, .. } if call_id == id))
    }

    /// Replaces the todo list in place; an empty list removes the row.
    fn set_todos(&mut self, items: Vec<TodoItem>) {
        let at = self.rows.iter().position(|r| matches!(r, Row::Todos(_)));
        match (at, items.is_empty()) {
            (Some(at), true) => {
                self.rows.remove(at);
                if let Some(s) = &mut self.streaming
                    && *s > at
                {
                    *s -= 1;
                }
            }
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
