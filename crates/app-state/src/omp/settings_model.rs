//! View model of the omp settings: which widget edits which key, the curated
//! pages, the dotted-prefix tree, the "Terminal UI" group and the banners.
//! Nothing here draws or runs omp; the page feeds it what `omp config` said
//! ([`SettingEntry`], [`SetOutcome`]) and writes through `ConfigStore`.
//!
//! A credential's value is never held: omp withholds it from `list`, a
//! credential field only ever writes, and [`SettingsModel::editor_text`]
//! returns nothing for one.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use omp::enum_table::ENUM_MEMBERS;
use omp::{SetOutcome, SettingEntry, SettingType};
use serde_json::Value;

/// The approval mode that runs every tool without asking. The app never
/// offers it: it is left out of the setting's choices, and a profile that has
/// it (set outside the app) gets the banner, see [`SettingsModel::unsafe_mode`].
const UNSAFE_APPROVAL_MODE: &str = "yolo";
const APPROVAL_MODE_KEY: &str = "tools.approvalMode";

/// Members of omp's enum settings, per key. A key without an entry is edited
/// as text, which omp validates when it is set.
#[derive(Debug, Clone, Default)]
pub struct EnumTable {
    members: HashMap<String, Vec<String>>,
}

impl EnumTable {
    pub fn new<'a>(rows: impl IntoIterator<Item = (&'a str, &'a [&'a str])>) -> Self {
        EnumTable {
            members: rows
                .into_iter()
                .map(|(key, members)| {
                    (
                        key.to_owned(),
                        members.iter().map(|m| (*m).to_owned()).collect(),
                    )
                })
                .collect(),
        }
    }

    /// The table generated from omp's own error text (`scripts/gen-omp-enums.sh`).
    pub fn bundled() -> Self {
        Self::new(ENUM_MEMBERS.iter().copied())
    }

    pub fn members(&self, key: &str) -> Option<&[String]> {
        self.members
            .get(key)
            .map(Vec::as_slice)
            .filter(|members| !members.is_empty())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Widget {
    Switch,
    Number,
    Text,
    Enum(Vec<String>),
    /// A JSON editor, for an array or a record.
    Json,
    /// A masked field that only writes: a credential.
    Secret,
}

/// The curated pages, shown ahead of the generic tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Page {
    Models,
    Providers,
    Approval,
    Context,
    Retry,
    Memory,
    Mcp,
}

impl Page {
    pub const ALL: [Page; 7] = [
        Page::Models,
        Page::Providers,
        Page::Approval,
        Page::Context,
        Page::Retry,
        Page::Memory,
        Page::Mcp,
    ];

    /// Stable id; the page's title is the locale key `omp.settings.page.<id>`.
    pub fn id(self) -> &'static str {
        match self {
            Page::Models => "models",
            Page::Providers => "providers",
            Page::Approval => "approval",
            Page::Context => "context",
            Page::Retry => "retry",
            Page::Memory => "memory",
            Page::Mcp => "mcp",
        }
    }

    /// The page a key belongs to, if a curated page has it.
    pub fn of(key: &str) -> Option<Page> {
        let first = key.split('.').next().unwrap_or(key);
        Some(match first {
            "model"
            | "models"
            | "modelRoles"
            | "modelRoleStorage"
            | "modelPreset"
            | "modelPresets"
            | "modelProviderOrder"
            | "modelTags"
            | "enabledModels"
            | "defaultThinkingLevel"
            | "thinkingBudgets"
            | "temperature"
            | "topP"
            | "topK"
            | "minP"
            | "repetitionPenalty"
            | "presencePenalty" => Page::Models,
            "providers" | "disabledProviders" | "auth" | "usage" => Page::Providers,
            "tools" | "bash" | "edit" | "read" | "find" | "grep" | "glob" | "ask"
            | "bashInterceptor" | "toolInterceptor" | "secrets" | "security" => Page::Approval,
            "compaction"
            | "context"
            | "contextFiles"
            | "contextPromotion"
            | "branchSummary"
            | "includeWorkspaceTree"
            | "extendedContext"
            | "snapcompact"
            | "includeModelInPrompt" => Page::Context,
            "retry" => Page::Retry,
            "memory" | "memories" | "hindsight" | "mnemopi" | "autolearn" | "sharpshooter" => {
                Page::Memory
            }
            "mcp" => Page::Mcp,
            _ => return None,
        })
    }
}

/// One node of the dotted-prefix tree: `compaction` holds `compaction.enabled`.
/// A node can be a setting and have children at once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    /// The last segment.
    pub name: String,
    /// The dotted path up to and including this node: a key when `is_setting`.
    pub path: String,
    pub is_setting: bool,
    pub children: Vec<Node>,
}

impl Node {
    /// Settings in this node and below.
    pub fn count(&self) -> usize {
        usize::from(self.is_setting) + self.children.iter().map(Node::count).sum::<usize>()
    }
}

/// Keys omp reads for its terminal UI: they change nothing in this app.
fn is_terminal_ui(key: &str) -> bool {
    let mut segments = key.split('.');
    let first = segments.next().unwrap_or_default();
    if matches!(first, "tui" | "theme") {
        return true;
    }
    key.split('.').any(|segment| {
        let lower = segment.to_ascii_lowercase();
        lower.contains("keybinding") || lower.contains("keymap") || lower.contains("hotkey")
    })
}

/// A key that holds a secret, by its last segment (`apiKey`, `token`, ...;
/// not `reserveTokens` or `redactSecrets`). omp only marks a credential
/// `redacted` once it is configured, so the name has to cover the unset ones.
fn names_a_credential(key: &str) -> bool {
    let last = key.rsplit('.').next().unwrap_or(key).to_ascii_lowercase();
    ["token", "apikey", "password", "credentials", "secret"]
        .iter()
        .any(|suffix| last.ends_with(suffix))
}

pub struct SettingsModel {
    entries: Vec<SettingEntry>,
    index: HashMap<String, usize>,
    enums: EnumTable,
    tree: Vec<Node>,
    overrides: HashMap<String, String>,
    changed: BTreeSet<String>,
    locked: BTreeSet<String>,
    warning: Option<String>,
}

impl SettingsModel {
    pub fn build(entries: Vec<SettingEntry>, enums: &EnumTable) -> Self {
        let index = entries
            .iter()
            .enumerate()
            .map(|(at, entry)| (entry.key.clone(), at))
            .collect();
        let tree = build_tree(entries.iter().map(|e| e.key.as_str()));
        SettingsModel {
            entries,
            index,
            enums: enums.clone(),
            tree,
            overrides: HashMap::new(),
            changed: BTreeSet::new(),
            locked: BTreeSet::new(),
            warning: None,
        }
    }

    pub fn entries(&self) -> &[SettingEntry] {
        &self.entries
    }

    pub fn entry(&self, key: &str) -> Option<&SettingEntry> {
        self.index.get(key).map(|at| &self.entries[*at])
    }

    /// The generic page's tree: every setting except the terminal-UI group.
    pub fn tree(&self) -> &[Node] {
        &self.tree
    }

    /// The widget that edits `key`. The choices of an enum are omp's members,
    /// except that `tools.approvalMode` is never offered `yolo`; the value a
    /// profile already has stays in its entry, whatever it is.
    pub fn widget_for(&self, key: &str) -> Widget {
        let Some(entry) = self.entry(key) else {
            return Widget::Text;
        };
        if entry.redacted || names_a_credential(key) {
            return Widget::Secret;
        }
        match entry.ty {
            SettingType::Boolean => Widget::Switch,
            SettingType::Number => Widget::Number,
            SettingType::String => Widget::Text,
            SettingType::Array | SettingType::Record => Widget::Json,
            SettingType::Enum => match self.enums.members(key) {
                Some(members) => Widget::Enum(
                    members
                        .iter()
                        .filter(|member| {
                            key != APPROVAL_MODE_KEY || *member != UNSAFE_APPROVAL_MODE
                        })
                        .cloned()
                        .collect(),
                ),
                None => Widget::Text,
            },
        }
    }

    /// What a field edits: a bare string for text and enums, JSON text for
    /// array and record, nothing for a secret or an unset key.
    pub fn editor_text(&self, key: &str) -> String {
        if self.widget_for(key) == Widget::Secret {
            return String::new();
        }
        match self.entry(key).and_then(|entry| entry.value.as_ref()) {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(text)) => text.clone(),
            Some(value @ (Value::Array(_) | Value::Object(_))) => {
                serde_json::to_string_pretty(value).unwrap_or_default()
            }
            Some(other) => other.to_string(),
        }
    }

    /// The settings of a curated page, in omp's order. Terminal-UI keys never.
    pub fn page_entries(&self, page: Page) -> Vec<&SettingEntry> {
        self.entries
            .iter()
            .filter(|e| Page::of(&e.key) == Some(page) && !is_terminal_ui(&e.key))
            .collect()
    }

    /// The settings at or below a dotted prefix (`compaction` holds
    /// `compaction.enabled`), without the terminal-UI group: what a tree node shows.
    pub fn entries_under(&self, prefix: &str) -> Vec<&SettingEntry> {
        let dotted = format!("{prefix}.");
        self.entries
            .iter()
            .filter(|e| e.key == prefix || e.key.starts_with(&dotted))
            .filter(|e| !is_terminal_ui(&e.key))
            .collect()
    }

    /// The "Terminal UI (no effect here)" group.
    pub fn terminal_ui_keys(&self) -> impl Iterator<Item = &SettingEntry> {
        self.entries.iter().filter(|e| is_terminal_ui(&e.key))
    }

    /// Settings whose key and description contain every word of `query`;
    /// nothing for a blank query.
    pub fn search(&self, query: &str) -> Vec<&SettingEntry> {
        let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        if words.is_empty() {
            return Vec::new();
        }
        self.entries
            .iter()
            .filter(|entry| {
                let key = entry.key.to_lowercase();
                let description = entry.description.to_lowercase();
                words
                    .iter()
                    .all(|word| key.contains(word) || description.contains(word))
            })
            .collect()
    }

    /// Records a write: live sessions loaded their settings at start, so they
    /// may need a restart (no key is classified as hot-reloaded).
    pub fn mark_changed(&mut self, key: &str) {
        self.changed.insert(key.to_owned());
    }

    pub fn needs_restart(&self) -> bool {
        !self.changed.is_empty()
    }

    pub fn changed_keys(&self) -> impl Iterator<Item = &str> {
        self.changed.iter().map(String::as_str)
    }

    /// The live sessions were restarted: they run on the current settings.
    pub fn sessions_restarted(&mut self) {
        self.changed.clear();
    }

    /// Takes omp's answer to a `set`. A credential comes back without a value
    /// (and stays without one); the layer that still supplies the effective
    /// value is kept for the key's note.
    pub fn apply_set(&mut self, key: &str, outcome: &SetOutcome) {
        let secret = self.widget_for(key) == Widget::Secret;
        if let Some(at) = self.index.get(key).copied() {
            let entry = &mut self.entries[at];
            match (&outcome.written, secret) {
                (_, true) => {
                    entry.value = None;
                    entry.redacted = true;
                }
                (Some(value), false) => {
                    entry.value = Some(value.clone());
                    entry.redacted = false;
                }
                // omp did not say what it wrote: what the page shows stays.
                (None, false) => {}
            }
        }
        match &outcome.overridden_by {
            Some(layer) => {
                self.overrides.insert(key.to_owned(), layer.clone());
            }
            None => {
                self.overrides.remove(key);
            }
        }
        self.mark_changed(key);
    }

    /// Takes the entry omp reports after a `reset`: what applies now, with no
    /// layer noted as overriding it.
    pub fn apply_reset(&mut self, entry: SettingEntry) {
        let key = entry.key.clone();
        self.overrides.remove(&key);
        match self.index.get(&key).copied() {
            Some(at) => {
                let old = &self.entries[at];
                // `reset` reports no description of its own.
                let description = if entry.description.is_empty() {
                    old.description.clone()
                } else {
                    entry.description.clone()
                };
                self.entries[at] = SettingEntry {
                    description,
                    ..entry
                };
            }
            None => {
                self.index.insert(key.clone(), self.entries.len());
                self.entries.push(entry);
            }
        }
        self.mark_changed(&key);
    }

    /// The source that still supplies the key's effective value after a write
    /// (an env var, `project`, `overlay`, `runtime`).
    pub fn overridden_by(&self, key: &str) -> Option<&str> {
        self.overrides.get(key).map(String::as_str)
    }

    /// The approval mode when it runs every tool without asking.
    pub fn unsafe_mode(&self) -> Option<&str> {
        let mode = self.entry(APPROVAL_MODE_KEY)?.value.as_ref()?.as_str()?;
        (mode == UNSAFE_APPROVAL_MODE).then_some(mode)
    }

    /// A profile rule that lets a tool or a command run without asking:
    /// `tools.approval` allow outside the read tier, or `bash.patterns`
    /// allow. Prompt and deny rules do not count. `yolo` stays
    /// [`SettingsModel::unsafe_mode`].
    pub fn unasked_rules(&self) -> Option<&'static str> {
        let tools = self
            .entry("tools.approval")
            .and_then(|entry| entry.value.as_ref());
        if !omp::unasked_tools_allowed(tools).is_empty() {
            return Some("tools.approval");
        }
        let patterns = self
            .entry("bash.patterns")
            .and_then(|entry| entry.value.as_ref());
        let mut found = Vec::new();
        omp::allowed_bash_patterns(patterns, &mut found);
        (!found.is_empty()).then_some("bash.patterns")
    }

    /// While the Teams bridge is on (it locks the approval mode), refuse a
    /// write the host would refuse at the next start. `Err` is `locked`, or
    /// the tools or patterns that would run without asking.
    pub fn check_write(&self, key: &str, text: &str) -> Result<(), String> {
        if !self.can_write(key) {
            return Err("locked".to_owned());
        }
        if !self.is_locked(APPROVAL_MODE_KEY) {
            return Ok(());
        }
        let Ok(value) = serde_json::from_str::<Value>(text) else {
            return Ok(());
        };
        if key == "tools.approval" {
            let tools = omp::unasked_tools_allowed(Some(&value));
            if !tools.is_empty() {
                return Err(tools.join(", "));
            }
        }
        if key == "bash.patterns" {
            let mut patterns = Vec::new();
            omp::allowed_bash_patterns(Some(&value), &mut patterns);
            if !patterns.is_empty() {
                return Err(patterns.join(", "));
            }
        }
        Ok(())
    }

    /// Keys another feature holds (the Teams bridge pins the approval mode):
    /// shown but not written.
    pub fn set_locked_keys(&mut self, keys: impl IntoIterator<Item = String>) {
        self.locked = keys.into_iter().collect();
    }

    pub fn locked_keys(&self) -> impl Iterator<Item = &str> {
        self.locked.iter().map(String::as_str)
    }

    pub fn is_locked(&self, key: &str) -> bool {
        self.locked.contains(key)
    }

    /// Every `set` and `reset` asks this first.
    pub fn can_write(&self, key: &str) -> bool {
        !self.is_locked(key)
    }

    /// omp's report of an invalid `config.yml`, for the page's banner.
    pub fn set_config_warning(&mut self, warning: Option<String>) {
        self.warning = warning;
    }

    pub fn config_warning(&self) -> Option<&str> {
        self.warning.as_deref()
    }
}

fn build_tree<'a>(keys: impl Iterator<Item = &'a str>) -> Vec<Node> {
    #[derive(Default)]
    struct Builder {
        is_setting: bool,
        children: BTreeMap<(String, String), Builder>,
    }
    fn finish(children: BTreeMap<(String, String), Builder>, prefix: &str) -> Vec<Node> {
        children
            .into_iter()
            .map(|((_, name), builder)| {
                let path = if prefix.is_empty() {
                    name.clone()
                } else {
                    format!("{prefix}.{name}")
                };
                let children = finish(builder.children, &path);
                Node {
                    name,
                    path,
                    is_setting: builder.is_setting,
                    children,
                }
            })
            .collect()
    }
    let mut root = Builder::default();
    for key in keys.filter(|key| !is_terminal_ui(key)) {
        let mut at = &mut root;
        for segment in key.split('.') {
            // Case-insensitive order, ties by the exact name.
            at = at
                .children
                .entry((segment.to_lowercase(), segment.to_owned()))
                .or_default();
        }
        at.is_setting = true;
    }
    finish(root.children, "")
}
