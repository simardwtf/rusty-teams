pub mod binary;
pub mod bridge;
pub mod client;
pub mod config;
pub mod daemon;
pub mod enum_table;
pub mod event;
pub mod frame;
pub mod history;
pub mod host;
pub mod login;
pub mod models;
pub mod profile;
mod tree;

pub use binary::{BinaryError, MIN_OMP_VERSION, OmpBinary, Version, locate, locate_with_env};
pub use bridge::{
    APPROVAL_MODE_KEY, Bridge, BridgeError, McpEndpoint, RESTRICTED_FOLDERS_KEY, Restored,
    TEAMS_SERVER,
};
pub use client::{MAX_PROMPT_BYTES, RpcClient, RpcError, SpawnConfig, StreamingBehavior};
pub use config::{ConfigError, ConfigStore, SetOutcome, SettingEntry, SettingType, parse_list};
pub use daemon::{DaemonError, stop_daemon};
pub use event::{AskAnswer, Event, ExitInfo, NoModelCause, PromptStatus, UiAnswer, UiRequest};
pub use history::{SessionSummary, scan_sessions};
pub use host::{
    EndReason, HostError, HostEvent, HostLimits, LiveSession, ModelRef, OmpHost, SHUTDOWN_LIMIT,
    SessionHandle, allowed_bash_patterns, unasked_tools_allowed,
};
pub use login::{
    LoginError, LoginOptions, LogoutAccount, ProviderInfo, SecretString, SignInPage,
    known_providers, login_browser, login_oauth, login_with_key, logout, logout_accounts,
    providers,
};
pub use models::{
    API_TYPES, CustomProvider, ModelRow, model_picker, set_model, write_custom_provider,
};
pub use profile::{OMP_CONFIG_DIRNAME, ProfileDir, SAFE_APPROVAL_MODE};
