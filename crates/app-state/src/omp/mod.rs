//! GPUI-free view model of the omp panel: the transcript rows, the pending
//! approval cards and the session list. Views render these; nothing here
//! draws or does I/O.

mod approvals;
mod providers_model;
mod sessions;
mod settings_model;
mod transcript;

pub use approvals::ApprovalQueue;
pub use providers_model::{
    ConfigWrite, DISABLED_KEY, EngineRow, LOCAL_ENGINES, ProviderRow, ProvidersModel, ROLES,
    ROLES_KEY, RoleAssignments, pattern, string_list, thinking_index, thinking_level,
    thinking_steps,
};
pub use sessions::{GroupKind, SessionEntry, SessionGroup, SessionListModel};
pub use settings_model::{EnumTable, Node, Page, SettingsModel, Widget};
pub use transcript::{
    OUTPUT_CUT_MARKER, Row, TOOL_OUTPUT_LIMIT, TodoItem, TodoStatus, ToolStatus, TranscriptModel,
};
