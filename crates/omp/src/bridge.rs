//! The Teams MCP bridge: gives the profile's omp the app's Teams MCP server
//! and holds omp's approval mode at asking while it does. Off by default.
//! Chat text is untrusted input and omp has shell tools, so with the bridge
//! on every Teams tool call asks first (omp declares MCP tools at the
//! `write` tier; `always-ask` prompts for `write` and `exec`). What the
//! tools may read and send stays the app's MCP policy (per-chat access,
//! review before send); the bridge only makes the tools available and never
//! puts chat text into a prompt.
//!
//! # Where a profile registers an MCP server (spike, real omp 19.8.0)
//!
//! - With `PI_CODING_AGENT_DIR=<profile>/agent` the profile's user-level MCP
//!   file is `<profile>/agent/mcp.json` (`mcp-config.md`). A `teams` http
//!   server written there with an `Authorization: Bearer` header connected;
//!   every request reached the stub server with that header, the token was
//!   in no request body or path, not in what omp sent the model, and in no
//!   file under the throwaway HOME and profile but this one.
//! - MCP tools are mounted as bash commands. A line of tool commands only is
//!   read tier; the MCP tool itself (write tier) asks under `always-ask`:
//!   `Allow tool: mcp__teams_ping`, with Approve, Approve for this session
//!   and Deny. The server's own instructions (the app's say chat text is
//!   untrusted) reach the model's system prompt.
//! - Other sources add servers too. The session folder's `.omp/mcp.json`
//!   comes before the profile's file, so a project `teams` replaces ours
//!   there (seen); `.claude/`, `.codex/`, OpenCode, plugins and root
//!   `mcp.json` rank below the profile and cannot. The profile's
//!   `disabledServers` hides a name from every source (seen with a project
//!   `teams`); `mcp.enableProjectConfig: false` drops every project source
//!   (seen); `mcp.allowedServers` / `--only-mcp` match after discovery, so a
//!   higher-ranked server of the same name still wins.
//! - A project `.omp/config.yml` with `tools.approvalMode: write` beats the
//!   profile's `always-ask`: the Teams tool then ran without asking (seen).
//!   `--approval-mode always-ask` on the command line beats it (runtime >
//!   overlays > project > profile): the call asked again.
//! - A live RPC child keeps the MCP servers it found at start: a registration
//!   written 0, 300 or 1000 ms after `ready` never reached it, and one removed
//!   while it ran (even with `disabledServers`) still served its calls.
//! - The read tier (19.8.1): under `always-ask` a `read` of the profile's
//!   `mcp.json` ran with no prompt. With the profile's folders in
//!   `tools.restrictedFolders` the same read asked (`Allow tool: read`,
//!   `Reason: Restricted folder`), also under a `tools.approval` rule
//!   `read: allow`, and the token did not reach the model. `omp config set`
//!   takes the list as JSON. A project's `tools.restrictedFolders` replaces
//!   the profile's list (`omp config get` in the project showed only the
//!   project's entries).
//! - `bash.patterns` (19.8.1): with a project rule `{match: "cat *",
//!   approval: allow}`, `cat <profile>/agent/mcp.json` ran with no prompt
//!   under `--approval-mode always-ask` and the token reached the model: a
//!   command is matched to a restricted folder by the directory it runs in,
//!   not by what it reads. The host starts no pinned session where such a
//!   rule applies (`HostError::BashPatternsAllowed`).
//! - `omp config get` takes about 130 ms once warm.
//!
//! # What the bridge does with that
//!
//! - On: `mcpServers.teams` (http, the app's loopback URL, the bearer header)
//!   in the profile's `mcp.json`: mode 0600 in a 0700 folder, written to a
//!   new temp file and renamed into place. A symlink there is refused: it
//!   is neither followed nor replaced (the user's file behind it stays
//!   theirs), and an unchanged file is not rewritten. `tools.approvalMode`
//!   is set to the asking mode through
//!   `ConfigStore`, held (the settings page shows it locked) and set again
//!   when something changes it ([`Bridge::reassert`]). The host also starts
//!   every child with `--approval-mode` ([`Bridge::pinned_approval_mode`],
//!   `OmpHost::repin`), so no project config or overlay lifts it.
//! - On, the read tier: under the asking mode omp still reads files and
//!   fetches public web pages without asking, so an injected instruction
//!   could read the token out of `mcp.json`. `tools.restrictedFolders` gets
//!   the profile's root and agent folder added (the user's own entries
//!   stay) and is held like the mode: omp then asks before every read,
//!   search, edit or command there, whatever the mode or a remembered
//!   grant. Nothing on a session's command line stands in for this setting,
//!   so an overriding layer fails the enable
//!   ([`BridgeError::FoldersOverridden`]), and since a project's list
//!   replaces the profile's, the host starts no session where the folder's
//!   config drops them (`HostError::ProfileUnprotected`). Other files the
//!   user can read stay readable without asking: the card's warning says so.
//! - Off: no `teams` server, and `teams` in the profile's `disabledServers`,
//!   so no other source gives a session Teams access while the bridge is off
//!   (an Answer run's scratch `.omp/mcp.json` holds the same token).
//! - Not set: `mcp.allowedServers` (it would hide the user's own servers and
//!   does not stop shadowing) and `mcp.enableProjectConfig` (it would drop
//!   every project MCP server; project config is read as omp reads it). A
//!   project `teams` that shadows ours gets neither the token nor Teams data
//!   (our server is not loaded there), and each call to it still asks.
//! - Sessions find MCP servers when they start, so turning the bridge on or
//!   off takes effect for children started afterwards: the app restarts the
//!   open ones (on: those without the Teams tools, off: those with them).
//!
//! # Order, crashes and the next start
//!
//! The state (`<profile>/teams-bridge.json`, no secret in it) is written
//! before each change. On: state, then the asking mode, then the restricted
//! folders, then the registration. Off: state (with the mode and the folder
//! list to give back), then the registration goes, then the mode comes
//! back, then the bridge's folders leave the list, then the state says off. A
//! crash in between leaves no registration without the asking mode, and
//! [`Bridge::sweep`] (at start, before any child) plus [`Bridge::resume`]
//! finish what was left. A `yolo` mode is never given back: the asking mode
//! stays and [`Restored::KeptAsking`] says so.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use zeroize::{Zeroize, Zeroizing};

use crate::config::{ConfigError, ConfigStore, SettingEntry};
use crate::login::SecretString;
use crate::profile::{ProfileDir, SAFE_APPROVAL_MODE};

/// The server's name in the profile's MCP config, as the app's MCP
/// installer and the Agents section name it.
pub const TEAMS_SERVER: &str = "teams";
/// The setting the bridge holds while it is on.
pub const APPROVAL_MODE_KEY: &str = "tools.approvalMode";
/// The folders omp asks before touching, whatever the mode: held with the
/// profile's own folders in it while the bridge is on.
pub const RESTRICTED_FOLDERS_KEY: &str = "tools.restrictedFolders";
/// The settings the bridge holds while it is on.
const HELD_KEYS: [&str; 2] = [APPROVAL_MODE_KEY, RESTRICTED_FOLDERS_KEY];
const UNSAFE_APPROVAL_MODE: &str = "yolo";
const MCP_FILE: &str = "mcp.json";
const STATE_FILE: &str = "teams-bridge.json";
/// Larger config files are not read.
const MAX_FILE_BYTES: u64 = 1 << 20;

/// The app's MCP server: its URL and bearer token. The token is never
/// printed and its memory is cleared on drop.
pub struct McpEndpoint {
    url: String,
    token: SecretString,
}

impl McpEndpoint {
    pub fn new(url: impl Into<String>, token: String) -> Self {
        Self {
            url: url.into(),
            token: SecretString::new(token),
        }
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    /// An `http(s)` URL of this computer (127.0.0.1, `localhost`, `[::1]`):
    /// the only kind the bridge sends the token to.
    pub fn is_local(&self) -> bool {
        let Some(rest) = self
            .url
            .strip_prefix("http://")
            .or_else(|| self.url.strip_prefix("https://"))
        else {
            return false;
        };
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let (host, port) = match authority.strip_prefix('[') {
            Some(v6) => match v6.split_once(']') {
                Some((host, port)) => (host, port),
                None => return false,
            },
            None => match authority.find(':') {
                Some(at) => authority.split_at(at),
                None => (authority, ""),
            },
        };
        let port_ok = port.is_empty()
            || port
                .strip_prefix(':')
                .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
        port_ok
            && matches!(
                host.to_ascii_lowercase().as_str(),
                "127.0.0.1" | "localhost" | "::1"
            )
    }
}

impl fmt::Debug for McpEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpEndpoint")
            .field("url", &self.url)
            .field("token", &format_args!("<redacted>"))
            .finish()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    #[error("the Teams MCP server must be on this computer (a loopback address)")]
    NotLocal,
    /// The profile's `mcp.json` could not be read or written. Says what and
    /// why, never what the file holds.
    #[error("could not update the profile's MCP config: {0}")]
    Registration(String),
    #[error("could not save the Teams bridge's state: {0}")]
    State(String),
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// Another layer (an overlay) still supplies the approval mode `omp
    /// config` reports; sessions get the asking mode on their command line.
    #[error("omp's approval mode is also set by {0}")]
    Overridden(String),
    /// Another layer supplies `tools.restrictedFolders`: omp would read the
    /// profile (the token) without asking, and nothing on a session's
    /// command line makes up for it.
    #[error(
        "tools.restrictedFolders is also set by {0}, so omp's profile folder would not be protected"
    )]
    FoldersOverridden(String),
    /// The profile's `tools.approval` would let these tools run without asking.
    /// Measured on omp 19.8.2 and 19.7.1: a running pinned child honours a
    /// `tools.approval` allow rule written while it runs, within a few seconds.
    #[error("the Teams bridge is on and tools.approval would run {0} without asking")]
    UnaskedTools(String),
    /// The profile's `bash.patterns` would let these commands run without asking.
    /// Measured the same way: a `touch *` allow rule took effect in the running child.
    #[error("the Teams bridge is on and bash.patterns would run {0} without asking")]
    BashPatterns(String),
}

/// What turning the bridge off gave back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Restored {
    /// The approval mode from before the bridge.
    Previous(String),
    /// The mode before was `yolo` (or is not known, or omp refused it): the
    /// asking mode stays.
    KeptAsking { was: Option<String> },
    /// The bridge was off already.
    Nothing,
}

/// What `teams-bridge.json` holds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
enum Persisted {
    #[default]
    Off,
    /// `previous`: the approval mode to give back (`None`: not known).
    /// `folders`: `tools.restrictedFolders` from before the bridge (`None`:
    /// not known; the bridge's own entries still leave the list).
    On {
        previous: Option<String>,
        #[serde(default)]
        folders: Option<Vec<String>>,
    },
    /// Turning off, the mode and the folders not given back yet.
    Restoring {
        previous: Option<String>,
        #[serde(default)]
        folders: Option<Vec<String>>,
    },
}

/// A state file that cannot be read: turning off, nothing known to give back.
const UNKNOWN_STATE: Persisted = Persisted::Restoring {
    previous: None,
    folders: None,
};

#[derive(Debug)]
struct Inner {
    state: Persisted,
    /// A `teams` server may be in the profile's `mcp.json` (or a symlink
    /// stands there): children must start in the asking mode.
    registered: bool,
}

pub struct Bridge {
    profile: ProfileDir,
    inner: Mutex<Inner>,
    /// One change at a time: enable, disable, reassert.
    op: tokio::sync::Mutex<()>,
}

impl fmt::Debug for Bridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = self.inner();
        f.debug_struct("Bridge")
            .field("profile", &self.profile)
            .field("state", &inner.state)
            .field("registered", &inner.registered)
            .finish()
    }
}

impl Bridge {
    /// Reads the bridge's state for `profile`. A state file that cannot be
    /// read counts as turning off with nothing known to give back, so the
    /// mode stays asking. Run [`Bridge::sweep`] before any child starts.
    pub fn new(profile: ProfileDir) -> Self {
        let state = match read_existing(&profile.root().join(STATE_FILE)) {
            Ok(Existing::Missing) => Persisted::Off,
            Ok(Existing::File(bytes)) => serde_json::from_slice(&bytes).unwrap_or(UNKNOWN_STATE),
            _ => UNKNOWN_STATE,
        };
        let registered = registration_present(&profile.agent_dir().join(MCP_FILE));
        Self {
            profile,
            inner: Mutex::new(Inner { state, registered }),
            op: tokio::sync::Mutex::new(()),
        }
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn state(&self) -> Persisted {
        self.inner().state.clone()
    }

    /// The bridge is on (or was asked to be: a failed enable keeps it on).
    pub fn is_enabled(&self) -> bool {
        matches!(self.inner().state, Persisted::On { .. })
    }

    /// The turn-off did not finish (the registration, the mode or the
    /// folders could not be given back): the Teams server may still be
    /// registered. [`Bridge::disable`] finishes it.
    pub fn is_turning_off(&self) -> bool {
        matches!(self.inner().state, Persisted::Restoring { .. })
    }

    /// A setting the bridge holds: the approval mode and the restricted
    /// folders, while it is on or their old values have not been given back.
    pub fn is_locked(&self, key: &str) -> bool {
        HELD_KEYS.contains(&key) && self.inner().state != Persisted::Off
    }

    pub fn locked_keys(&self) -> Vec<String> {
        if self.inner().state == Persisted::Off {
            Vec::new()
        } else {
            HELD_KEYS.iter().map(|key| (*key).to_owned()).collect()
        }
    }

    /// The approval mode every omp child of the profile must start with:
    /// the asking mode while the bridge is on or a registration may remain.
    pub fn pinned_approval_mode(&self) -> Option<&'static str> {
        let inner = self.inner();
        (matches!(inner.state, Persisted::On { .. }) || inner.registered)
            .then_some(SAFE_APPROVAL_MODE)
    }

    /// A `teams` server may be in the profile's `mcp.json`. False while the
    /// bridge is on means the registration was taken away (the profile's
    /// folders could not be held): [`Bridge::enable`] writes it again.
    pub fn is_registered(&self) -> bool {
        self.inner().registered
    }

    /// The profile's MCP config file.
    pub fn registration_path(&self) -> PathBuf {
        self.profile.agent_dir().join(MCP_FILE)
    }

    /// The start-of-app cleanup, before any omp child of the profile starts:
    /// removes temp files a crash left (they can hold the token), and unless
    /// the bridge is on, removes a `teams` registration and denies the name.
    /// Does nothing while a change runs.
    pub fn sweep(&self) -> Result<(), BridgeError> {
        let Ok(_op) = self.op.try_lock() else {
            return Ok(());
        };
        for dir in [self.profile.agent_dir(), self.profile.root().to_path_buf()] {
            remove_temp_files(&dir);
        }
        if !matches!(self.state(), Persisted::On { .. }) {
            self.register(None)?;
        }
        Ok(())
    }

    /// Turns the bridge on, or rewrites its registration (a new token, a new
    /// port): remembers the current approval mode and restricted folders (on
    /// the first call only), sets the asking mode, restricts the profile's
    /// own folders, then registers `endpoint`.
    pub async fn enable(
        &self,
        endpoint: McpEndpoint,
        store: &ConfigStore,
    ) -> Result<(), BridgeError> {
        if !endpoint.is_local() {
            return Err(BridgeError::NotLocal);
        }
        let _op = self.op.lock().await;
        let state = self.state();
        let previous = match &state {
            Persisted::On { previous, .. } | Persisted::Restoring { previous, .. } => {
                previous.clone()
            }
            Persisted::Off => mode_of(&store.get(APPROVAL_MODE_KEY).await?),
        };
        let listed = folders_of(&store.get(RESTRICTED_FOLDERS_KEY).await?);
        let folders = match state {
            Persisted::On { folders, .. } | Persisted::Restoring { folders, .. } => folders,
            Persisted::Off => Some(listed.clone()),
        };
        self.persist(Persisted::On { previous, folders })?;
        // Sessions get the asking mode on their command line as well, so an
        // overriding layer reported here changes nothing for them.
        store.set(APPROVAL_MODE_KEY, SAFE_APPROVAL_MODE).await?;
        // Before the token is written: omp must ask before reading it. Not
        // held: no token stays on disk (an earlier registration goes too).
        if let Err(error) = self.hold_folders(store, listed).await {
            let _ = self.register(None);
            return Err(error);
        }
        self.register(Some(&endpoint))
    }

    /// Turns the bridge off: the registration goes first, then the approval
    /// mode from before comes back (the asking mode instead of `yolo`), then
    /// the bridge's own folders leave `tools.restrictedFolders`.
    pub async fn disable(&self, store: &ConfigStore) -> Result<Restored, BridgeError> {
        let _op = self.op.lock().await;
        let (previous, folders) = match self.state() {
            Persisted::Off => {
                if self.inner().registered {
                    self.register(None)?;
                }
                return Ok(Restored::Nothing);
            }
            Persisted::On { previous, folders } | Persisted::Restoring { previous, folders } => {
                (previous, folders)
            }
        };
        self.persist(Persisted::Restoring {
            previous: previous.clone(),
            folders: folders.clone(),
        })?;
        self.register(None)?;
        let restored = restore(store, previous).await?;
        self.release_folders(store, folders).await?;
        self.persist(Persisted::Off)?;
        Ok(restored)
    }

    /// While on: reads the approval mode and the restricted folders back and
    /// sets them again if something changed them (another `omp config set`,
    /// a hand edit). Whether it had to.
    pub async fn reassert(&self, store: &ConfigStore) -> Result<bool, BridgeError> {
        let _op = self.op.lock().await;
        if !matches!(self.state(), Persisted::On { .. }) {
            return Ok(false);
        }
        let mut changed = false;
        let mut layer = None;
        if mode_of(&store.get(APPROVAL_MODE_KEY).await?).as_deref() != Some(SAFE_APPROVAL_MODE) {
            layer = store
                .set(APPROVAL_MODE_KEY, SAFE_APPROVAL_MODE)
                .await?
                .overridden_by;
            changed = true;
        }
        let listed = folders_of(&store.get(RESTRICTED_FOLDERS_KEY).await?);
        match self.hold_folders(store, listed).await {
            Ok(held) => changed |= held,
            // The profile is not protected: the token leaves the disk. The
            // next [`Bridge::enable`] registers it again.
            Err(error) => {
                let _ = self.register(None);
                return Err(error);
            }
        }
        // A rule written while a session runs takes effect without a restart
        // (measured). The app stops the pinned sessions when this fails.
        self.refuse_unasked(store).await?;
        match layer {
            Some(layer) => Err(BridgeError::Overridden(layer)),
            None => Ok(changed),
        }
    }

    /// The profile's own allow rules, as `omp config get` reports them from
    /// the profile root. The host's start checks use the same detectors.
    async fn refuse_unasked(&self, store: &ConfigStore) -> Result<(), BridgeError> {
        let policy = store.get("tools.approval").await?;
        let tools = crate::unasked_tools_allowed(policy.value.as_ref());
        if !tools.is_empty() {
            return Err(BridgeError::UnaskedTools(tools.join(", ")));
        }
        let patterns_entry = store.get("bash.patterns").await?;
        let mut patterns = Vec::new();
        crate::allowed_bash_patterns(patterns_entry.value.as_ref(), &mut patterns);
        if !patterns.is_empty() {
            return Err(BridgeError::BashPatterns(patterns.join(", ")));
        }
        Ok(())
    }

    /// After [`Bridge::sweep`] at start: gives back a mode a crash left
    /// unrestored (what it restored), or holds the asking mode when on.
    pub async fn resume(&self, store: &ConfigStore) -> Result<Option<Restored>, BridgeError> {
        match self.state() {
            Persisted::Restoring { .. } => self.disable(store).await.map(Some),
            Persisted::On { .. } => self.reassert(store).await.map(|_| None),
            Persisted::Off => Ok(None),
        }
    }

    /// Adds the profile's own folders to `listed` (omp's
    /// `tools.restrictedFolders` as it stands) when one is missing. Whether
    /// it had to.
    async fn hold_folders(
        &self,
        store: &ConfigStore,
        mut listed: Vec<String>,
    ) -> Result<bool, BridgeError> {
        let ours = protected_folders(&self.profile)
            .map_err(|e| BridgeError::Registration(format!("the profile folder: {e}")))?;
        let missing: Vec<String> = ours.into_iter().filter(|f| !listed.contains(f)).collect();
        if missing.is_empty() {
            return Ok(false);
        }
        listed.extend(missing);
        let outcome = store
            .set(RESTRICTED_FOLDERS_KEY, &folders_json(&listed))
            .await?;
        match outcome.overridden_by {
            Some(layer) => Err(BridgeError::FoldersOverridden(layer)),
            None => Ok(true),
        }
    }

    /// Takes the profile's own folders back out of `tools.restrictedFolders`,
    /// except those `before` (the list from before the bridge) had. Not
    /// known (`None`): they all go; they are the app's own folders.
    async fn release_folders(
        &self,
        store: &ConfigStore,
        before: Option<Vec<String>>,
    ) -> Result<(), BridgeError> {
        let before = before.unwrap_or_default();
        // A profile folder that is gone has nothing left to protect.
        let ours = protected_folders(&self.profile).unwrap_or_default();
        let listed = folders_of(&store.get(RESTRICTED_FOLDERS_KEY).await?);
        let kept: Vec<String> = listed
            .iter()
            .filter(|f| !ours.contains(f) || before.contains(f))
            .cloned()
            .collect();
        if kept != listed {
            store
                .set(RESTRICTED_FOLDERS_KEY, &folders_json(&kept))
                .await?;
        }
        Ok(())
    }

    fn persist(&self, state: Persisted) -> Result<(), BridgeError> {
        let root = self.profile.root();
        let text = serde_json::to_vec(&state).map_err(|e| BridgeError::State(e.to_string()))?;
        create_private_dir(root)
            .and_then(|()| write_atomic(&root.join(STATE_FILE), &text))
            .map_err(|e| BridgeError::State(e.to_string()))?;
        self.inner().state = state;
        Ok(())
    }

    /// Registers `endpoint` as the `teams` server, or (`None`) removes it and
    /// denies the name. Everything else in the file stays.
    fn register(&self, endpoint: Option<&McpEndpoint>) -> Result<(), BridgeError> {
        let result = update_registration(&self.profile.agent_dir(), endpoint);
        // Unknown after a failure: assume the worst.
        self.inner().registered = endpoint.is_some() || result.is_err();
        result
    }
}

/// The value of a `get` as a mode name.
fn mode_of(entry: &SettingEntry) -> Option<String> {
    entry.value.as_ref()?.as_str().map(str::to_owned)
}

/// The folders omp must ask before touching while the bridge is on: the
/// profile's root (sessions, the bridge's state) and its agent folder
/// (`mcp.json` holds the token). Each as omp may meet it: resolved, and as
/// written when a symlink on the way makes that a different path.
pub fn protected_folders(profile: &ProfileDir) -> io::Result<Vec<String>> {
    let mut folders = Vec::with_capacity(2);
    for dir in [profile.root().to_path_buf(), profile.agent_dir()] {
        for path in [fs::canonicalize(&dir)?, std::path::absolute(&dir)?] {
            let folder = path
                .into_os_string()
                .into_string()
                .map_err(|_| io::Error::other("the profile path is not valid UTF-8"))?;
            if !folders.contains(&folder) {
                folders.push(folder);
            }
        }
    }
    Ok(folders)
}

/// The value of a `get` of [`RESTRICTED_FOLDERS_KEY`]; nothing when unset.
fn folders_of(entry: &SettingEntry) -> Vec<String> {
    entry
        .value
        .as_ref()
        .and_then(Value::as_array)
        .map(|folders| {
            folders
                .iter()
                .filter_map(|f| f.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// `folders` as omp's `config set` reads an array: a JSON list.
fn folders_json(folders: &[String]) -> String {
    serde_json::to_string(folders).unwrap_or_else(|_| "[]".to_owned())
}

async fn restore(store: &ConfigStore, previous: Option<String>) -> Result<Restored, BridgeError> {
    if let Some(mode) = previous.as_deref().filter(|m| *m != UNSAFE_APPROVAL_MODE) {
        match store.set(APPROVAL_MODE_KEY, mode).await {
            Ok(_) => return Ok(Restored::Previous(mode.to_owned())),
            // A mode this omp no longer knows: keep asking.
            Err(ConfigError::Rejected { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
    store.set(APPROVAL_MODE_KEY, SAFE_APPROVAL_MODE).await?;
    Ok(Restored::KeptAsking { was: previous })
}

fn server_entry(endpoint: &McpEndpoint) -> Value {
    json!({
        "type": "http",
        "url": endpoint.url,
        "headers": {"Authorization": format!("Bearer {}", endpoint.token.expose())},
    })
}

fn update_registration(agent: &Path, endpoint: Option<&McpEndpoint>) -> Result<(), BridgeError> {
    let error = |what: &str, e: io::Error| BridgeError::Registration(format!("{what}: {e}"));
    create_private_dir(agent).map_err(|e| error("the profile folder", e))?;
    let path = agent.join(MCP_FILE);
    let mut doc = match read_existing(&path).map_err(|e| error("reading mcp.json", e))? {
        Existing::Missing => Map::new(),
        // omp would follow the link. The bridge neither follows it (the
        // target is not its file) nor replaces it (the user's servers
        // behind it would be gone from the profile).
        Existing::Symlink => {
            return Err(BridgeError::Registration(
                "mcp.json is a symbolic link; make it a regular file".to_owned(),
            ));
        }
        Existing::Folder => {
            return Err(BridgeError::Registration("mcp.json is a folder".to_owned()));
        }
        Existing::File(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(map)) => map,
            // omp ignores a file it cannot parse; keep it for the user.
            _ => {
                set_aside(&path).map_err(|e| error("moving an invalid mcp.json aside", e))?;
                Map::new()
            }
        },
    };
    // What the file says now: an unchanged file is left alone.
    let before = Zeroizing::new(serde_json::to_vec_pretty(&doc).unwrap_or_default());
    match (doc.get_mut("mcpServers"), endpoint) {
        (Some(Value::Object(servers)), _) => {
            if let Some(mut old) = servers.remove(TEAMS_SERVER) {
                clear_secrets(&mut old);
            }
            match endpoint {
                Some(endpoint) => {
                    servers.insert(TEAMS_SERVER.to_owned(), server_entry(endpoint));
                }
                None if servers.is_empty() => {
                    doc.remove("mcpServers");
                }
                None => {}
            }
        }
        // Not ours to fix; it cannot hold a `teams` server either.
        (Some(_), Some(_)) => {
            return Err(BridgeError::Registration(
                "mcpServers in mcp.json is not an object".to_owned(),
            ));
        }
        (Some(_), None) => {}
        (None, Some(endpoint)) => {
            let servers = Map::from_iter([(TEAMS_SERVER.to_owned(), server_entry(endpoint))]);
            doc.insert("mcpServers".to_owned(), Value::Object(servers));
        }
        (None, None) => {}
    }
    let mut denied: Vec<Value> = match doc.get("disabledServers") {
        Some(Value::Array(names)) => names
            .iter()
            .filter(|name| name.is_string() && name.as_str() != Some(TEAMS_SERVER))
            .cloned()
            .collect(),
        _ => Vec::new(),
    };
    if endpoint.is_none() {
        denied.push(Value::String(TEAMS_SERVER.to_owned()));
    }
    if denied.is_empty() {
        doc.remove("disabledServers");
    } else {
        doc.insert("disabledServers".to_owned(), Value::Array(denied));
    }
    let text = Zeroizing::new(serde_json::to_vec_pretty(&doc).unwrap_or_default());
    if let Some(teams) = doc
        .get_mut("mcpServers")
        .and_then(|servers| servers.get_mut(TEAMS_SERVER))
    {
        clear_secrets(teams);
    }
    // Nothing to change: no rewrite (at every start, say).
    if *text == *before && is_private(&path) {
        return Ok(());
    }
    write_atomic(&path, &text).map_err(|e| error("writing mcp.json", e))
}

/// Clears the header values of a server entry before it is dropped.
fn clear_secrets(server: &mut Value) {
    if let Some(Value::Object(headers)) = server.get_mut("headers") {
        for value in headers.values_mut() {
            if let Value::String(text) = value {
                text.zeroize();
            }
        }
    }
}

/// Only the owner can read `path` (always so where there are no Unix modes).
fn is_private(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::symlink_metadata(path).is_ok_and(|meta| meta.permissions().mode() & 0o077 == 0)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        true
    }
}

/// Whether a `teams` server may be in `path`: a symlink counts (omp would
/// follow it), an unreadable file too.
fn registration_present(path: &Path) -> bool {
    match read_existing(path) {
        Ok(Existing::Missing | Existing::Folder) => false,
        Ok(Existing::Symlink) | Err(_) => true,
        Ok(Existing::File(bytes)) => has_teams_server(&bytes),
    }
}

/// Whether `bytes` (an `mcp.json`) registers a `teams` server.
fn has_teams_server(bytes: &[u8]) -> bool {
    let Ok(mut doc) = serde_json::from_slice::<Value>(bytes) else {
        return false;
    };
    let server = doc
        .get_mut("mcpServers")
        .and_then(|servers| servers.get_mut(TEAMS_SERVER));
    server.map(clear_secrets).is_some()
}

/// Whether the profile's `mcp.json` is a regular file that registers a
/// `teams` server: the bridge's token may be on disk. A symlink there is not
/// the bridge's (it never writes through one), and a file that cannot be
/// read holds nothing omp could read either.
pub fn registration_on_disk(profile: &ProfileDir) -> bool {
    let path = profile.agent_dir().join(MCP_FILE);
    matches!(read_existing(&path), Ok(Existing::File(bytes)) if has_teams_server(&bytes))
}

enum Existing {
    Missing,
    Symlink,
    Folder,
    File(Zeroizing<Vec<u8>>),
}

/// Reads `path` without following a symlink, at most [`MAX_FILE_BYTES`].
fn read_existing(path: &Path) -> io::Result<Existing> {
    let meta = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Existing::Missing),
        other => other?,
    };
    if meta.file_type().is_symlink() {
        return Ok(Existing::Symlink);
    }
    if meta.is_dir() {
        return Ok(Existing::Folder);
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A symlink swapped in since the check fails here (ELOOP).
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    let mut bytes = Zeroizing::new(Vec::with_capacity(
        meta.len().min(MAX_FILE_BYTES) as usize + 1,
    ));
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(io::Error::other("the file is larger than 1 MiB"));
    }
    Ok(Existing::File(bytes))
}

/// Creates `dir` (and its parents, 0700) when missing, and takes the
/// group's and others' rights off it (Unix). The owner's are left as they are.
fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(dir)?.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            fs::set_permissions(dir, fs::Permissions::from_mode(mode & 0o700))?;
        }
    }
    Ok(())
}

/// Replaces `path` with `content`: a new 0600 temp file beside it (O_EXCL,
/// so never through a symlink), synced, then renamed over the old entry,
/// which replaces a symlink rather than following it.
fn write_atomic(path: &Path, content: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let temp = dir.join(format!(".{name}.{}.{nanos}.tmp", std::process::id()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp)?;
    let written = file
        .write_all(content)
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&temp, path));
    drop(file);
    if let Err(e) = written {
        let _ = fs::remove_file(&temp);
        return Err(e);
    }
    // The rename itself survives a crash once the folder is synced.
    #[cfg(unix)]
    if let Ok(folder) = fs::File::open(dir) {
        let _ = folder.sync_all();
    }
    Ok(())
}

/// Removes `.mcp.json.*.tmp` and `.teams-bridge.json.*.tmp` left in `dir`.
fn remove_temp_files(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let ours = [MCP_FILE, STATE_FILE]
            .iter()
            .any(|file| name.starts_with(&format!(".{file}.")));
        if ours && name.ends_with(".tmp") {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Renames an `mcp.json` omp cannot use to `mcp.json.invalid-<seconds>`.
fn set_aside(path: &Path) -> io::Result<()> {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut aside = path.with_file_name(format!("{MCP_FILE}.invalid-{seconds}"));
    let mut n = 1;
    while fs::symlink_metadata(&aside).is_ok() {
        aside = path.with_file_name(format!("{MCP_FILE}.invalid-{seconds}-{n}"));
        n += 1;
    }
    fs::rename(path, aside)
}
