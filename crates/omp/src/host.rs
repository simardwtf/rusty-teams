//! Owner of the `omp --mode rpc-ui` children: at most [`HostLimits::max_live`]
//! at once, one per session, parked (stdin closed) once settled and idle.
//!
//! One `Mutex`-guarded table holds the state; it is never held across an
//! `await`. Every change of a session's process happens behind a *gate* in
//! that table, so two callers never race on one session:
//!
//! - `opening[id]` while a child for `id` is being started or resumed. A
//!   second caller for `id` waits on the gate, then finds the child in `live`
//!   (or, when the first caller failed, tries itself);
//! - `closing[id]` from the moment a child leaves `live` (parked, evicted,
//!   shut down) until its process is gone, so a resume never meets the lease
//!   the old process still holds.
//!
//! A gate is a `watch::Sender`: waiters subscribe under the table lock and
//! wake when the sender is dropped, so no wake-up is missed.
//!
//! One pump task per child reads its events. It keeps the table's `settled`
//! and `last_activity` current (`agent_start` unsettles a session,
//! `session_settled` settles it) and parks the child when it has been settled
//! and quiet for [`HostLimits::idle_park`]. A child with a command still
//! running ([`RpcClient::runs_commands`]: one the user approved and omp put
//! in the background) is neither parked nor evicted, because closing a child
//! kills what it started; it keeps its slot until its session is closed or
//! the command ends. Until [`OmpHost::take_events`] is
//! called the pump keeps nothing else: events are discarded (the transcript
//! is available through `RpcClient::messages`). After it, events go through a
//! bounded channel; while the consumer lags the pump queues them in the same
//! [`Backlog`] the client uses (consecutive deltas merge), and a consumer that
//! falls [`HostLimits::max_event_backlog_bytes`] behind gets its child
//! stopped, with an error `Notice` and [`EndReason::Overflow`].
//!
//! Parking and eviction close stdin, so a request that reaches a child at that
//! very moment fails with [`RpcError::Exited`]; a caller gets that answer and
//! resumes the session. [`SessionHandle::prompt`] and [`OmpHost::touch`] mark a
//! session active first, so neither parking nor eviction picks it meanwhile.
//!
//! `OmpHost` has no `Drop`: call [`OmpHost::shutdown`] before letting go of
//! it. Without it, children are killed abruptly once their last handle is
//! dropped.
//!
//! Before any child starts, the host checks that the effective
//! `tools.approvalMode` (`omp config get`, in the session's directory) is not
//! `yolo`: `ProfileDir::ensure` never rewrites an existing `config.yml`.
//!
//! The host can pin an approval mode ([`OmpHost::with_approval_pin`],
//! [`OmpHost::repin`]): every child started then gets `--approval-mode
//! <mode>`, which outranks the profile's, a project's and an overlay's
//! config. The Teams bridge pins the asking mode while it is on; a pinned
//! start is also refused where a `tools.approval` rule (which outranks every
//! mode) lets a tool outside the read tier run without asking, or where the
//! folder's config drops the profile's own folders from
//! `tools.restrictedFolders` (a project's list replaces the profile's), or
//! where a `bash.patterns` rule allows a command (on omp 19.8.1 such a rule
//! ran `cat` on the profile's `mcp.json` with no prompt under `always-ask`:
//! a command is matched to a restricted folder by the directory it runs in,
//! not by what it reads). A child
//! being started holds the pin's read lock until it is committed, and omp
//! reads its MCP config before `ready`, so a repin (which holds the write
//! lock while the bridge changes the registration) never meets a child that
//! read one state of the registration but started with the other pin.

use crate::client::{
    Backlog, EXIT_DRAIN, MAX_BACKLOG_BYTES, RpcClient, RpcError, SpawnConfig, StreamingBehavior,
};
use crate::event::{Event, ExitInfo};
use crate::{OmpBinary, ProfileDir};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep_until, timeout};

/// Events a taken stream holds before the pump's backlog takes over.
const SINK_CAPACITY: usize = 1024;

/// Time a child gets to exit after its stdin closed before it is killed.
const CLOSE_GRACE: Duration = Duration::from_secs(5);
/// Longest an `omp config` or `omp session` helper call may take.
const CLI_TIMEOUT: Duration = Duration::from_secs(15);
/// Longest `shutdown` waits for the omp daemon to exit.
const DAEMON_STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// Longest `shutdown(true)` waits for a child to acknowledge `abort`.
const ABORT_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest [`OmpHost::shutdown`] takes for children that are up: a running
/// turn's abort, the close grace, the exit of a child that had to be killed,
/// then the daemon (children run their steps side by side). The app's quit
/// waits this long, so the daemon is stopped too.
pub const SHUTDOWN_LIMIT: Duration = ABORT_TIMEOUT
    .saturating_add(CLOSE_GRACE)
    .saturating_add(EXIT_DRAIN)
    .saturating_add(DAEMON_STOP_TIMEOUT);
const APPROVAL_KEY: &str = "tools.approvalMode";
const UNSAFE_APPROVAL_MODE: &str = "yolo";
/// Per-tool approval rules; `allow` outranks every approval mode.
const TOOL_POLICY_KEY: &str = "tools.approval";
/// Ordered shell command rules; `approval: allow` runs a matching command
/// without asking in every approval mode.
const BASH_PATTERNS_KEY: &str = "bash.patterns";
/// Tools omp runs without asking in every approval mode: an `allow` rule on
/// one of them changes nothing. Every other tool (shell, edits, subagents,
/// each MCP tool) must ask while Teams text can reach a session.
const READ_TIER_TOOLS: &[&str] = &["read", "grep", "glob", "find"];
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostLimits {
    /// Children alive at once.
    pub max_live: usize,
    /// How long a settled session may stay quiet before its child is parked.
    pub idle_park: Duration,
    /// Longest `open_session` may take before the child is stopped.
    pub open_timeout: Duration,
    /// Undelivered event bytes a taken stream may fall behind before its
    /// child is stopped.
    pub max_event_backlog_bytes: usize,
}

impl Default for HostLimits {
    fn default() -> Self {
        Self {
            max_live: 4,
            idle_park: Duration::from_secs(10 * 60),
            open_timeout: Duration::from_secs(60),
            max_event_backlog_bytes: MAX_BACKLOG_BYTES,
        }
    }
}

/// A model to start or restore a session on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRef {
    pub provider: String,
    pub model_id: String,
}

impl ModelRef {
    fn pattern(&self) -> String {
        format!("{}/{}", self.provider, self.model_id)
    }
}

/// Why a child's process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// Nothing asked for it: the child died or exited by itself.
    Crashed,
    /// Settled and idle for [`HostLimits::idle_park`]; resume to continue.
    Parked,
    /// Closed to make room for another session.
    Evicted,
    /// [`OmpHost::shutdown`].
    Shutdown,
    /// The consumer of the event stream fell too far behind.
    Overflow,
}

/// What [`OmpHost::take_events`] delivers.
#[derive(Debug, Clone, PartialEq)]
pub enum HostEvent {
    Event(Event),
    /// The child is gone; always the last item.
    Ended {
        reason: EndReason,
        info: ExitInfo,
    },
}

/// A session's child. Requests made after the child was parked or evicted
/// fail with [`RpcError::Exited`]; resume the session then. Send prompts
/// through [`SessionHandle::prompt`] so the host knows the session is active.
#[derive(Clone)]
pub struct SessionHandle {
    pub session_id: String,
    pub client: Arc<RpcClient>,
    /// The approval mode the child was started with (`--approval-mode`), if
    /// the host had one pinned then. It keeps it for its whole life.
    pub approval_pin: Option<String>,
    inner: Weak<Inner>,
}

impl SessionHandle {
    /// [`RpcClient::prompt`], after marking the session busy and active, so
    /// parking and eviction skip it while the prompt is on its way.
    pub async fn prompt(
        &self,
        message: &str,
        behavior: Option<StreamingBehavior>,
    ) -> Result<(), RpcError> {
        let undo = self
            .inner
            .upgrade()
            .and_then(|inner| begin_prompt(&inner, &self.session_id, &self.client));
        let result = self.client.prompt(message, behavior).await;
        if result.is_err()
            && let (Some(undo), Some(inner)) = (undo, self.inner.upgrade())
        {
            undo.roll_back(&inner, &self.session_id);
        }
        result
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveSession {
    pub session_id: String,
    pub cwd: PathBuf,
    /// A turn (or what it started) has not settled yet.
    pub busy: bool,
    pub last_activity: Instant,
}

#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error("working directory {} does not exist", .0.display())]
    WorkingDirMissing(PathBuf),
    /// Another omp process holds the session.
    #[error("the session is in use by another omp")]
    InUse,
    /// Every live child is mid-turn or has a command running, so none can
    /// make room.
    #[error("too many sessions are live and none is settled")]
    TooManyLive,
    /// The saved model is unavailable; retry with an explicit [`ModelRef`].
    #[error("could not restore the session's model {saved}")]
    ModelRestore { saved: String },
    /// The effective approval mode would let tools run without asking.
    #[error("omp's effective {APPROVAL_KEY} is {found}, which approves every tool call")]
    UnsafeApprovalMode { found: String },
    /// The host is pinned (the Teams bridge is on) and `tools.approval`, as
    /// it applies in the session's folder, lets these tools (anything
    /// outside the read tier, or a wildcard rule) run without asking.
    #[error("the Teams bridge is on and tools.approval would run {} without asking", .tools.join(", "))]
    TeamsToolsAllowed { tools: Vec<String> },
    /// The host is pinned and the session folder's config takes the
    /// profile's own folders out of `tools.restrictedFolders`: omp would
    /// read the profile (the bridge's token) without asking there.
    #[error(
        "the Teams bridge is on and this folder's omp config does not keep omp's profile in tools.restrictedFolders"
    )]
    ProfileUnprotected,
    /// The host is pinned and `bash.patterns`, as it applies in the
    /// session's folder, lets these commands (by their `match`) run without
    /// asking, whatever the approval mode.
    #[error("the Teams bridge is on and bash.patterns would run {} without asking", .patterns.join(", "))]
    BashPatternsAllowed { patterns: Vec<String> },
    #[error("the host is shutting down")]
    ShuttingDown,
    /// `open_session` did not answer in time; the child was stopped.
    #[error("omp did not open the session in time")]
    OpenTimeout,
    #[error("could not prepare the omp profile: {0}")]
    Profile(io::Error),
    /// `omp config get` or `omp session lease` failed or answered nonsense.
    #[error("{0}")]
    Cli(String),
    #[error(transparent)]
    Rpc(#[from] RpcError),
}

/// A child taken out of the table by `shutdown`: whether it is settled, and its client.
type Drained = (bool, Arc<RpcClient>);
type Gate = watch::Sender<()>;
type GateWaiter = watch::Receiver<()>;

struct Entry {
    serial: u64,
    cwd: PathBuf,
    approval_pin: Option<String>,
    client: Arc<RpcClient>,
    settled: bool,
    last_activity: Instant,
    /// When the idle timer last found a command of the session running and
    /// so left the child alone; the next look is one `idle_park` later.
    held_at: Option<Instant>,
    /// Counts the events seen, so a prompt's rollback can tell whether
    /// anything happened since.
    seq: u64,
    /// Hands the pump the stream [`OmpHost::take_events`] creates; once.
    attach: Option<mpsc::UnboundedSender<mpsc::Sender<HostEvent>>>,
}

struct Closing {
    gate: Gate,
    reason: EndReason,
}

fn closing(reason: EndReason) -> Closing {
    Closing {
        gate: watch::channel(()).0,
        reason,
    }
}

#[derive(Default)]
struct State {
    live: HashMap<String, Entry>,
    opening: HashMap<String, Gate>,
    closing: HashMap<String, Closing>,
    /// Children spawned whose `open_session` is still running: not live yet,
    /// but `shutdown` can stop them.
    starting: HashMap<String, Arc<RpcClient>>,
    /// Openers that passed the capacity check and have not committed yet.
    reserved: usize,
    shutting_down: bool,
    next_serial: u64,
}

struct Inner {
    binary: OmpBinary,
    profile: ProfileDir,
    /// The environment every child and CLI call starts from, before
    /// [`ProfileDir::child_env`] filters it. `None`: this process's own,
    /// read at each start.
    parent_env: Option<Vec<(OsString, OsString)>>,
    ask_dialog: bool,
    provider_keys: Option<crate::models::ProviderKeyLookup>,
    limits: HostLimits,
    /// See [`OmpHost::repin`].
    approval_pin: tokio::sync::RwLock<Option<String>>,
    state: Mutex<State>,
    /// Why the last shutdown could not stop the profile's omp daemon.
    daemon_stop_error: Mutex<Option<String>>,
}

impl Inner {
    /// What a child or CLI call of this host starts with.
    fn child_env(&self) -> Vec<(OsString, OsString)> {
        match &self.parent_env {
            Some(parent) => self.profile.child_env(parent.iter().cloned()),
            None => self.profile.child_env(std::env::vars_os()),
        }
    }
}

fn lock(inner: &Inner) -> MutexGuard<'_, State> {
    inner.state.lock().unwrap_or_else(PoisonError::into_inner)
}

pub struct OmpHost {
    inner: Arc<Inner>,
}

/// What [`OmpHost::claim`] decided.
enum Claim {
    Existing(SessionHandle),
    New(Opening),
}

/// A session id's opening gate and, once capacity is reserved, its slot.
/// Dropping it unclaims both; [`Opening::commit`] turns them into a live entry.
struct Opening {
    inner: Arc<Inner>,
    id: String,
    reserved: bool,
    done: bool,
}

/// What a committed child hands the pump.
struct Committed {
    serial: u64,
    attach: mpsc::UnboundedReceiver<mpsc::Sender<HostEvent>>,
}

impl Opening {
    fn release(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        let mut state = lock(&self.inner);
        state.opening.remove(&self.id);
        if self.reserved {
            state.reserved -= 1;
        }
    }

    /// Publishes the child. Fails, leaving everything as it was, when the
    /// host began shutting down meanwhile.
    fn commit(
        &mut self,
        cwd: PathBuf,
        client: Arc<RpcClient>,
        approval_pin: Option<String>,
    ) -> Result<Committed, ()> {
        let mut state = lock(&self.inner);
        if state.shutting_down {
            return Err(());
        }
        state.next_serial += 1;
        let serial = state.next_serial;
        let (attach_tx, attach) = mpsc::unbounded_channel();
        state.live.insert(
            self.id.clone(),
            Entry {
                serial,
                cwd,
                approval_pin,
                client,
                settled: true,
                last_activity: Instant::now(),
                held_at: None,
                seq: 0,
                attach: Some(attach_tx),
            },
        );
        state.starting.remove(&self.id);
        state.opening.remove(&self.id);
        if self.reserved {
            state.reserved -= 1;
        }
        self.done = true;
        Ok(Committed { serial, attach })
    }
}

impl Drop for Opening {
    fn drop(&mut self) {
        self.release();
    }
}

/// A spawned child whose session is being opened. Until it is committed,
/// dropping it (an error, a timeout, a cancelled caller) stops the child in
/// a detached task that keeps the opening gate until the process is gone, so
/// nothing can start the session again while its lease is still held.
struct Starting {
    inner: Arc<Inner>,
    id: String,
    client: Arc<RpcClient>,
    opening: Option<Opening>,
}

impl Starting {
    /// Registers the child with the table so `shutdown` can reach it.
    fn register(
        inner: &Arc<Inner>,
        id: &str,
        client: &Arc<RpcClient>,
        opening: Opening,
    ) -> Result<Self, HostError> {
        let starting = Self {
            inner: Arc::clone(inner),
            id: id.to_owned(),
            client: Arc::clone(client),
            opening: Some(opening),
        };
        let mut state = lock(inner);
        if state.shutting_down {
            return Err(HostError::ShuttingDown);
        }
        state.starting.insert(id.to_owned(), Arc::clone(client));
        drop(state);
        Ok(starting)
    }

    fn commit(
        mut self,
        cwd: PathBuf,
        approval_pin: Option<String>,
    ) -> Result<Committed, HostError> {
        let opening = self.opening.as_mut().expect("committed once");
        match opening.commit(cwd, Arc::clone(&self.client), approval_pin) {
            Ok(committed) => {
                self.opening = None;
                Ok(committed)
            }
            Err(()) => Err(HostError::ShuttingDown),
        }
    }
}

impl Drop for Starting {
    fn drop(&mut self) {
        let Some(opening) = self.opening.take() else {
            return;
        };
        {
            let mut state = lock(&self.inner);
            if state
                .starting
                .get(&self.id)
                .is_some_and(|c| Arc::ptr_eq(c, &self.client))
            {
                state.starting.remove(&self.id);
            }
        }
        let client = Arc::clone(&self.client);
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move {
                    client.close_shared(Duration::ZERO).await;
                    drop(opening);
                });
            }
            // No runtime to wait in: dropping the last handle kills the child.
            Err(_) => drop(opening),
        }
    }
}

impl OmpHost {
    pub fn new(binary: OmpBinary, profile: ProfileDir, limits: HostLimits) -> Self {
        Self {
            inner: Arc::new(Inner {
                binary,
                profile,
                parent_env: None,
                ask_dialog: false,
                provider_keys: None,
                limits,
                approval_pin: tokio::sync::RwLock::new(None),
                state: Mutex::default(),
                daemon_stop_error: Mutex::default(),
            }),
        }
    }

    /// Lets an RPC UI host that can render structured Ask dialogs opt in.
    pub fn with_ask_dialog(mut self) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("the host is configured before it starts children")
            .ask_dialog = true;
        self
    }

    /// Resolve custom provider keys for session children only. Settings
    /// commands and daemon control do not need provider credentials.
    pub fn with_provider_keys(mut self, lookup: crate::models::ProviderKeyLookup) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("the host is configured before it starts children")
            .provider_keys = Some(lookup);
        self
    }

    /// Starts every child and CLI call from `parent_env` (as
    /// [`ProfileDir::child_env`] filters it) instead of this process's
    /// environment, in the manner of [`crate::ConfigStore::with_env`]: a
    /// test gives it a throwaway HOME. Call it right after `new`.
    pub fn with_env(mut self, parent_env: Vec<(OsString, OsString)>) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("the host is configured before it starts children")
            .parent_env = Some(parent_env);
        self
    }

    /// The approval mode children start with until [`OmpHost::repin`]
    /// changes it (`None`: what the config says). Call it right after `new`.
    pub fn with_approval_pin(self, mode: Option<String>) -> Self {
        *self
            .inner
            .approval_pin
            .try_write()
            .expect("the host is pinned before it starts children") = mode;
        self
    }

    /// Runs `change` while no child starts, then pins the approval mode it
    /// returns for every child started afterwards. Children being started
    /// are committed first; live children keep the mode they started with.
    /// Dropping the future leaves the pin as it was.
    pub async fn repin<T>(&self, change: impl Future<Output = (Option<String>, T)>) -> T {
        let mut pin = self.inner.approval_pin.write().await;
        let (mode, out) = change.await;
        *pin = mode;
        out
    }

    /// Starts a new session in `cwd` under a fresh id.
    pub async fn start_session(
        &self,
        cwd: PathBuf,
        model: Option<ModelRef>,
    ) -> Result<SessionHandle, HostError> {
        let id = uuid::Uuid::new_v4().to_string();
        let mut args = vec!["--mode".into(), "rpc-ui".into()];
        args.extend(["--session-id".into(), id.clone().into()]);
        if let Some(model) = &model {
            args.extend(["--model".into(), model.pattern().into()]);
        }
        self.open(id, cwd, args, None).await
    }

    /// Opens a saved session in `cwd`. A session that is live already is
    /// returned as it is; concurrent resumes of one session share one child.
    /// A session another omp holds is [`HostError::InUse`]; one whose model is
    /// unavailable is [`HostError::ModelRestore`] unless `model` overrides it.
    pub async fn resume_session(
        &self,
        session_id: &str,
        cwd: &Path,
        model: Option<ModelRef>,
    ) -> Result<SessionHandle, HostError> {
        let mut params = json!({ "sessionId": session_id });
        if let Some(model) = model {
            params["provider"] = Value::String(model.provider);
            params["modelId"] = Value::String(model.model_id);
        }
        let args = vec!["--mode".into(), "rpc-ui".into()];
        self.open(session_id.to_owned(), cwd.to_path_buf(), args, Some(params))
            .await
    }

    /// The live children, least recently active first.
    pub fn live(&self) -> Vec<LiveSession> {
        let state = lock(&self.inner);
        let mut live: Vec<LiveSession> = state
            .live
            .iter()
            .map(|(id, entry)| LiveSession {
                session_id: id.clone(),
                cwd: entry.cwd.clone(),
                busy: !entry.settled,
                last_activity: entry.last_activity,
            })
            .collect();
        live.sort_by_key(|s| s.last_activity);
        live
    }

    /// Marks the session active now, which keeps it from being parked for
    /// another `idle_park`. Does nothing for a session that is not live.
    pub fn touch(&self, session_id: &str) {
        if let Some(entry) = lock(&self.inner).live.get_mut(session_id) {
            entry.last_activity = Instant::now();
        }
    }

    /// The child's event stream, once per live child. Events before this call
    /// are not kept (read the transcript with `RpcClient::messages`); the
    /// stream ends with [`HostEvent::Ended`]. `None` when the session is not
    /// live or the stream was taken.
    pub fn take_events(&self, session_id: &str) -> Option<mpsc::Receiver<HostEvent>> {
        let mut state = lock(&self.inner);
        let attach = state.live.get_mut(session_id)?.attach.take()?;
        let (tx, rx) = mpsc::channel(SINK_CAPACITY);
        attach.send(tx).ok()?;
        Some(rx)
    }

    /// Stops every child: with `abort_turns` a running turn is aborted first,
    /// then stdin is closed and a child that does not exit is killed. Children
    /// still opening their session are killed at once. Returns once every
    /// process is gone, including children still being spawned, which are
    /// closed as soon as they are up. Later starts fail with
    /// [`HostError::ShuttingDown`]. Safe to call again, or concurrently.
    pub async fn shutdown(&self, abort_turns: bool) {
        self.close_children(abort_turns).await;
        // Best effort, bounded: the daemon outlives its children.
        let stopped = timeout(
            DAEMON_STOP_TIMEOUT,
            crate::daemon::stop_daemon(&self.inner.binary, &self.inner.profile),
        )
        .await;
        let error = match stopped {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(e.to_string()),
            Err(_) => Some("stopping the omp daemon timed out".to_owned()),
        };
        *self
            .inner
            .daemon_stop_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = error;
    }

    /// Why the last [`OmpHost::shutdown`] left the profile's omp daemon
    /// running, if it did.
    pub fn daemon_stop_error(&self) -> Option<String> {
        self.inner
            .daemon_stop_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    async fn close_children(&self, abort_turns: bool) {
        let (entries, starting): (Vec<Drained>, Vec<Arc<RpcClient>>) = {
            let mut state = lock(&self.inner);
            state.shutting_down = true;
            let drained: Vec<(String, Entry)> = state.live.drain().collect();
            let entries = drained
                .into_iter()
                .map(|(id, entry)| {
                    state
                        .closing
                        .entry(id)
                        .or_insert_with(|| closing(EndReason::Shutdown));
                    (entry.settled, entry.client)
                })
                .collect();
            (entries, state.starting.values().cloned().collect())
        };
        let mut closes = JoinSet::new();
        for (settled, client) in entries {
            closes.spawn(async move {
                if abort_turns && !settled {
                    let _ = timeout(ABORT_TIMEOUT, client.abort()).await;
                }
                client.close_shared(CLOSE_GRACE).await;
            });
        }
        for client in starting {
            closes.spawn(async move {
                client.close_shared(Duration::ZERO).await;
            });
        }
        while closes.join_next().await.is_some() {}
        loop {
            let waiters: Vec<GateWaiter> = {
                let state = lock(&self.inner);
                state
                    .opening
                    .values()
                    .chain(state.closing.values().map(|c| &c.gate))
                    .map(Gate::subscribe)
                    .collect()
            };
            if waiters.is_empty() {
                return;
            }
            for mut waiter in waiters {
                // Ends with an error once the gate is dropped.
                let _ = waiter.changed().await;
            }
        }
    }

    async fn open(
        &self,
        id: String,
        cwd: PathBuf,
        args: Vec<OsString>,
        resume: Option<Value>,
    ) -> Result<SessionHandle, HostError> {
        if !cwd.is_dir() {
            return Err(HostError::WorkingDirMissing(cwd));
        }
        let mut opening = match self.claim(&id).await? {
            Claim::Existing(handle) => return Ok(handle),
            Claim::New(opening) => opening,
        };
        // Held until the child is committed: see the module docs.
        let pin = self.inner.approval_pin.read().await;
        self.preflight(&id, resume.is_some(), &cwd, pin.is_some())
            .await?;
        if let Some(mut gone) = self.make_room(&mut opening).await? {
            // The victim is being closed by a detached task; wait for its
            // process to be gone (its closing gate drops).
            let _ = gone.changed().await;
        }

        let inner = &self.inner;
        let approval_pin = pin.clone();
        let mut args = args;
        if let Some(mode) = &approval_pin {
            args.extend(["--approval-mode".into(), mode.into()]);
        }
        let mut env = inner.child_env();
        if let Some(lookup) = inner.provider_keys {
            env = timeout(
                inner.limits.open_timeout,
                crate::models::inject_provider_keys(inner.profile.clone(), env, lookup),
            )
            .await
            .map_err(|_| HostError::OpenTimeout)?
            .map_err(|_| {
                HostError::Profile(std::io::Error::other(
                    "could not read custom provider credentials",
                ))
            })?;
        }
        let cfg = SpawnConfig {
            binary: inner.binary.path.clone(),
            args,
            env,
            cwd: cwd.clone(),
            ..SpawnConfig::default()
        };
        let (client, events) = RpcClient::spawn(cfg).await?;
        let client = Arc::new(client);
        let starting = Starting::register(inner, &id, &client, opening)?;
        if inner.ask_dialog {
            // Older compatible omp versions may not have this opt-in.
            let _ = timeout(
                inner.limits.open_timeout,
                client.request("set_ask_dialog", serde_json::json!({"enabled": true})),
            )
            .await;
        }
        if let Some(params) = resume {
            let opened = timeout(inner.limits.open_timeout, open_session(&client, params)).await;
            match opened {
                Err(_) => return Err(HostError::OpenTimeout),
                Ok(Err(err)) if lock(inner).shutting_down => {
                    drop(err);
                    return Err(HostError::ShuttingDown);
                }
                Ok(Err(err)) => return Err(err),
                Ok(Ok(())) => {}
            }
        }
        let committed = starting.commit(cwd, approval_pin.clone())?;
        drop(pin);
        tokio::spawn(pump(Arc::downgrade(inner), id.clone(), committed, events));
        Ok(SessionHandle {
            session_id: id,
            client,
            approval_pin,
            inner: Arc::downgrade(inner),
        })
    }

    /// Takes the session's opening gate, or returns its live child. Waits
    /// while another caller opens or closes the same session.
    async fn claim(&self, id: &str) -> Result<Claim, HostError> {
        loop {
            let mut waiter = {
                let mut state = lock(&self.inner);
                if state.shutting_down {
                    return Err(HostError::ShuttingDown);
                }
                if let Some(entry) = state.live.get_mut(id) {
                    entry.last_activity = Instant::now();
                    return Ok(Claim::Existing(SessionHandle {
                        session_id: id.to_owned(),
                        client: Arc::clone(&entry.client),
                        approval_pin: entry.approval_pin.clone(),
                        inner: Arc::downgrade(&self.inner),
                    }));
                }
                match state
                    .opening
                    .get(id)
                    .or_else(|| state.closing.get(id).map(|c| &c.gate))
                {
                    Some(gate) => gate.subscribe(),
                    None => {
                        state.opening.insert(id.to_owned(), watch::channel(()).0);
                        return Ok(Claim::New(Opening {
                            inner: Arc::clone(&self.inner),
                            id: id.to_owned(),
                            reserved: false,
                            done: false,
                        }));
                    }
                }
            };
            // Ends with an error once the gate is dropped.
            let _ = waiter.changed().await;
        }
    }

    /// Reserves one of the `max_live` slots. When none is free, the oldest
    /// settled child without a running command gives its up: it leaves the
    /// table at once and a detached task closes it; the returned waiter wakes
    /// when its process is gone.
    async fn make_room(&self, opening: &mut Opening) -> Result<Option<GateWaiter>, HostError> {
        loop {
            let mut settled: Vec<(Instant, String, u64, Arc<RpcClient>)> = {
                let mut state = lock(&self.inner);
                if state.shutting_down {
                    return Err(HostError::ShuttingDown);
                }
                if state.live.len() + state.reserved < self.inner.limits.max_live {
                    state.reserved += 1;
                    opening.reserved = true;
                    return Ok(None);
                }
                state
                    .live
                    .iter()
                    .filter(|(_, entry)| entry.settled)
                    .map(|(id, entry)| {
                        (
                            entry.last_activity,
                            id.clone(),
                            entry.serial,
                            Arc::clone(&entry.client),
                        )
                    })
                    .collect()
            };
            settled.sort_unstable_by_key(|(last_activity, ..)| *last_activity);
            let mut victim = None;
            for (last_activity, id, serial, client) in settled {
                if !client.runs_commands().await {
                    victim = Some((last_activity, id, serial));
                    break;
                }
            }
            let Some((last_activity, id, serial)) = victim else {
                return Err(HostError::TooManyLive);
            };
            let mut state = lock(&self.inner);
            // The table was open while `/proc` was read: evict only the child
            // that was looked at, untouched since, and only if still needed.
            let unchanged = state.live.get(&id).is_some_and(|entry| {
                entry.serial == serial && entry.settled && entry.last_activity == last_activity
            });
            if !unchanged
                || state.shutting_down
                || state.live.len() + state.reserved < self.inner.limits.max_live
            {
                continue;
            }
            let entry = state.live.remove(&id).expect("checked above");
            let gate = closing(EndReason::Evicted);
            let waiter = gate.gate.subscribe();
            state.closing.insert(id, gate);
            let client = entry.client;
            tokio::spawn(async move {
                client.close_shared(CLOSE_GRACE).await;
            });
            state.reserved += 1;
            opening.reserved = true;
            return Ok(Some(waiter));
        }
    }

    /// Checks everything that must hold before a child starts: the profile
    /// exists, the approval mode is not `yolo`, nobody else holds the session,
    /// and (`pinned`, the Teams bridge on) no rule lets a Teams tool run
    /// without asking.
    async fn preflight(
        &self,
        id: &str,
        resume: bool,
        cwd: &Path,
        pinned: bool,
    ) -> Result<(), HostError> {
        self.inner.profile.ensure().map_err(HostError::Profile)?;
        let lease = async {
            if !resume {
                return Ok(());
            }
            let out = self
                .run_cli(&["session", "lease", "--json", "--", id], cwd)
                .await?;
            let answer: Value = serde_json::from_slice(&out)
                .map_err(|e| HostError::Cli(format!("omp session lease answered badly: {e}")))?;
            let held = answer
                .get("held")
                .and_then(Value::as_array)
                .ok_or_else(|| HostError::Cli("omp session lease listed no `held`".to_owned()))?;
            if held.iter().any(|h| h.as_str() == Some(id)) {
                return Err(HostError::InUse);
            }
            Ok(())
        };
        let approval = async {
            let out = self
                .run_cli(&["config", "get", APPROVAL_KEY, "--json"], cwd)
                .await?;
            let answer: Value = serde_json::from_slice(&out)
                .map_err(|e| HostError::Cli(format!("omp config get answered badly: {e}")))?;
            let found = answer
                .get("value")
                .and_then(Value::as_str)
                .ok_or_else(|| HostError::Cli(format!("omp config get gave no {APPROVAL_KEY}")))?;
            if found == UNSAFE_APPROVAL_MODE {
                return Err(HostError::UnsafeApprovalMode {
                    found: found.to_owned(),
                });
            }
            Ok(())
        };
        let policy = async {
            if !pinned {
                return Ok(());
            }
            let out = self
                .run_cli(&["config", "get", TOOL_POLICY_KEY, "--json"], cwd)
                .await?;
            let answer: Value = serde_json::from_slice(&out)
                .map_err(|e| HostError::Cli(format!("omp config get answered badly: {e}")))?;
            let tools = unasked_tools_allowed(answer.get("value"));
            if tools.is_empty() {
                Ok(())
            } else {
                Err(HostError::TeamsToolsAllowed { tools })
            }
        };
        let folders = async {
            if !pinned {
                return Ok(());
            }
            // omp's own folder: `mcp.json` there holds the bridge's token.
            let profile = &self.inner.profile;
            let agent = std::fs::canonicalize(profile.agent_dir()).map_err(|e| {
                HostError::Cli(format!("could not resolve omp's profile folder: {e}"))
            })?;
            // It must be restricted where the session runs when the token
            // is on disk (whatever the profile's own list says: a config
            // omp cannot read falls back to no list at all), and when the
            // profile itself restricts it (the bridge set that).
            let token_on_disk = crate::bridge::registration_on_disk(profile);
            if !token_on_disk && !covers(&self.restricted_folders(profile.root()).await?, &agent) {
                return Ok(());
            }
            if covers(&self.restricted_folders(cwd).await?, &agent) {
                Ok(())
            } else {
                Err(HostError::ProfileUnprotected)
            }
        };
        let patterns = async {
            if !pinned {
                return Ok(());
            }
            let out = self
                .run_cli(&["config", "get", BASH_PATTERNS_KEY, "--json"], cwd)
                .await?;
            let answer: Value = serde_json::from_slice(&out)
                .map_err(|e| HostError::Cli(format!("omp config get answered badly: {e}")))?;
            let mut patterns = Vec::new();
            allowed_bash_patterns(answer.get("value"), &mut patterns);
            patterns.sort();
            patterns.dedup();
            if patterns.is_empty() {
                Ok(())
            } else {
                Err(HostError::BashPatternsAllowed { patterns })
            }
        };
        let (approval, policy, folders, patterns, lease) =
            tokio::join!(approval, policy, folders, patterns, lease);
        approval?;
        policy?;
        patterns?;
        folders?;
        lease
    }

    /// `tools.restrictedFolders` as it applies in `cwd`.
    async fn restricted_folders(&self, cwd: &Path) -> Result<Vec<String>, HostError> {
        let key = crate::bridge::RESTRICTED_FOLDERS_KEY;
        let out = self.run_cli(&["config", "get", key, "--json"], cwd).await?;
        let answer: Value = serde_json::from_slice(&out)
            .map_err(|e| HostError::Cli(format!("omp config get answered badly: {e}")))?;
        Ok(answer
            .get("value")
            .and_then(Value::as_array)
            .map(|folders| {
                folders
                    .iter()
                    .filter_map(|f| f.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Runs `omp <args>` in the profile's environment; its stdout.
    async fn run_cli(&self, args: &[&str], cwd: &Path) -> Result<Vec<u8>, HostError> {
        let inner = &self.inner;
        let mut command = tokio::process::Command::new(&inner.binary.path);
        command
            .args(args)
            .env_clear()
            .envs(inner.child_env())
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);
        let what = args[..2.min(args.len())].join(" ");
        let output = timeout(CLI_TIMEOUT, command.output())
            .await
            .map_err(|_| HostError::Cli(format!("omp {what} timed out")))?
            .map_err(|e| HostError::Cli(format!("could not run omp {what}: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let line = stderr.lines().last().unwrap_or_default();
            return Err(HostError::Cli(format!(
                "omp {what} failed ({}): {line}",
                output.status
            )));
        }
        Ok(output.stdout)
    }
}

/// The tools a `tools.approval` record lets run without asking (omp trims
/// and case-folds the rule) that must ask while the host is pinned: every
/// tool outside the read tier, and every wildcard rule. Sorted. The settings
/// page uses the same check while the Teams bridge is on.
pub fn unasked_tools_allowed(policy: Option<&Value>) -> Vec<String> {
    let Some(Value::Object(policy)) = policy else {
        return Vec::new();
    };
    let mut tools: Vec<String> = policy
        .iter()
        .filter(|(tool, rule)| {
            let allowed = rule
                .as_str()
                .is_some_and(|rule| rule.trim().eq_ignore_ascii_case("allow"));
            let tool = tool.trim();
            allowed && (tool.contains(['*', '?']) || !READ_TIER_TOOLS.contains(&tool))
        })
        .map(|(tool, _)| tool.clone())
        .collect();
    tools.sort();
    tools
}

/// Whether one of `folders` (a `tools.restrictedFolders` list) is `target`
/// or a folder above it. Only an absolute entry counts: omp resolves a
/// relative one against the session's folder and expands `~` with its own
/// home, neither of which this process can stand in for (and an empty entry
/// would otherwise cover every path).
fn covers(folders: &[String], target: &Path) -> bool {
    folders.iter().any(|folder| {
        let folder = Path::new(folder);
        folder.is_absolute()
            && target
                .starts_with(std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf()))
    })
}

/// Adds the `match` of every `bash.patterns` rule that lets a command run
/// without asking (`approval: allow`; omp trims and case-folds it) to
/// `found`, rules inside path-scoped entries (`{path, patterns}`) included.
pub fn allowed_bash_patterns(value: Option<&Value>, found: &mut Vec<String>) {
    match value {
        Some(Value::Array(items)) => {
            for item in items {
                allowed_bash_patterns(Some(item), found);
            }
        }
        Some(Value::Object(rule)) => {
            let allowed = rule
                .get("approval")
                .and_then(Value::as_str)
                .is_some_and(|approval| approval.trim().eq_ignore_ascii_case("allow"));
            if allowed {
                let pattern = rule.get("match").and_then(Value::as_str).unwrap_or("*");
                found.push(pattern.to_owned());
            }
            for inner in rule.values() {
                allowed_bash_patterns(Some(inner), found);
            }
        }
        _ => {}
    }
}

/// `open_session` on a fresh child; a saved model that cannot be restored
/// becomes [`HostError::ModelRestore`].
async fn open_session(client: &RpcClient, params: Value) -> Result<(), HostError> {
    match client.request("open_session", params).await {
        Ok(result) if result.get("cancelled").and_then(Value::as_bool) == Some(true) => {
            Err(HostError::Rpc(RpcError::Command {
                code: None,
                message: "open_session was cancelled".to_owned(),
            }))
        }
        Ok(_) => Ok(()),
        Err(RpcError::Command { message, .. }) => Err(match restore_failure(&message) {
            Some(saved) => HostError::ModelRestore { saved },
            None => HostError::Rpc(RpcError::Command {
                code: None,
                message,
            }),
        }),
        Err(err) => Err(err.into()),
    }
}

/// The model in omp's `Could not restore model <provider/id>[. Using ...]`.
fn restore_failure(message: &str) -> Option<String> {
    const MARKER: &str = "Could not restore model ";
    let rest = &message[message.find(MARKER)? + MARKER.len()..];
    let model = rest.split_whitespace().next()?.trim_end_matches('.');
    (!model.is_empty()).then(|| model.to_owned())
}

/// What [`SessionHandle::prompt`] changed, to put back if the prompt fails.
struct PromptUndo {
    serial: u64,
    seq: u64,
    was_settled: bool,
}

impl PromptUndo {
    /// Restores `settled` unless the child said anything since.
    fn roll_back(self, inner: &Inner, id: &str) {
        let mut state = lock(inner);
        if let Some(entry) = state.live.get_mut(id)
            && entry.serial == self.serial
            && entry.seq == self.seq
            && self.was_settled
        {
            entry.settled = true;
        }
    }
}

fn begin_prompt(inner: &Inner, id: &str, client: &Arc<RpcClient>) -> Option<PromptUndo> {
    let mut state = lock(inner);
    let entry = state
        .live
        .get_mut(id)
        .filter(|e| Arc::ptr_eq(&e.client, client))?;
    let undo = PromptUndo {
        serial: entry.serial,
        seq: entry.seq,
        was_settled: entry.settled,
    };
    entry.settled = false;
    entry.last_activity = Instant::now();
    Some(undo)
}

/// The consumer of a taken stream: the channel and what did not fit yet.
struct Sink {
    tx: mpsc::Sender<HostEvent>,
    backlog: Backlog,
    /// Set once the child was stopped for overflowing the backlog.
    overflowed: bool,
}

/// Serves one child: tracks its state in the table, forwards its events once
/// a consumer took the stream, parks it when settled and quiet, and clears it
/// from the table when it is gone. Holds the host weakly, so a dropped host
/// does not keep it alive.
async fn pump(
    inner: Weak<Inner>,
    id: String,
    committed: Committed,
    mut events: mpsc::Receiver<Event>,
) {
    let Committed {
        serial,
        attach: mut attach_rx,
    } = committed;
    let mut attach_open = true;
    let mut sink: Option<Sink> = None;
    let mut reason = None;
    loop {
        let deadline = inner
            .upgrade()
            .and_then(|inner| park_deadline(&inner, &id, serial));
        let backlogged = sink.as_ref().is_some_and(|s| !s.backlog.is_empty());
        let reserve = {
            let tx = sink.as_ref().map(|s| s.tx.clone());
            async move {
                match tx {
                    Some(tx) => tx.reserve_owned().await,
                    None => std::future::pending().await,
                }
            }
        };
        let event = tokio::select! {
            biased;
            permit = reserve, if backlogged => {
                let consumer = sink.as_mut().expect("backlogged implies a sink");
                match permit {
                    Ok(permit) => {
                        if let Some(event) = consumer.backlog.pop_front() {
                            permit.send(to_host(event, reason));
                        }
                    }
                    Err(_) => sink = None,
                }
                continue;
            }
            attached = attach_rx.recv(), if attach_open => {
                match attached {
                    Some(tx) => {
                        sink = Some(Sink { tx, backlog: Backlog::default(), overflowed: false });
                    }
                    None => attach_open = false,
                }
                continue;
            }
            event = events.recv() => event,
            () = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                if let Some(inner) = inner.upgrade() {
                    park(&inner, &id, serial).await;
                }
                continue;
            }
        };
        let Some(event) = event else { break };
        let exited = matches!(event, Event::Exited(_));
        if exited {
            reason = Some(match (sink.as_ref(), inner.upgrade()) {
                (Some(s), _) if s.overflowed => EndReason::Overflow,
                (_, Some(inner)) => lock(&inner)
                    .closing
                    .get(&id)
                    .map_or(EndReason::Crashed, |c| c.reason),
                _ => EndReason::Crashed,
            });
        }
        let limit = match inner.upgrade() {
            Some(inner) => {
                observe(&inner, &id, serial, &event);
                inner.limits.max_event_backlog_bytes
            }
            None => MAX_BACKLOG_BYTES,
        };
        if let Some(consumer) = sink.as_mut() {
            if deliver(consumer, event, reason, limit) {
                consumer.overflowed = true;
                if let Some(inner) = inner.upgrade() {
                    stop(&inner, &id, serial);
                }
                let notice = Event::Notice {
                    level: "error".to_owned(),
                    message: format!(
                        "the event consumer fell more than {limit} bytes behind; stopped omp"
                    ),
                };
                consumer.backlog.push_capped(notice, 0, usize::MAX);
            }
            if consumer.tx.is_closed() {
                sink = None;
            }
        }
        if exited {
            break;
        }
    }
    if let Some(inner) = inner.upgrade() {
        gone(&inner, &id, serial);
    }
    // The consumer gets what is left, then the end.
    if let Some(mut consumer) = sink {
        while let Some(event) = consumer.backlog.pop_front() {
            if consumer.tx.send(to_host(event, reason)).await.is_err() {
                break;
            }
        }
    }
}

fn to_host(event: Event, reason: Option<EndReason>) -> HostEvent {
    match event {
        Event::Exited(info) => HostEvent::Ended {
            reason: reason.unwrap_or(EndReason::Crashed),
            info,
        },
        event => HostEvent::Event(event),
    }
}

/// Sends `event` if the channel has room and nothing is queued ahead of it,
/// else queues it. True when the queue went over `limit` bytes.
fn deliver(sink: &mut Sink, event: Event, reason: Option<EndReason>, limit: usize) -> bool {
    if sink.backlog.is_empty()
        && let Ok(permit) = sink.tx.try_reserve()
    {
        permit.send(to_host(event, reason));
        return false;
    }
    if sink.overflowed {
        // Already being stopped; whatever the child still says is dropped,
        // except its end.
        if matches!(event, Event::Exited(_)) {
            sink.backlog.push_capped(event, 0, usize::MAX);
        }
        return false;
    }
    let bytes = approx_bytes(&event);
    sink.backlog.push_capped(event, bytes, limit)
}

/// Approximate memory an event holds: its frame's size.
fn approx_bytes(event: &Event) -> usize {
    match event {
        Event::Agent { raw, .. } | Event::Unknown(raw) => raw.to_string().len(),
        _ => 256,
    }
}

fn park_deadline(inner: &Inner, id: &str, serial: u64) -> Option<Instant> {
    let state = lock(inner);
    let entry = state.live.get(id).filter(|e| e.serial == serial)?;
    entry.settled.then(|| park_at(entry, inner))
}

/// When a settled child is next due for parking.
fn park_at(entry: &Entry, inner: &Inner) -> Instant {
    entry
        .held_at
        .map_or(entry.last_activity, |held| held.max(entry.last_activity))
        + inner.limits.idle_park
}

fn observe(inner: &Inner, id: &str, serial: u64, event: &Event) {
    let mut state = lock(inner);
    let Some(entry) = state.live.get_mut(id).filter(|e| e.serial == serial) else {
        return;
    };
    entry.last_activity = Instant::now();
    entry.seq += 1;
    match event {
        Event::Agent { kind, .. } if kind == "agent_start" => entry.settled = false,
        Event::SessionSettled => entry.settled = true,
        _ => {}
    }
}

/// Parks the child if it is still settled and quiet and none of its commands
/// runs: leaves the table behind a closing gate and closes stdin; the pump
/// clears the gate at its exit. A child with a running command stays, and is
/// looked at again one `idle_park` later.
async fn park(inner: &Inner, id: &str, serial: u64) {
    let due = |state: &State| {
        state
            .live
            .get(id)
            .is_some_and(|e| e.serial == serial && e.settled && Instant::now() >= park_at(e, inner))
    };
    let client = {
        let state = lock(inner);
        if !due(&state) {
            return;
        }
        Arc::clone(&state.live[id].client)
    };
    let held = client.runs_commands().await;
    {
        let mut state = lock(inner);
        // The table was open while `/proc` was read.
        if !due(&state) {
            return;
        }
        if held {
            if let Some(entry) = state.live.get_mut(id) {
                entry.held_at = Some(Instant::now());
            }
            return;
        }
        state.live.remove(id);
        state
            .closing
            .insert(id.to_owned(), closing(EndReason::Parked));
    }
    tokio::spawn(async move {
        client.close_shared(CLOSE_GRACE).await;
    });
}

/// Kills a child whose event consumer fell too far behind.
fn stop(inner: &Inner, id: &str, serial: u64) {
    let client = lock(inner)
        .live
        .get(id)
        .filter(|e| e.serial == serial)
        .map(|e| Arc::clone(&e.client));
    if let Some(client) = client {
        tokio::spawn(async move {
            client.close_shared(Duration::ZERO).await;
        });
    }
}

/// The child's process is gone: forget it and wake whoever waits for that.
fn gone(inner: &Inner, id: &str, serial: u64) {
    let mut state = lock(inner);
    if state.live.get(id).is_some_and(|e| e.serial == serial) {
        state.live.remove(id);
    }
    state.closing.remove(id);
}
