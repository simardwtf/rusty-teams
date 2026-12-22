//! What a session's action bar may do (fork, branch, tree, compact, hand off,
//! export, rename), what its answers mean for the panel, and the entry
//! pickers of Branch and Tree. Nothing here talks to omp.

use std::collections::HashMap;

use serde_json::Value;

/// The `code` omp refuses a session-changing command with while the session
/// works (a turn, a compaction, or background work that can still wake it).
pub const SESSION_BUSY: &str = "session_busy";

const LABEL_CHARS: usize = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionAction {
    /// The whole session into a new session file.
    Fork,
    /// A new session from a chosen user message.
    Branch,
    /// Move to another entry of the session tree.
    Tree,
    Compact,
    Handoff,
    Export,
    Rename,
}

impl SessionAction {
    /// Changes the conversation omp holds: refused while the session is
    /// busy (spec 7.4). Export and rename only read it or name it.
    pub fn mutates(self) -> bool {
        !matches!(self, Self::Export | Self::Rename)
    }

    /// Picks an entry first.
    pub fn picks_entry(self) -> bool {
        matches!(self, Self::Branch | Self::Tree)
    }
}

/// One entry a picker offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickerRow {
    pub entry_id: String,
    pub label: String,
    /// Nesting: grows where the session branched.
    pub depth: usize,
    /// The tree's leaf is this entry (or the visible one it follows).
    pub current: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Picker {
    Loading(SessionAction),
    Ready {
        action: SessionAction,
        rows: Vec<PickerRow>,
    },
    Failed {
        action: SessionAction,
        error: String,
    },
}

impl Picker {
    pub fn action(&self) -> SessionAction {
        match self {
            Picker::Loading(action)
            | Picker::Ready { action, .. }
            | Picker::Failed { action, .. } => *action,
        }
    }
}

/// What the panel does after an action's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// omp did not do it (the user or an extension cancelled), or there was
    /// nothing to do.
    Cancelled,
    /// Same session, its conversation changed: read the transcript again;
    /// `composer` is text omp hands back for the message box.
    Reload {
        composer: Option<String>,
    },
    /// The session now lives under `session_id`: the panel opens that one.
    Switch {
        session_id: String,
        composer: Option<String>,
    },
    /// The session moved but omp did not say where.
    Unknown,
    Compacted {
        tokens_before: Option<u64>,
    },
    Exported {
        path: String,
    },
    Renamed,
}

/// The enable state of the action bar and its entry picker, per session.
#[derive(Debug, Default)]
pub struct SessionActions {
    /// omp refused a command with [`SESSION_BUSY`] and has not settled since:
    /// it knows work the panel does not (background jobs).
    omp_busy: bool,
    running: Option<SessionAction>,
    picker: Option<Picker>,
}

impl SessionActions {
    /// Whether `action` may start. `turn_busy`: the panel sees a turn (or the
    /// prompt that starts one) running. A mutating action waits for the
    /// session to be idle; no action starts while another runs.
    pub fn enabled(&self, action: SessionAction, turn_busy: bool) -> bool {
        self.running.is_none() && !(action.mutates() && (turn_busy || self.omp_busy))
    }

    pub fn running(&self) -> Option<SessionAction> {
        self.running
    }

    /// Marks `action` as running; `false` (nothing marked) when it may not.
    pub fn begin(&mut self, action: SessionAction, turn_busy: bool) -> bool {
        let allowed = self.enabled(action, turn_busy);
        if allowed {
            self.running = Some(action);
        }
        allowed
    }

    /// The running action ended, whatever came of it.
    pub fn finish(&mut self) {
        self.running = None;
    }

    /// omp refused with `code`: [`SESSION_BUSY`] disables the mutating
    /// actions until the session settles.
    pub fn refused(&mut self, code: Option<&str>) {
        if code == Some(SESSION_BUSY) {
            self.omp_busy = true;
        }
        self.running = None;
    }

    /// The session went quiet (`session_settled`, or its turn ended).
    pub fn settled(&mut self) {
        self.omp_busy = false;
    }

    pub fn picker(&self) -> Option<&Picker> {
        self.picker.as_ref()
    }

    pub fn open_picker(&mut self, action: SessionAction) {
        self.picker = Some(Picker::Loading(action));
    }

    pub fn set_picker_rows(&mut self, action: SessionAction, rows: Vec<PickerRow>) {
        if matches!(self.picker, Some(Picker::Loading(a)) if a == action) {
            self.picker = Some(Picker::Ready { action, rows });
        }
    }

    pub fn fail_picker(&mut self, action: SessionAction, error: String) {
        if matches!(self.picker, Some(Picker::Loading(a)) if a == action) {
            self.picker = Some(Picker::Failed { action, error });
        }
    }

    pub fn close_picker(&mut self) {
        self.picker = None;
    }
}

/// What `action`'s answer means. `reply`: the command's data; `state`: a
/// `get_state` taken after it (a fork, a branch or a handoff may move the
/// child to a session file with another id); `current_id`: the id the panel
/// holds the session under.
pub fn outcome(
    action: SessionAction,
    current_id: &str,
    reply: &Value,
    state: Option<&Value>,
) -> Outcome {
    let cancelled = reply["cancelled"].as_bool() == Some(true);
    let moved = |composer: Option<String>, unknown: Outcome| match state
        .and_then(|state| state["sessionId"].as_str())
    {
        Some(id) if id != current_id => Outcome::Switch {
            session_id: id.to_owned(),
            composer,
        },
        Some(_) => Outcome::Reload { composer },
        None => unknown,
    };
    match action {
        SessionAction::Fork if cancelled => Outcome::Cancelled,
        SessionAction::Fork => moved(None, Outcome::Unknown),
        SessionAction::Branch if cancelled => Outcome::Cancelled,
        SessionAction::Branch => moved(text(&reply["text"]), Outcome::Unknown),
        SessionAction::Tree if cancelled || reply["aborted"].as_bool() == Some(true) => {
            Outcome::Cancelled
        }
        SessionAction::Tree => Outcome::Reload {
            composer: text(&reply["editorText"]),
        },
        SessionAction::Compact => Outcome::Compacted {
            tokens_before: reply["tokensBefore"].as_u64(),
        },
        SessionAction::Handoff if cancelled => Outcome::Cancelled,
        SessionAction::Handoff => moved(None, Outcome::Reload { composer: None }),
        SessionAction::Export => match reply["path"].as_str() {
            Some(path) => Outcome::Exported {
                path: path.to_owned(),
            },
            None => Outcome::Cancelled,
        },
        SessionAction::Rename => Outcome::Renamed,
    }
}

fn text(value: &Value) -> Option<String> {
    value.as_str().filter(|t| !t.is_empty()).map(str::to_owned)
}

/// The user messages Branch offers, from `get_branch_messages`' `messages`.
pub fn branch_rows(messages: &Value) -> Vec<PickerRow> {
    messages
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            Some(PickerRow {
                entry_id: m["entryId"].as_str()?.to_owned(),
                label: label_of(m["text"].as_str()?),
                depth: 0,
                current: false,
            })
        })
        .collect()
}

/// The entries Tree offers, from `get_tree`'s answer: messages of the user
/// and of the assistant, compactions and branch summaries, in tree order.
/// Entries without a place of their own in a conversation (model and
/// thinking changes, titles, labels, tool results, extension data) are left
/// out. Depth grows only where the session branched.
pub fn tree_rows(tree: &Value) -> Vec<PickerRow> {
    struct Flat {
        id: String,
        parent: Option<String>,
        label: Option<String>,
        depth: usize,
    }
    let mut flat: Vec<Flat> = Vec::new();
    // Explicit stack: a long session is a chain thousands of entries deep.
    let mut stack: Vec<(&Value, usize)> = tree["tree"]
        .as_array()
        .into_iter()
        .flatten()
        .rev()
        .map(|node| (node, 0))
        .collect();
    while let Some((node, depth)) = stack.pop() {
        let entry = &node["entry"];
        let Some(id) = entry["id"].as_str() else {
            continue;
        };
        flat.push(Flat {
            id: id.to_owned(),
            parent: entry["parentId"].as_str().map(str::to_owned),
            label: entry_label(entry),
            depth,
        });
        let children = node["children"].as_array().map_or(&[][..], Vec::as_slice);
        let below = depth + usize::from(children.len() > 1);
        stack.extend(children.iter().rev().map(|child| (child, below)));
    }
    let index: HashMap<&str, usize> = flat
        .iter()
        .enumerate()
        .map(|(at, f)| (f.id.as_str(), at))
        .collect();
    // The leaf may be an entry without a row (a title change): the row it
    // follows is the current one.
    let mut current = tree["leafId"].as_str();
    let mut current_row = None;
    while let Some(id) = current {
        let Some(&at) = index.get(id) else { break };
        if flat[at].label.is_some() {
            current_row = Some(id);
            break;
        }
        current = flat[at].parent.as_deref();
    }
    flat.iter()
        .filter_map(|f| {
            Some(PickerRow {
                entry_id: f.id.clone(),
                label: f.label.clone()?,
                depth: f.depth,
                current: current_row == Some(f.id.as_str()),
            })
        })
        .collect()
}

/// The row text of a tree entry, `None` for one that has no row.
fn entry_label(entry: &Value) -> Option<String> {
    match entry["type"].as_str()? {
        "message" => {
            let message = &entry["message"];
            match message["role"].as_str()? {
                "user" => Some(format!("▸ {}", label_of(&content_text(message)))),
                "assistant" => {
                    let said = content_text(message);
                    if !said.trim().is_empty() {
                        return Some(label_of(&said));
                    }
                    let calls: Vec<&str> = message["content"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|b| b["type"] == "toolCall")
                        .filter_map(|b| b["name"].as_str())
                        .collect();
                    (!calls.is_empty()).then(|| format!("⚙ {}", calls.join(", ")))
                }
                _ => None,
            }
        }
        "compaction" => Some(format!(
            "⇲ {}",
            label_of(entry["summary"].as_str().unwrap_or_default())
        )),
        "branch_summary" => Some(format!(
            "⎇ {}",
            label_of(entry["summary"].as_str().unwrap_or_default())
        )),
        _ => None,
    }
}

fn content_text(message: &Value) -> String {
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

fn label_of(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    match line.char_indices().nth(LABEL_CHARS) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line.to_owned(),
    }
}
