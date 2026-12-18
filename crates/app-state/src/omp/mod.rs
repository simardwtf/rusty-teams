//! GPUI-free view model of the omp panel: the transcript rows, the pending
//! approval cards, the session list, the settings and the Teams bridge card.
//! Views render these; nothing here draws or does I/O.

mod approvals;
mod bridge_model;
mod providers_model;
mod session_actions;
mod sessions;
mod settings_model;
mod subagents;
mod transcript;

pub use approvals::ApprovalQueue;
pub use bridge_model::{BridgeChange, BridgeModel, BridgeNotice, BridgePhase, OpenSession};
pub use providers_model::{
    ConfigWrite, DISABLED_KEY, EngineRow, LOCAL_ENGINES, ListState, ProviderRow, ProvidersModel,
    ROLES, ROLES_KEY, RoleAssignments, pattern, providers_without_answer, string_list,
    thinking_index, thinking_level, thinking_steps,
};
pub use session_actions::{
    Outcome, Picker, PickerRow, SESSION_BUSY, SessionAction, SessionActions, branch_rows, outcome,
    tree_rows,
};
pub use sessions::{GroupKind, SessionEntry, SessionGroup, SessionListModel};
pub use settings_model::{EnumTable, Node, Page, SettingsModel, Widget};
pub use subagents::{
    MAX_SUBAGENTS, SubagentModel, SubagentRow, SubagentStatus, TAIL_LINES, TailLine,
};
pub use transcript::{
    OUTPUT_CUT_MARKER, Row, TOOL_OUTPUT_LIMIT, TodoItem, TodoStatus, ToolStatus, TranscriptModel,
};
