//! Process client for one `omp --mode rpc-ui` child: speaks omp's JSONL RPC
//! over the child's stdio, correlates responses by `id` and turns every other
//! stdout frame into an [`Event`].
//!
//! Four tasks serve each child:
//! - the reader owns stdout and never waits on the event consumer: events the
//!   channel cannot take yet wait in a local backlog, where consecutive deltas
//!   of one content block are merged. When stdout closes, or stays open
//!   [`STDOUT_DRAIN`] past the child's exit, it fails every pending request
//!   and sends exactly one [`Event::Exited`];
//! - the writer owns stdin and writes whole lines, so a caller that gives up
//!   mid-request never leaves a partial frame behind;
//! - the stderr task keeps the last [`STDERR_TAIL_LINES`] lines;
//! - the supervisor owns the [`Child`], kills it on request (client dropped,
//!   `close` grace over, stdout framing lost) and publishes its exit status.
//!   The child leads a process group of its own (Unix), and once it is gone,
//!   however it ended, the supervisor ends what it left running (module
//!   `tree`).

use crate::event::{Event, ExitInfo, NoModelCause, PromptStatus, UiAnswer};
use crate::frame::{FrameDecoder, FrameError, MAX_FRAME_BYTES};
use crate::tree::Tree;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// Longest prompt text [`RpcClient::prompt`] sends: one stdin frame stays
/// within [`MAX_FRAME_BYTES`], with room for the JSON envelope.
pub const MAX_PROMPT_BYTES: usize = MAX_FRAME_BYTES - 4096;

/// Default [`SpawnConfig::startup_timeout`].
pub const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(60);

/// Events the channel holds before the reader's backlog takes over.
const EVENT_CAPACITY: usize = 256;
/// Lines queued for the writer.
const WRITE_QUEUE: usize = 64;
/// Undelivered event bytes the reader holds before it stops the child; the
/// same limit omp puts on its own undelivered output. It counts the frames'
/// size on the wire: the decoded `serde_json::Value`s take a multiple of that
/// on the heap, and the events already in the channel come on top.
pub(crate) const MAX_BACKLOG_BYTES: usize = 128 * 1024 * 1024;
const STDERR_TAIL_LINES: usize = 20;
const STDERR_LINE_BYTES: usize = 4096;
/// Time the child gets to exit after closing stdout before it is killed.
const EXIT_WAIT: Duration = Duration::from_secs(5);
/// Time stdout gets to reach end of file once the child exited (a descendant
/// can hold it open).
const STDOUT_DRAIN: Duration = Duration::from_secs(1);
/// The same for stderr.
const STDERR_DRAIN: Duration = Duration::from_secs(1);
/// Longest the exit of a killed child takes to be reported: its output
/// drained.
pub(crate) const EXIT_DRAIN: Duration = STDOUT_DRAIN.saturating_add(STDERR_DRAIN);
const PAGE_LIMIT: u64 = 100;
const STALE_CURSOR_RESTARTS: usize = 3;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// How to start one omp child. `env` is the child's whole environment (see
/// [`crate::ProfileDir::child_env`]) but for the variable that marks its
/// processes (module `tree`); nothing else is inherited. Take the remaining
/// fields from [`Default`] (`..Default::default()`).
#[derive(Clone)]
pub struct SpawnConfig {
    pub binary: PathBuf,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    pub cwd: PathBuf,
    /// Longest [`RpcClient::spawn`] waits for `ready` and the answer to
    /// `negotiate_protocol`, together.
    pub startup_timeout: Duration,
}

impl std::fmt::Debug for SpawnConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpawnConfig")
            .field("binary", &self.binary)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("startup_timeout", &self.startup_timeout)
            .finish_non_exhaustive()
    }
}

impl Default for SpawnConfig {
    fn default() -> Self {
        Self {
            binary: PathBuf::new(),
            args: Vec::new(),
            env: Vec::new(),
            cwd: PathBuf::new(),
            startup_timeout: DEFAULT_STARTUP_TIMEOUT,
        }
    }
}

/// How a prompt sent while a turn runs is queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamingBehavior {
    Steer,
    FollowUp,
}

impl StreamingBehavior {
    fn as_str(self) -> &'static str {
        match self {
            Self::Steer => "steer",
            Self::FollowUp => "followUp",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RpcError {
    #[error("could not start omp: {0}")]
    Spawn(io::Error),
    #[error("omp sent no ready frame advertising protocol v2")]
    NoReady,
    #[error("omp refused the command: {message}")]
    Command {
        code: Option<String>,
        message: String,
    },
    #[error("omp exited ({})", exit_status(.0))]
    Exited(ExitInfo),
    #[error(transparent)]
    Frame(#[from] FrameError),
}

impl RpcError {
    /// Whether the child exited because the profile has no usable model
    /// ([`ExitInfo::no_model`]): nothing that needs an RPC child works until
    /// a provider is signed in or a model is added.
    pub fn no_model(&self) -> bool {
        self.no_model_cause().is_some()
    }

    /// Why, when [`RpcError::no_model`].
    pub fn no_model_cause(&self) -> Option<NoModelCause> {
        match self {
            RpcError::Exited(info) => info.no_model_cause(),
            _ => None,
        }
    }
}

fn exit_status(info: &ExitInfo) -> String {
    match info.status {
        Some(code) => format!("status {code}"),
        None => "terminated by a signal".to_owned(),
    }
}

/// One `omp --mode rpc-ui` child. Dropping the client kills the child.
pub struct RpcClient {
    shared: Arc<Shared>,
    writer: mpsc::Sender<Outgoing>,
    /// Shared with the supervisor, which ends it.
    tree: Arc<Tree>,
}

enum Outgoing {
    Line(Vec<u8>),
    /// Close stdin once the lines queued before it are written.
    Close,
}

type Reply = Result<Value, RpcError>;

#[derive(Default)]
struct Pending {
    waiters: HashMap<String, oneshot::Sender<Reply>>,
    /// Set when stdout has closed: later requests fail at once.
    closed: bool,
}

#[derive(Clone, Copy)]
enum Proc {
    Running,
    Exited(Option<i32>),
}

struct Shared {
    pending: Mutex<Pending>,
    /// Requests omp may still wait on: answered or cancelled ones are gone.
    open_dialogs: Mutex<HashSet<String>>,
    stderr_tail: Mutex<VecDeque<String>>,
    next_id: AtomicU64,
    /// Asks the supervisor to kill the child (a permit is kept until it
    /// listens).
    kill: Notify,
    proc: watch::Receiver<Proc>,
    /// Published by the reader once stdout has closed and the child exited.
    exit: watch::Sender<Option<ExitInfo>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    fn new(proc: watch::Receiver<Proc>) -> Self {
        Self {
            pending: Mutex::default(),
            open_dialogs: Mutex::default(),
            stderr_tail: Mutex::default(),
            next_id: AtomicU64::new(0),
            kill: Notify::new(),
            proc,
            exit: watch::Sender::new(None),
        }
    }

    fn register(&self, id: &str) -> Result<oneshot::Receiver<Reply>, RpcError> {
        let mut pending = lock(&self.pending);
        if pending.closed {
            drop(pending);
            return Err(RpcError::Exited(self.exit_so_far()));
        }
        let (tx, rx) = oneshot::channel();
        pending.waiters.insert(id.to_owned(), tx);
        Ok(rx)
    }

    async fn exit_info(&self) -> ExitInfo {
        let mut exit = self.exit.subscribe();
        let info = exit
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|info| info.clone());
        info.expect("the sender lives in Shared, so wait_for returns only once it is set")
    }

    /// The published exit, or what is known of it while the reader is still
    /// collecting it (`status` is `None` until the child has exited).
    fn exit_so_far(&self) -> ExitInfo {
        if let Some(info) = self.exit.borrow().clone() {
            return info;
        }
        let status = match *self.proc.borrow() {
            Proc::Exited(code) => code,
            Proc::Running => None,
        };
        ExitInfo {
            status,
            stderr_tail: self.stderr_tail(),
        }
    }

    fn stderr_tail(&self) -> Vec<String> {
        lock(&self.stderr_tail).iter().cloned().collect()
    }
}

/// Removes a request's waiter when the request ends or its caller gives up.
struct Waiter<'a> {
    shared: &'a Shared,
    id: String,
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        lock(&self.shared.pending).waiters.remove(&self.id);
    }
}

enum Startup {
    Ready(Value),
    Broken,
}

impl RpcClient {
    /// Starts the child, waits for its `ready` frame and negotiates protocol
    /// v2, within `cfg.startup_timeout`. Events, including any sent before
    /// this returns, arrive on the receiver; [`Event::Exited`] is always the
    /// last one.
    pub async fn spawn(cfg: SpawnConfig) -> Result<(RpcClient, mpsc::Receiver<Event>), RpcError> {
        let mut tree = Tree::new();
        let (mark, value) = tree.env();
        let mut command = Command::new(&cfg.binary);
        command
            .args(&cfg.args)
            .env_clear()
            .envs(cfg.env.iter().map(|(k, v)| (k, v)))
            .env(mark, value)
            .current_dir(&cfg.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);
        let mut child = command.spawn().map_err(RpcError::Spawn)?;
        tree.lead(child.id());
        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");

        let (proc_tx, proc_rx) = watch::channel(Proc::Running);
        let shared = Arc::new(Shared::new(proc_rx));
        let tree = Arc::new(tree);
        tokio::spawn(supervise(
            child,
            Arc::clone(&shared),
            proc_tx,
            Arc::clone(&tree),
        ));
        let stderr_task = tokio::spawn(read_stderr(stderr, Arc::clone(&shared)));
        let (events, events_rx) = mpsc::channel(EVENT_CAPACITY);
        let (ready_tx, ready_rx) = oneshot::channel();
        let reader = Reader::new(Arc::clone(&shared), events, Some(ready_tx));
        tokio::spawn(reader.run(stdout, stderr_task));
        let (writer, queue) = mpsc::channel(WRITE_QUEUE);
        tokio::spawn(write_stdin(stdin, queue, Arc::clone(&shared)));
        // From here on, returning early drops the client, which kills the child.
        let client = RpcClient {
            shared,
            writer,
            tree,
        };

        let startup = async {
            match ready_rx.await {
                Ok(Startup::Ready(ready)) if advertises_v2(&ready) => {}
                Ok(_) => return Err(RpcError::NoReady),
                Err(_) => return Err(RpcError::Exited(client.shared.exit_info().await)),
            }
            client
                .request("negotiate_protocol", json!({ "protocolVersion": 2 }))
                .await
                .map(drop)
        };
        let failure = match tokio::time::timeout(cfg.startup_timeout, startup).await {
            Ok(Ok(())) => return Ok((client, events_rx)),
            Ok(Err(err)) => err,
            // Also ends a dialog an extension opened while omp starts, which
            // nobody could answer yet.
            Err(_) => match client.shared.exit.borrow().clone() {
                Some(info) => RpcError::Exited(info),
                None => RpcError::NoReady,
            },
        };
        // The child is gone when this returns, so whatever it held (a session
        // lease) is free again.
        client.close_shared(Duration::ZERO).await;
        Err(failure)
    }

    /// Sends `{"type": command, ...params}` with a fresh `id` and waits for
    /// the response carrying that `id`; returns its `data` (`null` when
    /// absent). `params` must be a JSON object or `null`.
    pub async fn request(&self, command: &str, params: Value) -> Result<Value, RpcError> {
        let id = format!(
            "req-{}",
            self.shared.next_id.fetch_add(1, Ordering::Relaxed)
        );
        let mut frame = match params {
            Value::Object(map) => map,
            Value::Null => Map::new(),
            _ => return Err(invalid("command parameters must be a JSON object")),
        };
        frame.insert("id".to_owned(), Value::String(id.clone()));
        frame.insert("type".to_owned(), Value::String(command.to_owned()));
        let line = encode(&Value::Object(frame))?;
        let permit = self.reserve().await?;
        let reply = self.shared.register(&id)?;
        let _waiter = Waiter {
            shared: &self.shared,
            id,
        };
        permit.send(Outgoing::Line(line));
        reply
            .await
            .unwrap_or_else(|_| Err(RpcError::Exited(self.shared.exit_so_far())))
    }

    /// The whole transcript, walked through `get_messages_page`. A walk the
    /// server reports `stale_cursor` for starts again from the first page, at
    /// most [`STALE_CURSOR_RESTARTS`] times; `session_busy` is returned as is.
    pub async fn messages(&self) -> Result<Vec<Value>, RpcError> {
        let mut restarts = 0;
        'walk: loop {
            let mut messages = Vec::new();
            let mut cursor = None;
            loop {
                let mut params = json!({ "limit": PAGE_LIMIT });
                if let Some(cursor) = cursor.take() {
                    params["cursor"] = Value::String(cursor);
                }
                let page = match self.request("get_messages_page", params).await {
                    Ok(page) => page,
                    Err(RpcError::Command {
                        code: Some(code), ..
                    }) if code == "stale_cursor" && restarts < STALE_CURSOR_RESTARTS => {
                        restarts += 1;
                        continue 'walk;
                    }
                    Err(err) => return Err(err),
                };
                let Value::Object(mut page) = page else {
                    return Err(invalid("get_messages_page returned no page"));
                };
                match page.remove("messages") {
                    Some(Value::Array(page_messages)) => messages.extend(page_messages),
                    _ => return Err(invalid("get_messages_page returned no messages")),
                }
                match page.remove("nextCursor") {
                    Some(Value::String(next)) => cursor = Some(next),
                    _ => return Ok(messages),
                }
            }
        }
    }

    /// Sends a prompt; `behavior` queues it into a running turn. Text longer
    /// than [`MAX_PROMPT_BYTES`] is refused before anything is written. The
    /// prompt's completion arrives as [`Event::PromptResult`].
    pub async fn prompt(
        &self,
        message: &str,
        behavior: Option<StreamingBehavior>,
    ) -> Result<(), RpcError> {
        if message.len() > MAX_PROMPT_BYTES {
            return Err(FrameError::TooLarge.into());
        }
        let mut params = json!({ "message": message });
        if let Some(behavior) = behavior {
            params["streamingBehavior"] = json!(behavior.as_str());
        }
        self.request("prompt", params).await.map(drop)
    }

    pub async fn abort(&self) -> Result<(), RpcError> {
        self.request("abort", Value::Null).await.map(drop)
    }

    /// Answers UI request `request_id`. Writes nothing, and returns `Ok`, when
    /// omp cancelled the request, it was answered already, or it takes no
    /// answer (see [`crate::UiRequest::expects_answer`]).
    pub async fn answer_ui(&self, request_id: &str, answer: UiAnswer) -> Result<(), RpcError> {
        let (key, value) = match answer {
            UiAnswer::Value(value) => ("value", Value::String(value)),
            UiAnswer::Confirmed(confirmed) => ("confirmed", Value::Bool(confirmed)),
            UiAnswer::Cancelled => ("cancelled", Value::Bool(true)),
            UiAnswer::Data(data) => ("data", Value::Object(data)),
            UiAnswer::Ask(answers) => ("answers", json!(answers)),
        };
        let line =
            encode(&json!({ "type": "extension_ui_response", "id": request_id, key: value }))?;
        // Capacity first: once the request is claimed nothing awaits, so a
        // caller giving up cannot lose the answer.
        let permit = self.reserve().await?;
        if !lock(&self.shared.open_dialogs).remove(request_id) {
            return Ok(());
        }
        permit.send(Outgoing::Line(line));
        Ok(())
    }

    /// Whether a command this child started still runs: one omp put in a
    /// session of its own, as it does for each command of its bash tool and
    /// so for one left in the background (module `tree`). Closing the child
    /// kills it. Reads `/proc` off the async threads; Linux only, `false`
    /// elsewhere.
    pub async fn runs_commands(&self) -> bool {
        let tree = Arc::clone(&self.tree);
        tokio::task::spawn_blocking(move || tree.runs_commands())
            .await
            .unwrap_or(false)
    }

    /// Closes stdin, gives the child `grace` to exit, then kills it. Takes a
    /// shared reference, so a client held in an `Arc` closes gracefully too;
    /// requests made meanwhile fail with [`RpcError::Exited`] once the child
    /// is gone.
    pub async fn close_shared(&self, grace: Duration) -> ExitInfo {
        let graceful = async {
            let _ = self.writer.send(Outgoing::Close).await;
            let mut proc = self.shared.proc.clone();
            let _ = proc.wait_for(|p| matches!(p, Proc::Exited(_))).await;
        };
        if tokio::time::timeout(grace, graceful).await.is_err() {
            self.shared.kill.notify_one();
        }
        self.shared.exit_info().await
    }

    /// [`close_shared`](Self::close_shared), consuming the client.
    pub async fn close(self, grace: Duration) -> ExitInfo {
        self.close_shared(grace).await
    }

    async fn reserve(&self) -> Result<mpsc::Permit<'_, Outgoing>, RpcError> {
        match self.writer.reserve().await {
            Ok(permit) => Ok(permit),
            // The writer stops after `Close` or a failed write; either way the
            // child is on its way out.
            Err(_) => Err(RpcError::Exited(self.shared.exit_info().await)),
        }
    }
}

impl Drop for RpcClient {
    fn drop(&mut self) {
        self.shared.kill.notify_one();
    }
}

fn advertises_v2(ready: &Value) -> bool {
    ready
        .get("supportedProtocolVersions")
        .and_then(Value::as_array)
        .is_some_and(|versions| versions.iter().any(|v| v.as_u64() == Some(2)))
}

fn encode(frame: &Value) -> Result<Vec<u8>, RpcError> {
    let mut line = serde_json::to_vec(frame).map_err(FrameError::Json)?;
    line.push(b'\n');
    if line.len() > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge.into());
    }
    Ok(line)
}

fn invalid(message: &str) -> RpcError {
    FrameError::Json(<serde_json::Error as serde::de::Error>::custom(message)).into()
}

fn reply(mut frame: Value) -> Reply {
    if frame.get("success").and_then(Value::as_bool) == Some(true) {
        return Ok(frame
            .get_mut("data")
            .map(Value::take)
            .unwrap_or(Value::Null));
    }
    Err(RpcError::Command {
        code: frame.get("code").and_then(Value::as_str).map(str::to_owned),
        message: frame
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("command failed")
            .to_owned(),
    })
}

fn is_json(bytes: &[u8]) -> bool {
    serde_json::from_slice::<serde::de::IgnoredAny>(bytes).is_ok()
}

async fn supervise(
    mut child: Child,
    shared: Arc<Shared>,
    proc: watch::Sender<Proc>,
    tree: Arc<Tree>,
) {
    // Ends the tree however this task ends, a runtime that drops it included.
    let tree = TreeGuard(Some(tree));
    let status = tokio::select! {
        status = child.wait() => status,
        () = shared.kill.notified() => {
            tree.kill_group();
            // Fails only when the child is gone already, which wait() reports.
            let _ = child.start_kill();
            child.wait().await
        }
    };
    // The child is gone: what it started goes too, before anyone hears of
    // the exit.
    tree.end().await;
    proc.send_replace(Proc::Exited(status.ok().and_then(|s| s.code())));
}

/// A child's [`Tree`], ended when the guard goes unless [`TreeGuard::end`]
/// ended it.
struct TreeGuard(Option<Arc<Tree>>);

impl TreeGuard {
    fn kill_group(&self) {
        if let Some(tree) = &self.0 {
            tree.kill_group();
        }
    }

    /// Ends the tree off the async threads (it reads `/proc`).
    async fn end(mut self) {
        let Some(tree) = self.0.as_ref().map(Arc::clone) else {
            return;
        };
        if tokio::task::spawn_blocking(move || tree.end())
            .await
            .is_ok()
        {
            self.0 = None;
        }
    }
}

impl Drop for TreeGuard {
    fn drop(&mut self) {
        if let Some(tree) = self.0.take() {
            tree.end();
        }
    }
}

async fn write_stdin(
    mut stdin: ChildStdin,
    mut queue: mpsc::Receiver<Outgoing>,
    shared: Arc<Shared>,
) {
    while let Some(Outgoing::Line(line)) = queue.recv().await {
        if stdin.write_all(&line).await.is_err() {
            // The child stopped reading its commands: it cannot be driven any more.
            shared.kill.notify_one();
            return;
        }
    }
    // `Close`, or the client is gone: dropping stdin closes the pipe.
}

async fn read_stderr(stderr: ChildStderr, shared: Arc<Shared>) {
    let mut lines = LineReader::new(stderr, STDERR_LINE_BYTES);
    while let Ok(Some(line)) = lines.next_line().await {
        let text = String::from_utf8_lossy(&line.bytes);
        let text = text.strip_suffix('\r').unwrap_or(&text).to_owned();
        let mut tail = lock(&shared.stderr_tail);
        if tail.len() == STDERR_TAIL_LINES {
            tail.pop_front();
        }
        tail.push_back(text);
    }
}

/// The child's exit code once it has exited; a child that outlives its
/// stdout by [`EXIT_WAIT`] is killed.
async fn wait_exit(shared: &Shared) -> Option<i32> {
    let mut proc = shared.proc.clone();
    let exited = |p: &Proc| matches!(p, Proc::Exited(_));
    if tokio::time::timeout(EXIT_WAIT, proc.wait_for(exited))
        .await
        .is_err()
    {
        shared.kill.notify_one();
    }
    match proc.wait_for(exited).await.map(|p| *p) {
        Ok(Proc::Exited(code)) => code,
        _ => None,
    }
}

/// What one turn of the reader loop produced.
enum Step {
    Delivered,
    ConsumerGone,
    ChildExited,
    Line(Line),
    Eof,
}

/// Stdout side of one child.
struct Reader {
    shared: Arc<Shared>,
    events: mpsc::Sender<Event>,
    /// False once the receiver is gone; events are dropped from then on.
    listening: bool,
    /// Events the channel could not take yet, oldest first.
    backlog: Backlog,
    ready: Option<oneshot::Sender<Startup>>,
    /// The child lost its framing or outran the consumer and is being killed.
    stopping: bool,
}

struct Queued {
    event: Event,
    /// Approximate memory held: the frame's size on the wire.
    bytes: usize,
}

impl Reader {
    fn new(
        shared: Arc<Shared>,
        events: mpsc::Sender<Event>,
        ready: Option<oneshot::Sender<Startup>>,
    ) -> Self {
        Self {
            shared,
            events,
            listening: true,
            backlog: Backlog::default(),
            ready,
            stopping: false,
        }
    }

    async fn run(mut self, stdout: ChildStdout, stderr_task: JoinHandle<()>) {
        let mut lines = LineReader::new(stdout, MAX_FRAME_BYTES);
        let mut decoder = FrameDecoder::new();
        // Whether the decoder holds the start of a chunk sequence.
        let mut assembling = false;
        // Wire size of the frame being decoded (chunks add up).
        let mut frame_bytes = 0;
        let mut proc = self.shared.proc.clone();
        // Once the child has exited, stdout gets until then to close.
        let mut drain_until: Option<Instant> = None;
        loop {
            let step = tokio::select! {
                biased;
                permit = self.events.reserve(), if !self.backlog.is_empty() => match permit {
                    Ok(permit) => {
                        if let Some(event) = self.backlog.pop_front() {
                            permit.send(event);
                        }
                        Step::Delivered
                    }
                    Err(_) => Step::ConsumerGone,
                },
                line = lines.next_line() => match line {
                    Ok(Some(line)) => Step::Line(line),
                    Ok(None) | Err(_) => Step::Eof,
                },
                _ = proc.wait_for(|p| matches!(p, Proc::Exited(_))), if drain_until.is_none() => {
                    Step::ChildExited
                }
                () = tokio::time::sleep_until(drain_until.unwrap_or_else(Instant::now)),
                    if drain_until.is_some() => Step::Eof,
            };
            match step {
                Step::Delivered => {}
                Step::ConsumerGone => self.stop_listening(),
                Step::ChildExited => drain_until = Some(Instant::now() + STDOUT_DRAIN),
                Step::Line(line) => {
                    frame_bytes += line.bytes.len() + 1;
                    let decoded = if line.truncated {
                        Err(FrameError::TooLarge)
                    } else {
                        decoder.push_line(&line.bytes)
                    };
                    match decoded {
                        Ok(None) => {
                            // A blank line, or a chunk of an unfinished sequence.
                            assembling |= !line.bytes.iter().all(u8::is_ascii_whitespace);
                            continue;
                        }
                        Ok(Some(frame)) => self.route(frame, frame_bytes),
                        Err(FrameError::Json(_)) if !assembling && !is_json(&line.bytes) => {
                            self.stray_line(frame_bytes);
                        }
                        Err(err) => self.desync(&err),
                    }
                    assembling = false;
                    frame_bytes = 0;
                }
                Step::Eof => break,
            }
        }
        drop(lines);
        self.finish(stderr_task).await;
    }

    fn route(&mut self, frame: Value, bytes: usize) {
        let ty = frame.get("type").and_then(Value::as_str);
        let (is_response, is_ready) = (ty == Some("response"), ty == Some("ready"));
        if is_response {
            self.respond(frame, bytes);
        } else if is_ready && let Some(ready) = self.ready.take() {
            let _ = ready.send(Startup::Ready(frame));
        } else {
            let event = Event::from_frame(frame);
            // Registered before the consumer can see the request, cleared
            // before it can see the cancel.
            match &event {
                Event::UiRequest(req) if req.expects_answer() => {
                    lock(&self.shared.open_dialogs).insert(req.id.clone());
                }
                Event::UiCancel { target_id } => {
                    lock(&self.shared.open_dialogs).remove(target_id);
                }
                _ => {}
            }
            self.emit(event, bytes);
        }
    }

    fn respond(&mut self, frame: Value, bytes: usize) {
        let id = frame.get("id").and_then(Value::as_str).map(str::to_owned);
        // A prompt finished without the agent gets no prompt_result frame.
        let finished_locally = matches!(
            frame.get("command").and_then(Value::as_str),
            Some("prompt" | "abort_and_prompt")
        ) && frame.pointer("/data/agentInvoked")
            == Some(&Value::Bool(false));
        let waiter = id
            .as_deref()
            .and_then(|id| lock(&self.shared.pending).waiters.remove(id));
        match waiter {
            Some(waiter) => {
                let _ = waiter.send(reply(frame));
            }
            // Nobody waits: the caller gave up, or omp answered twice.
            None => self.emit(Event::Unknown(frame), bytes),
        }
        if finished_locally {
            let completed = Event::PromptResult {
                id,
                status: PromptStatus::Completed,
                error: None,
            };
            self.emit(completed, 0);
        }
    }

    /// A line that is not JSON at all, outside a chunk sequence: a stray print
    /// on omp's stdout, not a frame. Reported, then skipped.
    fn stray_line(&mut self, bytes: usize) {
        let notice = Event::Notice {
            level: "warning".to_owned(),
            message: format!(
                "omp wrote a stdout line that is not JSON ({bytes} bytes); ignored it"
            ),
        };
        self.emit(notice, bytes);
    }

    /// Stdout lost its framing: an over-long line or a broken chunk sequence
    /// may have swallowed a response, so the child is killed and every
    /// pending request fails instead of waiting forever.
    fn desync(&mut self, err: &FrameError) {
        if let Some(ready) = self.ready.take() {
            let _ = ready.send(Startup::Broken);
        }
        self.stop_child(format!("omp's stdout lost its framing ({err}); stopped it"));
    }

    fn stop_child(&mut self, message: String) {
        if self.stopping {
            return;
        }
        self.stopping = true;
        self.shared.kill.notify_one();
        let notice = Event::Notice {
            level: "error".to_owned(),
            message,
        };
        self.emit(notice, 0);
    }

    fn emit(&mut self, event: Event, bytes: usize) {
        if !self.listening {
            return;
        }
        let event = if self.backlog.is_empty() {
            match self.events.try_send(event) {
                Ok(()) => return,
                Err(TrySendError::Full(event)) => event,
                Err(TrySendError::Closed(_)) => {
                    self.stop_listening();
                    return;
                }
            }
        } else {
            event
        };
        self.queue(event, bytes);
    }

    fn queue(&mut self, event: Event, bytes: usize) {
        if self.backlog.push(event, bytes) {
            self.stop_child(format!(
                "the event consumer fell more than {MAX_BACKLOG_BYTES} bytes behind; stopped omp"
            ));
        }
    }

    fn stop_listening(&mut self) {
        self.listening = false;
        self.backlog.clear();
    }

    async fn finish(mut self, mut stderr_task: JoinHandle<()>) {
        // Stdout closed before ready: spawn reports the exit.
        self.ready = None;
        // Requests from now on fail at once; the ones already waiting get the
        // final exit below.
        lock(&self.shared.pending).closed = true;
        let status = wait_exit(&self.shared).await;
        if tokio::time::timeout(STDERR_DRAIN, &mut stderr_task)
            .await
            .is_err()
        {
            stderr_task.abort();
        }
        let info = ExitInfo {
            status,
            stderr_tail: self.shared.stderr_tail(),
        };
        self.shared.exit.send_replace(Some(info.clone()));
        let waiters = std::mem::take(&mut lock(&self.shared.pending).waiters);
        for waiter in waiters.into_values() {
            let _ = waiter.send(Err(RpcError::Exited(info.clone())));
        }
        self.emit(Event::Exited(info), 0);
        while let Some(event) = self.backlog.pop_front() {
            let Ok(permit) = self.events.reserve().await else {
                break;
            };
            permit.send(event);
        }
    }
}

/// Events a consumer has not taken yet, oldest first, with their approximate
/// size. Consecutive deltas of one content block merge; nothing else is ever
/// dropped. Shared by the client's reader and the host's event pump.
#[derive(Default)]
pub(crate) struct Backlog {
    items: VecDeque<Queued>,
    bytes: usize,
}

impl Backlog {
    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub(crate) fn pop_front(&mut self) -> Option<Event> {
        let queued = self.items.pop_front()?;
        self.bytes -= queued.bytes;
        Some(queued.event)
    }

    /// Queues `event` (`bytes` approximates its size), merging it into the
    /// last one when both are deltas of one block. True when the backlog now
    /// holds more than [`MAX_BACKLOG_BYTES`].
    pub(crate) fn push(&mut self, event: Event, bytes: usize) -> bool {
        self.push_capped(event, bytes, MAX_BACKLOG_BYTES)
    }

    pub(crate) fn push_capped(&mut self, event: Event, bytes: usize, cap: usize) -> bool {
        let unmerged = match (self.items.back_mut(), event) {
            (Some(last), Event::Agent { kind, raw }) => match &mut last.event {
                Event::Agent { raw: prev, .. } if same_block(prev, &raw) => {
                    let carried = merge_delta(prev, raw);
                    self.bytes = self.bytes - last.bytes + bytes + carried;
                    last.bytes = bytes + carried;
                    None
                }
                _ => Some(Event::Agent { kind, raw }),
            },
            (_, event) => Some(event),
        };
        if let Some(event) = unmerged {
            self.bytes += bytes;
            self.items.push_back(Queued { event, bytes });
        }
        self.bytes > cap
    }

    pub(crate) fn clear(&mut self) {
        self.items.clear();
        self.bytes = 0;
    }

    #[cfg(test)]
    fn iter(&self) -> impl Iterator<Item = &Event> {
        self.items.iter().map(|q| &q.event)
    }
}

/// Text, thinking or tool-call deltas of the same content block of the same
/// message: consecutive ones merge, as omp itself merges them under
/// backpressure.
fn same_block(prev: &Value, next: &Value) -> bool {
    fn key(frame: &Value) -> Option<(Option<&Value>, Option<&Value>, &str)> {
        if frame.get("type")?.as_str()? != "message_update" {
            return None;
        }
        let event = frame.get("assistantMessageEvent")?;
        let kind = event.get("type")?.as_str()?;
        let is_delta = matches!(kind, "text_delta" | "thinking_delta" | "toolcall_delta");
        if !is_delta || !event.get("delta")?.is_string() {
            return None;
        }
        Some((frame.get("messageId"), event.get("contentIndex"), kind))
    }
    matches!((key(prev), key(next)), (Some(a), Some(b)) if a == b)
}

/// Replaces `prev` by `next` with the two deltas concatenated; `next` keeps
/// its own (newest) snapshots. Returns the length of the text carried over.
fn merge_delta(prev: &mut Value, mut next: Value) -> usize {
    let mut text = take_delta(prev);
    let carried = text.len();
    text.push_str(&take_delta(&mut next));
    next["assistantMessageEvent"]["delta"] = Value::String(text);
    *prev = next;
    carried
}

fn take_delta(frame: &mut Value) -> String {
    match frame
        .pointer_mut("/assistantMessageEvent/delta")
        .map(Value::take)
    {
        Some(Value::String(text)) => text,
        _ => String::new(),
    }
}

struct Line {
    bytes: Vec<u8>,
    /// The line was longer than the limit; `bytes` holds its start.
    truncated: bool,
}

/// Splits a pipe into lines while holding at most `max` bytes of a line.
struct LineReader<R> {
    inner: BufReader<R>,
    buf: Vec<u8>,
    max: usize,
    truncated: bool,
}

impl<R: AsyncRead + Unpin> LineReader<R> {
    fn new(inner: R, max: usize) -> Self {
        Self {
            inner: BufReader::with_capacity(64 * 1024, inner),
            buf: Vec::new(),
            max,
            truncated: false,
        }
    }

    /// The next line without its `\n`, or `None` at end of file. Cancel-safe:
    /// a partly read line stays buffered here.
    async fn next_line(&mut self) -> io::Result<Option<Line>> {
        loop {
            let chunk = self.inner.fill_buf().await?;
            if chunk.is_empty() {
                if self.buf.is_empty() && !self.truncated {
                    return Ok(None);
                }
                return Ok(Some(self.take()));
            }
            let newline = chunk.iter().position(|&b| b == b'\n');
            let part = &chunk[..newline.unwrap_or(chunk.len())];
            let room = self.max - self.buf.len();
            if part.len() > room {
                self.buf.extend_from_slice(&part[..room]);
                self.truncated = true;
            } else {
                self.buf.extend_from_slice(part);
            }
            let used = newline.map_or(chunk.len(), |i| i + 1);
            self.inner.consume(used);
            if newline.is_some() {
                return Ok(Some(self.take()));
            }
        }
    }

    fn take(&mut self) -> Line {
        Line {
            bytes: std::mem::take(&mut self.buf),
            truncated: std::mem::replace(&mut self.truncated, false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(seq: u64) -> Event {
        Event::Agent {
            kind: "queue_update".to_owned(),
            raw: json!({ "type": "queue_update", "seq": seq }),
        }
    }

    #[tokio::test]
    async fn backlog_over_the_cap_stops_the_child_once() {
        let (_proc, proc_rx) = watch::channel(Proc::Running);
        let shared = Arc::new(Shared::new(proc_rx));
        let (events, mut rx) = mpsc::channel(1);
        let mut reader = Reader::new(Arc::clone(&shared), events, None);
        // Byte estimates stand in for large frames: the channel takes frame
        // 0, frames 1 and 2 fill the backlog to the cap, frame 3 goes past it.
        for seq in 0..5 {
            reader.emit(agent(seq), MAX_BACKLOG_BYTES / 2);
        }

        tokio::time::timeout(Duration::from_secs(1), shared.kill.notified())
            .await
            .expect("the child is killed");
        assert_eq!(rx.try_recv().ok(), Some(agent(0)));
        let queued: Vec<&Event> = reader.backlog.iter().collect();
        assert!(
            matches!(
                &queued[..],
                [a1, a2, a3, Event::Notice { level, .. }, a4]
                    if **a1 == agent(1) && **a2 == agent(2) && **a3 == agent(3)
                        && **a4 == agent(4) && level == "error"
            ),
            "{queued:?}"
        );
    }
}
