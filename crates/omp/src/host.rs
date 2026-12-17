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
//! `session_settled` settles it), forwards every event to the stream
//! [`OmpHost::take_events`] hands out, and parks the child when it has been
//! settled and quiet for [`HostLimits::idle_park`]. Parking and eviction close
//! stdin, so a request that reaches a child at that very moment fails with
//! [`RpcError::Exited`]; a caller gets that answer and resumes the session.
//!
//! Before any child starts, the host checks that the effective
//! `tools.approvalMode` (`omp config get`, in the session's directory) is not
//! `yolo`: `ProfileDir::ensure` never rewrites an existing `config.yml`.

use crate::client::{RpcClient, RpcError, SpawnConfig};
use crate::event::Event;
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

/// Time a child gets to exit after its stdin closed before it is killed.
const CLOSE_GRACE: Duration = Duration::from_secs(5);
/// Longest an `omp config` or `omp session` helper call may take.
const CLI_TIMEOUT: Duration = Duration::from_secs(15);
/// Longest `shutdown(true)` waits for a child to acknowledge `abort`.
const ABORT_TIMEOUT: Duration = Duration::from_secs(5);
const APPROVAL_KEY: &str = "tools.approvalMode";
const UNSAFE_APPROVAL_MODE: &str = "yolo";
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostLimits {
    /// Children alive at once.
    pub max_live: usize,
    /// How long a settled session may stay quiet before its child is parked.
    pub idle_park: Duration,
}

impl Default for HostLimits {
    fn default() -> Self {
        Self {
            max_live: 4,
            idle_park: Duration::from_secs(10 * 60),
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

/// A session's child. Requests made after the child was parked or evicted
/// fail with [`RpcError::Exited`]; resume the session then.
#[derive(Clone)]
pub struct SessionHandle {
    pub session_id: String,
    pub client: Arc<RpcClient>,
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
    /// Every live child is busy, so none can make room.
    #[error("too many sessions are live and none is settled")]
    TooManyLive,
    /// The saved model is unavailable; retry with an explicit [`ModelRef`].
    #[error("could not restore the session's model {saved}")]
    ModelRestore { saved: String },
    /// The effective approval mode would let tools run without asking.
    #[error("omp's effective {APPROVAL_KEY} is {found}, which approves every tool call")]
    UnsafeApprovalMode { found: String },
    #[error("the host is shutting down")]
    ShuttingDown,
    #[error("could not prepare the omp profile: {0}")]
    Profile(io::Error),
    /// `omp config get` or `omp session lease` failed or answered nonsense.
    #[error("{0}")]
    Cli(String),
    #[error(transparent)]
    Rpc(#[from] RpcError),
}

type Gate = watch::Sender<()>;
type GateWaiter = watch::Receiver<()>;

struct Entry {
    serial: u64,
    cwd: PathBuf,
    client: Arc<RpcClient>,
    settled: bool,
    last_activity: Instant,
    events: Option<mpsc::UnboundedReceiver<Event>>,
}

#[derive(Default)]
struct State {
    live: HashMap<String, Entry>,
    opening: HashMap<String, Gate>,
    closing: HashMap<String, Gate>,
    /// Openers that passed the capacity check and have not committed yet.
    reserved: usize,
    shutting_down: bool,
    next_serial: u64,
}

struct Inner {
    binary: OmpBinary,
    profile: ProfileDir,
    limits: HostLimits,
    state: Mutex<State>,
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

    /// Publishes the child. Fails, handing the client back, when the host
    /// began shutting down meanwhile.
    fn commit(
        mut self,
        cwd: PathBuf,
        client: Arc<RpcClient>,
    ) -> Result<(u64, mpsc::UnboundedSender<Event>), Arc<RpcClient>> {
        let mut state = lock(&self.inner);
        if state.shutting_down {
            return Err(client);
        }
        state.next_serial += 1;
        let serial = state.next_serial;
        let (tx, rx) = mpsc::unbounded_channel();
        state.live.insert(
            self.id.clone(),
            Entry {
                serial,
                cwd,
                client,
                settled: true,
                last_activity: Instant::now(),
                events: Some(rx),
            },
        );
        state.opening.remove(&self.id);
        if self.reserved {
            state.reserved -= 1;
        }
        self.done = true;
        Ok((serial, tx))
    }
}

impl Drop for Opening {
    fn drop(&mut self) {
        self.release();
    }
}

impl OmpHost {
    pub fn new(binary: OmpBinary, profile: ProfileDir, limits: HostLimits) -> Self {
        Self {
            inner: Arc::new(Inner {
                binary,
                profile,
                limits,
                state: Mutex::default(),
            }),
        }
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

    /// The child's event stream, once per live child: events wait in it from
    /// the start, and it ends with [`Event::Exited`]. `None` when the session
    /// is not live or the stream was taken.
    pub fn take_events(&self, session_id: &str) -> Option<mpsc::UnboundedReceiver<Event>> {
        lock(&self.inner).live.get_mut(session_id)?.events.take()
    }

    /// Stops every child: with `abort_turns` a running turn is aborted first,
    /// then stdin is closed and a child that does not exit is killed. Returns
    /// once every process is gone, including children still starting, which
    /// are closed as soon as they are up. Later starts fail with
    /// [`HostError::ShuttingDown`]. Safe to call again, or concurrently.
    pub async fn shutdown(&self, abort_turns: bool) {
        let entries: Vec<(bool, Arc<RpcClient>)> = {
            let mut state = lock(&self.inner);
            state.shutting_down = true;
            let drained: Vec<(String, Entry)> = state.live.drain().collect();
            drained
                .into_iter()
                .map(|(id, entry)| {
                    state
                        .closing
                        .entry(id)
                        .or_insert_with(|| watch::channel(()).0);
                    (entry.settled, entry.client)
                })
                .collect()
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
        while closes.join_next().await.is_some() {}
        loop {
            let waiters: Vec<GateWaiter> = {
                let state = lock(&self.inner);
                state
                    .opening
                    .values()
                    .chain(state.closing.values())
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
        self.preflight(&id, resume.is_some(), &cwd).await?;
        if let Some(victim) = self.make_room(&mut opening)? {
            victim.close_shared(CLOSE_GRACE).await;
        }

        let inner = &self.inner;
        let cfg = SpawnConfig {
            binary: inner.binary.path.clone(),
            args,
            env: inner.profile.child_env(std::env::vars_os()),
            cwd: cwd.clone(),
            ..SpawnConfig::default()
        };
        let (client, events) = RpcClient::spawn(cfg).await?;
        if let Some(params) = resume
            && let Err(err) = open_session(&client, params).await
        {
            client.close(Duration::ZERO).await;
            return Err(err);
        }
        let client = Arc::new(client);
        match opening.commit(cwd, Arc::clone(&client)) {
            Ok((serial, out)) => {
                tokio::spawn(pump(Arc::downgrade(inner), id.clone(), serial, events, out));
                Ok(SessionHandle {
                    session_id: id,
                    client,
                })
            }
            Err(client) => {
                client.close_shared(Duration::ZERO).await;
                Err(HostError::ShuttingDown)
            }
        }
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
                    }));
                }
                match state.opening.get(id).or_else(|| state.closing.get(id)) {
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
    /// settled child gives its up: it leaves the table at once and is
    /// returned to be closed before the new child starts.
    fn make_room(&self, opening: &mut Opening) -> Result<Option<Arc<RpcClient>>, HostError> {
        let mut state = lock(&self.inner);
        if state.shutting_down {
            return Err(HostError::ShuttingDown);
        }
        let mut victim = None;
        if state.live.len() + state.reserved >= self.inner.limits.max_live {
            let oldest = state
                .live
                .iter()
                .filter(|(_, entry)| entry.settled)
                .min_by_key(|(_, entry)| entry.last_activity)
                .map(|(id, _)| id.clone());
            let Some(oldest) = oldest else {
                return Err(HostError::TooManyLive);
            };
            let entry = state.live.remove(&oldest).expect("picked from the table");
            state.closing.insert(oldest, watch::channel(()).0);
            victim = Some(entry.client);
        }
        state.reserved += 1;
        opening.reserved = true;
        Ok(victim)
    }

    /// Checks everything that must hold before a child starts: the profile
    /// exists, the approval mode is not `yolo`, nobody else holds the session.
    async fn preflight(&self, id: &str, resume: bool, cwd: &Path) -> Result<(), HostError> {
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
        let (approval, lease) = tokio::join!(approval, lease);
        approval?;
        lease
    }

    /// Runs `omp <args>` in the profile's environment; its stdout.
    async fn run_cli(&self, args: &[&str], cwd: &Path) -> Result<Vec<u8>, HostError> {
        let inner = &self.inner;
        let mut command = tokio::process::Command::new(&inner.binary.path);
        command
            .args(args)
            .env_clear()
            .envs(inner.profile.child_env(std::env::vars_os()))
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

/// Serves one child: tracks its state in the table, forwards its events,
/// parks it when settled and quiet, and clears it from the table when it is
/// gone. Holds the host weakly, so a dropped host does not keep it alive.
async fn pump(
    inner: Weak<Inner>,
    id: String,
    serial: u64,
    mut events: mpsc::Receiver<Event>,
    out: mpsc::UnboundedSender<Event>,
) {
    loop {
        let deadline = inner
            .upgrade()
            .and_then(|inner| park_deadline(&inner, &id, serial));
        let event = tokio::select! {
            event = events.recv() => event,
            () = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                if let Some(inner) = inner.upgrade() {
                    park(&inner, &id, serial);
                }
                continue;
            }
        };
        let Some(event) = event else { break };
        let exited = matches!(event, Event::Exited(_));
        if let Some(inner) = inner.upgrade() {
            observe(&inner, &id, serial, &event);
        }
        // Nobody listening is not an error: the child still has to be served.
        let _ = out.send(event);
        if exited {
            break;
        }
    }
    if let Some(inner) = inner.upgrade() {
        gone(&inner, &id, serial);
    }
}

fn park_deadline(inner: &Inner, id: &str, serial: u64) -> Option<Instant> {
    let state = lock(inner);
    let entry = state.live.get(id).filter(|e| e.serial == serial)?;
    entry
        .settled
        .then(|| entry.last_activity + inner.limits.idle_park)
}

fn observe(inner: &Inner, id: &str, serial: u64, event: &Event) {
    let mut state = lock(inner);
    let Some(entry) = state.live.get_mut(id).filter(|e| e.serial == serial) else {
        return;
    };
    entry.last_activity = Instant::now();
    match event {
        Event::Agent { kind, .. } if kind == "agent_start" => entry.settled = false,
        Event::SessionSettled => entry.settled = true,
        _ => {}
    }
}

/// Parks the child if it is still settled and quiet: leaves the table behind
/// a closing gate and closes stdin; the pump clears the gate at its exit.
fn park(inner: &Inner, id: &str, serial: u64) {
    let client = {
        let mut state = lock(inner);
        let due = state.live.get(id).is_some_and(|e| {
            e.serial == serial
                && e.settled
                && Instant::now() >= e.last_activity + inner.limits.idle_park
        });
        if !due {
            return;
        }
        let entry = state.live.remove(id).expect("checked above");
        state.closing.insert(id.to_owned(), watch::channel(()).0);
        entry.client
    };
    tokio::spawn(async move {
        client.close_shared(CLOSE_GRACE).await;
    });
}

/// The child's process is gone: forget it and wake whoever waits for that.
fn gone(inner: &Inner, id: &str, serial: u64) {
    let mut state = lock(inner);
    if state.live.get(id).is_some_and(|e| e.serial == serial) {
        state.live.remove(id);
    }
    state.closing.remove(id);
}
