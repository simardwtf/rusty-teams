//! The subagents of a session, built from omp's `subagent_lifecycle`,
//! `subagent_progress` and `subagent_event` frames (sent once
//! `set_subagent_subscription` is on) and from the `get_subagents` and
//! `get_subagent_messages` answers. Frames of a shape this does not model are
//! ignored: omp may send more than it documents.

use std::collections::HashMap;

use serde_json::Value;

/// Rows kept: the oldest finished ones go first.
pub const MAX_SUBAGENTS: usize = 100;
/// Lines of a subagent's own transcript kept, the newest.
pub const TAIL_LINES: usize = 20;
/// Characters of one tail line kept.
pub const TAIL_LINE_CHARS: usize = 2000;
const TASK_CHARS: usize = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Aborted,
}

impl SubagentStatus {
    /// `subagent_lifecycle` statuses (`started` is running) and the
    /// `SubagentStatus` of progress records and `get_subagents`.
    fn parse(status: &str) -> Option<Self> {
        match status {
            "pending" => Some(Self::Pending),
            "started" | "running" => Some(Self::Running),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "aborted" => Some(Self::Aborted),
            _ => None,
        }
    }

    /// It will not run again: a late frame never brings it back.
    pub fn finished(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Aborted)
    }

    /// Steering and cancelling need a subagent that is still working.
    pub fn active(self) -> bool {
        !self.finished()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentRow {
    pub id: String,
    pub status: SubagentStatus,
    /// What it was asked to do, first line.
    pub task: String,
    /// The tool it is running now.
    pub tool: Option<String>,
}

/// One line of a subagent's own transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TailLine {
    Said(String),
    Tool { name: String, summary: String },
}

#[derive(Debug, Default)]
pub struct SubagentModel {
    rows: Vec<SubagentRow>,
    tails: HashMap<String, Vec<TailLine>>,
}

impl SubagentModel {
    pub fn rows(&self) -> &[SubagentRow] {
        &self.rows
    }

    pub fn tail(&self, id: &str) -> &[TailLine] {
        self.tails.get(id).map_or(&[], Vec::as_slice)
    }

    pub fn clear(&mut self) {
        self.rows.clear();
        self.tails.clear();
    }

    /// Subagents still working.
    pub fn active(&self) -> usize {
        self.rows.iter().filter(|r| r.status.active()).count()
    }

    /// Applies a subagent frame; any other `kind` changes nothing.
    pub fn apply(&mut self, kind: &str, raw: &Value) {
        let payload = &raw["payload"];
        match kind {
            "subagent_lifecycle" => self.lifecycle(payload),
            "subagent_progress" => self.progress(payload),
            "subagent_event" => self.event(payload),
            _ => {}
        }
    }

    fn lifecycle(&mut self, payload: &Value) {
        let Some(id) = payload["id"].as_str() else {
            return;
        };
        let Some(status) = payload["status"].as_str().and_then(SubagentStatus::parse) else {
            return;
        };
        let task = payload["description"]
            .as_str()
            .or_else(|| payload["agent"].as_str())
            .unwrap_or_default();
        self.upsert(id, Some(status), task, None, false);
    }

    fn progress(&mut self, payload: &Value) {
        let progress = &payload["progress"];
        let Some(id) = progress["id"].as_str() else {
            return;
        };
        let status = progress["status"].as_str().and_then(SubagentStatus::parse);
        let assignment = [&payload["assignment"], &progress["assignment"]]
            .into_iter()
            .find_map(Value::as_str);
        // `task` is the assignment with omp's framing text in front of it:
        // only a stand-in for a row that has nothing better.
        let task = assignment
            .or_else(|| {
                [&payload["task"], &progress["task"]]
                    .into_iter()
                    .find_map(Value::as_str)
            })
            .unwrap_or_default();
        let tool = progress["currentTool"].as_str();
        self.upsert(id, status, task, Some(tool), assignment.is_some());
    }

    /// `tool`: `Some(current tool)` when the frame reports the tool state.
    /// A task a row has already is only replaced by an `exact` one (the
    /// assignment itself).
    fn upsert(
        &mut self,
        id: &str,
        status: Option<SubagentStatus>,
        task: &str,
        tool: Option<Option<&str>>,
        exact: bool,
    ) {
        let task = first_line(task, TASK_CHARS);
        match self.rows.iter_mut().find(|r| r.id == id) {
            Some(row) => {
                if row.status.finished() {
                    // A late frame after the end.
                    return;
                }
                if let Some(status) = status {
                    row.status = status;
                }
                if !task.is_empty() && (exact || row.task.is_empty()) {
                    row.task = task;
                }
                if let Some(tool) = tool {
                    row.tool = tool.filter(|_| row.status.active()).map(str::to_owned);
                }
                if row.status.finished() {
                    row.tool = None;
                }
            }
            None => {
                let status = status.unwrap_or(SubagentStatus::Running);
                self.rows.push(SubagentRow {
                    id: id.to_owned(),
                    status,
                    task,
                    tool: tool
                        .flatten()
                        .filter(|_| status.active())
                        .map(str::to_owned),
                });
                self.trim();
            }
        }
    }

    fn trim(&mut self) {
        while self.rows.len() > MAX_SUBAGENTS {
            let at = self
                .rows
                .iter()
                .position(|r| r.status.finished())
                .unwrap_or(0);
            let gone = self.rows.remove(at);
            self.tails.remove(&gone.id);
        }
    }

    /// A subagent's own session event (level `events`): its tool in flight,
    /// and what it says and does for the tail.
    fn event(&mut self, payload: &Value) {
        let Some(id) = payload["id"].as_str() else {
            return;
        };
        let Some(row) = self.rows.iter_mut().find(|r| r.id == id) else {
            return;
        };
        let event = &payload["event"];
        match event["type"].as_str() {
            Some("tool_execution_start") if row.status.active() => {
                row.tool = event["toolName"].as_str().map(str::to_owned);
            }
            Some("tool_execution_end") => {
                row.tool = None;
                let name = event["toolName"].as_str().unwrap_or_default().to_owned();
                let summary = summarize(&event["args"]);
                push_tail(
                    self.tails.entry(id.to_owned()).or_default(),
                    TailLine::Tool { name, summary },
                );
            }
            Some("message_end") if event["message"]["role"] == "assistant" => {
                let text = message_text(&event["message"]);
                if !text.is_empty() {
                    push_tail(
                        self.tails.entry(id.to_owned()).or_default(),
                        TailLine::Said(tail_text(&text)),
                    );
                }
            }
            _ => {}
        }
    }

    /// Takes the `subagents` of a `get_subagents` answer: the running ones.
    /// A subagent the list lacks is left as it is: the answer may be older
    /// than a frame already applied.
    pub fn load_snapshot(&mut self, subagents: &[Value]) {
        for snapshot in subagents {
            let Some(id) = snapshot["id"].as_str() else {
                continue;
            };
            let status = snapshot["status"].as_str().and_then(SubagentStatus::parse);
            let assignment = snapshot["assignment"].as_str();
            let task = assignment
                .or_else(|| snapshot["task"].as_str())
                .or_else(|| snapshot["description"].as_str())
                .unwrap_or_default();
            let tool = snapshot["progress"]["currentTool"].as_str();
            self.upsert(id, status, task, Some(tool), assignment.is_some());
        }
    }

    /// Replaces the tail of subagent `id` with its transcript, as
    /// `get_subagent_messages` returns the messages.
    pub fn load_messages(&mut self, id: &str, messages: &[Value]) {
        let mut tail = Vec::new();
        for message in messages {
            match message["role"].as_str() {
                Some("assistant") => {
                    let text = message_text(message);
                    if !text.is_empty() {
                        push_tail(&mut tail, TailLine::Said(tail_text(&text)));
                    }
                    for call in message["content"].as_array().into_iter().flatten() {
                        if call["type"] == "toolCall" {
                            push_tail(
                                &mut tail,
                                TailLine::Tool {
                                    name: call["name"].as_str().unwrap_or_default().to_owned(),
                                    summary: summarize(&call["arguments"]),
                                },
                            );
                        }
                    }
                }
                _ => {}
            }
        }
        self.tails.insert(id.to_owned(), tail);
    }
}

fn push_tail(tail: &mut Vec<TailLine>, line: TailLine) {
    tail.push(line);
    if tail.len() > TAIL_LINES {
        tail.remove(0);
    }
}

/// The text blocks of an assistant message.
fn message_text(message: &Value) -> String {
    match &message["content"] {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect(),
        _ => String::new(),
    }
}

/// The end of `text`, at most [`TAIL_LINE_CHARS`] characters.
fn tail_text(text: &str) -> String {
    let text = text.trim();
    let chars = text.chars().count();
    if chars <= TAIL_LINE_CHARS {
        return text.to_owned();
    }
    let skip = chars - TAIL_LINE_CHARS;
    let start = text.char_indices().nth(skip).map_or(0, |(at, _)| at);
    format!("…{}", &text[start..])
}

fn first_line(text: &str, max: usize) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    match line.char_indices().nth(max) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line.to_owned(),
    }
}

/// The command or path a tool call works on, one line.
fn summarize(args: &Value) -> String {
    let Some(map) = args.as_object() else {
        return String::new();
    };
    let value = ["command", "path", "file", "url", "query", "pattern"]
        .iter()
        .find_map(|k| map.get(*k).and_then(Value::as_str))
        .or_else(|| map.values().find_map(Value::as_str));
    first_line(value.unwrap_or_default(), TASK_CHARS)
}
