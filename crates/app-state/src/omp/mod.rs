//! GPUI-free view model of the omp panel: the transcript rows, the pending
//! approval cards and the session list. Views render these; nothing here
//! draws or does I/O.

mod approvals;
mod sessions;
mod settings_model;
mod transcript;

pub use approvals::ApprovalQueue;
pub use sessions::{GroupKind, SessionEntry, SessionGroup, SessionListModel};
pub use settings_model::{EnumTable, Node, Page, SettingsModel, Widget};
pub use transcript::{
    OUTPUT_CUT_MARKER, Row, TOOL_OUTPUT_LIMIT, TodoItem, TodoStatus, ToolStatus, TranscriptModel,
};
