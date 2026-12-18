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
//! - `omp config get` takes about 130 ms once warm.
//!
//! # What the bridge does with that
//!
//! - On: `mcpServers.teams` (http, the app's loopback URL, the bearer header)
//!   in the profile's `mcp.json`: mode 0600 in a 0700 folder, written to a
//!   new temp file and renamed into place, so a symlink there is replaced,
//!   never followed. `tools.approvalMode` is set to the asking mode through
//!   `ConfigStore`, held (the settings page shows it locked) and set again
//!   when something changes it ([`Bridge::reassert`]). The host also starts
//!   every child with `--approval-mode` ([`Bridge::pinned_approval_mode`],
//!   `OmpHost::repin`), so no project config or overlay lifts it.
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
//! before each change. On: state, then the asking mode, then the
//! registration. Off: state (with the mode to give back), then the
//! registration goes, then the mode comes back, then the state says off. A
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
    On { previous: Option<String> },
    /// Turning off, the mode not given back yet.
    Restoring { previous: Option<String> },
}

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
            Ok(Existing::File(bytes)) => {
                serde_json::from_slice(&bytes).unwrap_or(Persisted::Restoring { previous: None })
            }
            _ => Persisted::Restoring { previous: None },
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

    /// A setting the bridge holds: the approval mode, while it is on or its
    /// old value has not been given back yet.
    pub fn is_locked(&self, key: &str) -> bool {
        key == APPROVAL_MODE_KEY && self.inner().state != Persisted::Off
    }

    pub fn locked_keys(&self) -> Vec<String> {
        if self.inner().state == Persisted::Off {
            Vec::new()
        } else {
            vec![APPROVAL_MODE_KEY.to_owned()]
        }
    }

    /// The approval mode every omp child of the profile must start with:
    /// the asking mode while the bridge is on or a registration may remain.
    pub fn pinned_approval_mode(&self) -> Option<&'static str> {
        let inner = self.inner();
        (matches!(inner.state, Persisted::On { .. }) || inner.registered)
            .then_some(SAFE_APPROVAL_MODE)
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
    /// port): remembers the current approval mode (on the first call only),
    /// sets the asking mode, then registers `endpoint`.
    pub async fn enable(
        &self,
        endpoint: McpEndpoint,
        store: &ConfigStore,
    ) -> Result<(), BridgeError> {
        if !endpoint.is_local() {
            return Err(BridgeError::NotLocal);
        }
        let _op = self.op.lock().await;
        let previous = match self.state() {
            Persisted::On { previous } | Persisted::Restoring { previous } => previous,
            Persisted::Off => mode_of(&store.get(APPROVAL_MODE_KEY).await?),
        };
        self.persist(Persisted::On { previous })?;
        // Sessions get the asking mode on their command line as well, so an
        // overriding layer reported here changes nothing for them.
        store.set(APPROVAL_MODE_KEY, SAFE_APPROVAL_MODE).await?;
        self.register(Some(&endpoint))
    }

    /// Turns the bridge off: the registration goes first, then the approval
    /// mode from before comes back (the asking mode instead of `yolo`).
    pub async fn disable(&self, store: &ConfigStore) -> Result<Restored, BridgeError> {
        let _op = self.op.lock().await;
        let previous = match self.state() {
            Persisted::Off => {
                if self.inner().registered {
                    self.register(None)?;
                }
                return Ok(Restored::Nothing);
            }
            Persisted::On { previous } | Persisted::Restoring { previous } => previous,
        };
        self.persist(Persisted::Restoring {
            previous: previous.clone(),
        })?;
        self.register(None)?;
        let restored = restore(store, previous).await?;
        self.persist(Persisted::Off)?;
        Ok(restored)
    }

    /// While on: reads the approval mode back and sets the asking mode again
    /// if something changed it (another `omp config set`, a hand edit).
    /// Whether it had to.
    pub async fn reassert(&self, store: &ConfigStore) -> Result<bool, BridgeError> {
        let _op = self.op.lock().await;
        if !matches!(self.state(), Persisted::On { .. }) {
            return Ok(false);
        }
        if mode_of(&store.get(APPROVAL_MODE_KEY).await?).as_deref() == Some(SAFE_APPROVAL_MODE) {
            return Ok(false);
        }
        let outcome = store.set(APPROVAL_MODE_KEY, SAFE_APPROVAL_MODE).await?;
        match outcome.overridden_by {
            Some(layer) => Err(BridgeError::Overridden(layer)),
            None => Ok(true),
        }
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
        Existing::Missing | Existing::Symlink => Map::new(),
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

/// Whether a `teams` server may be in `path`: a symlink counts (omp would
/// follow it), an unreadable file too.
fn registration_present(path: &Path) -> bool {
    match read_existing(path) {
        Ok(Existing::Missing | Existing::Folder) => false,
        Ok(Existing::Symlink) | Err(_) => true,
        Ok(Existing::File(bytes)) => {
            let Ok(mut doc) = serde_json::from_slice::<Value>(&bytes) else {
                return false;
            };
            let server = doc
                .get_mut("mcpServers")
                .and_then(|servers| servers.get_mut(TEAMS_SERVER));
            server.map(clear_secrets).is_some()
        }
    }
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
