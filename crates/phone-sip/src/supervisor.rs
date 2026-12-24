//! Runs baresip as a supervised child and owns its `ctrl_tcp` connection.
//!
//! One task owns the child, the TCP stream and the pending-command table. Commands arrive over
//! an `mpsc`; answers go back over per-command `oneshot`s, so there is no lock on the hot path.
//!
//! "Ready" is a successful TCP connect to the app-chosen `127.0.0.1:<port>` within
//! [`Timing::ready_timeout`] (baresip 1.1.0 prints no ready line). The `accounts` file is kept
//! empty; every account, password included, is sent with `uanew` after each (re)start.

use std::collections::{HashSet, VecDeque};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use phone_core::{Scrubber, Secret};
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio::process::{Child, Command as ProcessCommand};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::binary::BaresipBinary;
use crate::control::{Channel, ControlError, Kind, Pending, Response};
use crate::profile::{AccountLine, PrivateProfile, pick_loopback_port};
use crate::protocol::{CallId, Command, EncodeError, SipEvent, encode_command};

/// Lines kept from the child's stdout and stderr.
const TAIL_LINES: usize = 200;
/// Longest stored line; the rest of a longer line is dropped (never split, so a secret cannot
/// straddle two stored lines).
const TAIL_LINE_BYTES: usize = 4096;
const EVENT_QUEUE: usize = 256;
/// Events waiting for a slow consumer: past this, non-critical events are dropped.
const EVENT_SOFT_CAP: usize = 1024;
/// Past this the consumer is considered dead and every event is dropped.
const EVENT_HARD_CAP: usize = 16 * 1024;
const COMMAND_QUEUE: usize = 32;
const SHUTDOWN_WAIT: Duration = Duration::from_secs(10);

/// Starts `cmd` so that baresip ends with the app, however the app ends.
///
/// On Linux the kernel is asked to send `SIGKILL` when the parent dies. "Parent" is the *thread*
/// that forked, and tokio threads end while the app runs (`block_in_place`, idle blocking-pool
/// threads), so the fork is done by one thread that lives as long as the process.
#[cfg(target_os = "linux")]
fn spawn_tied_to_the_app(mut cmd: ProcessCommand) -> std::io::Result<Child> {
    use std::sync::OnceLock;
    use std::sync::mpsc::{Sender, channel, sync_channel};

    type Job = Box<dyn FnOnce() + Send>;
    static SPAWNER: OnceLock<Sender<Job>> = OnceLock::new();

    let app = std::process::id() as libc::pid_t;
    // SAFETY: the closure runs in the child between fork and exec and calls only `prctl` and
    // `getppid`, which are async-signal-safe; it allocates nothing and touches no lock. The app's
    // pid is read before the fork, so a parent that died in between (the child then has a new
    // parent, and no signal is coming) fails the start instead of leaving baresip behind.
    unsafe {
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != app {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
    let jobs = SPAWNER.get_or_init(|| {
        let (tx, rx) = channel::<Job>();
        let started = std::thread::Builder::new()
            .name("phone-spawner".into())
            .spawn(move || {
                for job in rx {
                    job();
                }
            });
        if let Err(e) = started {
            log::error!("phone: cannot start the spawner thread: {e}");
        }
        tx
    });
    let runtime = tokio::runtime::Handle::current();
    let (reply, answer) = sync_channel(1);
    let job: Job = Box::new(move || {
        let _enter = runtime.enter();
        let _ = reply.send(cmd.spawn());
    });
    jobs.send(job)
        .map_err(|_| std::io::Error::other("the spawner thread is gone"))?;
    answer
        .recv()
        .map_err(|_| std::io::Error::other("the spawner thread is gone"))?
}

#[cfg(not(target_os = "linux"))]
fn spawn_tied_to_the_app(mut cmd: ProcessCommand) -> std::io::Result<Child> {
    cmd.spawn()
}

/// Timing knobs. The defaults are the product values; tests shrink them.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// Time allowed for the ctrl port to accept a connection after spawn.
    pub ready_timeout: Duration,
    /// Time allowed for an answer to a command.
    pub command_timeout: Duration,
    /// First restart delay; doubles per consecutive failure.
    pub backoff_base: Duration,
    pub backoff_max: Duration,
    /// Continuous running time after which the failure count starts over.
    pub stable_after: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            ready_timeout: Duration::from_secs(5),
            command_timeout: Duration::from_secs(10),
            backoff_base: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            stable_after: Duration::from_secs(300),
        }
    }
}

impl Timing {
    /// Delay before restart number `attempt` (1-based): `base * 2^(attempt-1)`, capped.
    pub fn backoff(&self, attempt: u32) -> Duration {
        let shift = attempt.saturating_sub(1).min(20);
        self.backoff_base
            .saturating_mul(1u32 << shift)
            .min(self.backoff_max)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineState {
    Starting,
    Running,
    /// The child is down; `attempt` counts consecutive failures, the next start is at `until`.
    Restarting {
        attempt: u32,
        until: Instant,
    },
    /// baresip cannot be started at all (spawn or profile error); the supervisor has stopped.
    Failed(String),
}

type Tail = Arc<Mutex<VecDeque<String>>>;

/// Event delivery that never blocks the supervisor: events go to an unbounded queue drained by
/// a forwarding task into the consumer's bounded channel. If the consumer stops reading, the
/// backlog is capped: non-critical events (`Ringing`, `Held`, `Resumed`, `Dtmf`) are dropped
/// past [`EVENT_SOFT_CAP`], everything past [`EVENT_HARD_CAP`]. Call and registration outcomes
/// (`Incoming`, `Established`, `Closed`, `Registered`, `RegistrationFailed`) are kept below the
/// hard cap, in order.
struct EventSink {
    tx: mpsc::UnboundedSender<SipEvent>,
    queued: Arc<AtomicUsize>,
}

impl EventSink {
    fn new(out: mpsc::Sender<SipEvent>) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<SipEvent>();
        let queued = Arc::new(AtomicUsize::new(0));
        let counter = queued.clone();
        tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                let sent = out.send(ev).await;
                counter.fetch_sub(1, Ordering::Relaxed);
                if sent.is_err() {
                    break;
                }
            }
        });
        Self { tx, queued }
    }

    fn send(&self, ev: SipEvent) {
        let n = self.queued.load(Ordering::Relaxed);
        let critical = matches!(
            ev,
            SipEvent::Incoming { .. }
                | SipEvent::Established { .. }
                | SipEvent::Closed { .. }
                | SipEvent::Registered { .. }
                | SipEvent::RegistrationFailed { .. }
        );
        if n >= EVENT_HARD_CAP || (n >= EVENT_SOFT_CAP && !critical) {
            return;
        }
        self.queued.fetch_add(1, Ordering::Relaxed);
        if self.tx.send(ev).is_err() {
            self.queued.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

enum Msg {
    Command {
        cmd: Command,
        reply: oneshot::Sender<Result<Response, ControlError>>,
    },
    Shutdown {
        done: oneshot::Sender<()>,
    },
}

pub struct Supervisor;

/// Handle to a running supervisor. Dropping every clone shuts baresip down.
#[derive(Clone)]
pub struct SupervisorHandle {
    tx: mpsc::Sender<Msg>,
    tail: Tail,
}

impl Supervisor {
    /// Spawns the supervisor task on the current tokio runtime.
    pub fn start(
        bin: BaresipBinary,
        profile: PrivateProfile,
        accounts: Vec<(AccountLine, Secret)>,
        scrubber: Scrubber,
    ) -> (
        SupervisorHandle,
        mpsc::Receiver<SipEvent>,
        watch::Receiver<EngineState>,
    ) {
        Self::start_inner(bin, profile, accounts, scrubber, Timing::default())
    }

    /// Like [`start`](Self::start) with shortened timings, for tests.
    #[cfg(feature = "fake-baresip")]
    pub fn start_with_timing(
        bin: BaresipBinary,
        profile: PrivateProfile,
        accounts: Vec<(AccountLine, Secret)>,
        scrubber: Scrubber,
        timing: Timing,
    ) -> (
        SupervisorHandle,
        mpsc::Receiver<SipEvent>,
        watch::Receiver<EngineState>,
    ) {
        Self::start_inner(bin, profile, accounts, scrubber, timing)
    }

    fn start_inner(
        bin: BaresipBinary,
        profile: PrivateProfile,
        accounts: Vec<(AccountLine, Secret)>,
        mut scrubber: Scrubber,
        timing: Timing,
    ) -> (
        SupervisorHandle,
        mpsc::Receiver<SipEvent>,
        watch::Receiver<EngineState>,
    ) {
        for (_, secret) in &accounts {
            scrubber.add(secret);
        }
        let max_secret = scrubber.max_secret_len();
        let (tx, cmd_rx) = mpsc::channel(COMMAND_QUEUE);
        let (events_out, events_rx) = mpsc::channel(EVENT_QUEUE);
        let events = EventSink::new(events_out);
        let (state, state_rx) = watch::channel(EngineState::Starting);
        let tail: Tail = Arc::default();
        let actor = Actor {
            bin,
            profile,
            accounts,
            scrubber: Arc::new(scrubber),
            timing,
            cmd_rx,
            events,
            state,
            tail: tail.clone(),
            hide_len: max_secret,
            next_token: 1,
            calls: HashSet::new(),
        };
        tokio::spawn(actor.run());
        (SupervisorHandle { tx, tail }, events_rx, state_rx)
    }
}

impl SupervisorHandle {
    /// Sends one command and waits for baresip's answer (or the command timeout).
    pub async fn command(&self, cmd: Command) -> Result<Response, ControlError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Msg::Command { cmd, reply })
            .await
            .map_err(|_| ControlError::NotRunning)?;
        rx.await.unwrap_or(Err(ControlError::NotRunning))
    }

    /// Asks baresip to quit, kills it if it does not, and stops the supervisor.
    pub async fn shutdown(&self) {
        let (done, rx) = oneshot::channel();
        if self.tx.send(Msg::Shutdown { done }).await.is_ok() {
            // The supervisor's own cleanup is bounded (about 3 s); this is a backstop.
            let _ = tokio::time::timeout(SHUTDOWN_WAIT, rx).await;
        }
    }

    /// The last lines baresip printed on stdout or stderr, secrets scrubbed.
    pub fn stderr_tail(&self) -> Vec<String> {
        self.tail
            .lock()
            .map(|t| t.iter().cloned().collect())
            .unwrap_or_default()
    }
}

/// How one run of the child ended.
enum Outcome {
    Shutdown,
    /// Cannot start baresip at all.
    Fatal(String),
    /// Child down. `ran` is the time spent connected, `None` if it never became ready.
    Down {
        ran: Option<Duration>,
    },
}

struct Actor {
    bin: BaresipBinary,
    profile: PrivateProfile,
    accounts: Vec<(AccountLine, Secret)>,
    scrubber: Arc<Scrubber>,
    timing: Timing,
    cmd_rx: mpsc::Receiver<Msg>,
    events: EventSink,
    state: watch::Sender<EngineState>,
    tail: Tail,
    /// Longest registered secret, for truncating over-long output lines safely.
    hide_len: usize,
    next_token: u64,
    calls: HashSet<CallId>,
}

impl Actor {
    async fn run(mut self) {
        let mut failures: u32 = 0;
        loop {
            let _ = self.state.send(EngineState::Starting);
            match self.run_once().await {
                Outcome::Shutdown => return,
                Outcome::Fatal(msg) => {
                    let _ = self.state.send(EngineState::Failed(msg));
                    return;
                }
                Outcome::Down { ran } => {
                    if ran.is_some_and(|r| r >= self.timing.stable_after) {
                        failures = 0;
                    }
                    failures += 1;
                    let delay = self.timing.backoff(failures);
                    let _ = self.state.send(EngineState::Restarting {
                        attempt: failures,
                        until: Instant::now() + delay,
                    });
                    if self.idle(delay).await {
                        return;
                    }
                }
            }
        }
    }

    /// Waits `delay`, answering commands `NotRunning`. True if a shutdown was requested.
    async fn idle(&mut self, delay: Duration) -> bool {
        let sleep = tokio::time::sleep(delay);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                _ = &mut sleep => return false,
                msg = self.cmd_rx.recv() => {
                    if let Some(done) = reject_or_stop(msg) {
                        if let Some(done) = done {
                            let _ = done.send(());
                        }
                        return true;
                    }
                }
            }
        }
    }

    fn token(&mut self) -> u64 {
        let t = self.next_token;
        self.next_token += 1;
        t
    }

    async fn emit(&self, ev: SipEvent) {
        self.events.send(ev);
    }

    async fn run_once(&mut self) -> Outcome {
        let port = match pick_loopback_port() {
            Ok(p) => p,
            Err(e) => return Outcome::Fatal(format!("no free loopback port: {e}")),
        };
        if let Err(e) = self
            .profile
            .set_ctrl_port(port)
            .and_then(|()| self.profile.write_accounts(&[]))
        {
            return Outcome::Fatal(format!("cannot prepare the baresip profile: {e}"));
        }
        let mut child = match self.spawn_child() {
            Ok(c) => c,
            Err(e) => return Outcome::Fatal(format!("cannot start baresip: {e}")),
        };
        if let Some(out) = child.stdout.take() {
            tokio::spawn(read_tail(
                out,
                self.tail.clone(),
                self.scrubber.clone(),
                self.hide_len,
            ));
        }
        if let Some(err) = child.stderr.take() {
            tokio::spawn(read_tail(
                err,
                self.tail.clone(),
                self.scrubber.clone(),
                self.hide_len,
            ));
        }

        let stream = match self.wait_ready(&mut child, port).await {
            Ok(s) => s,
            Err(outcome) => {
                let _ = child.kill().await;
                return outcome;
            }
        };
        let connected_at = Instant::now();
        let mut chan = Channel::new(stream);
        let mut pending = Pending::default();

        // A secret-free probe must be answered by something that talks baresip's protocol before
        // any password is sent; a squatter on the port gets nothing.
        match self.probe(&mut chan, &mut pending).await {
            Ok(()) => {}
            Err(outcome) => {
                drop(chan);
                let _ = child.kill().await;
                return outcome;
            }
        }

        let mut shutdown_done = None;
        let mut alive = self.register_accounts(&mut chan, &mut pending).await;
        if alive {
            let _ = self.state.send(EngineState::Running);
        }
        while alive {
            let deadline = pending
                .next_deadline()
                .unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
            tokio::select! {
                read = chan.read() => {
                    for ev in read.events {
                        self.on_event(ev, &mut pending).await;
                    }
                    if read.broken {
                        alive = false;
                    }
                }
                _ = child.wait() => alive = false,
                _ = tokio::time::sleep_until(deadline) => {
                    for aor in pending.expire(Instant::now()) {
                        self.emit(SipEvent::RegistrationFailed {
                            aor,
                            reason: "timeout".to_owned(),
                        })
                        .await;
                    }
                }
                msg = self.cmd_rx.recv() => match msg {
                    None => { shutdown_done = Some(None); break; }
                    Some(Msg::Shutdown { done }) => { shutdown_done = Some(Some(done)); break; }
                    Some(Msg::Command { cmd, reply }) => {
                        alive = self.on_command(&mut chan, &mut pending, cmd, reply).await;
                    }
                },
            }
        }

        pending.fail_all(&ControlError::Closed);
        if let Some(done) = shutdown_done {
            self.quit(&mut chan, &mut child).await;
            if let Some(done) = done {
                let _ = done.send(());
            }
            return Outcome::Shutdown;
        }
        drop(chan);
        let _ = child.kill().await;
        let open: Vec<CallId> = self.calls.drain().collect();
        for call in open {
            self.emit(SipEvent::Closed {
                call,
                reason: "baresip stopped".to_owned(),
            })
            .await;
        }
        Outcome::Down {
            ran: Some(connected_at.elapsed()),
        }
    }

    fn spawn_child(&self) -> std::io::Result<Child> {
        let mut cmd = ProcessCommand::new(&self.bin.path);
        cmd.arg("-f")
            .arg(self.profile.root())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for (k, _) in std::env::vars_os() {
            if k.to_string_lossy().starts_with("TEAMS_") {
                cmd.env_remove(k);
            }
        }
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        spawn_tied_to_the_app(cmd)
    }

    /// Connects to the ctrl port within the ready timeout, answering commands `NotRunning`.
    async fn wait_ready(&mut self, child: &mut Child, port: u16) -> Result<TcpStream, Outcome> {
        let connect = async {
            loop {
                match TcpStream::connect(("127.0.0.1", port)).await {
                    Ok(s) => return s,
                    Err(_) => tokio::time::sleep(Duration::from_millis(25)).await,
                }
            }
        };
        tokio::pin!(connect);
        let deadline = tokio::time::sleep(self.timing.ready_timeout);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                s = &mut connect => return Ok(s),
                _ = &mut deadline => return Err(Outcome::Down { ran: None }),
                _ = child.wait() => return Err(Outcome::Down { ran: None }),
                msg = self.cmd_rx.recv() => {
                    if let Some(done) = reject_or_stop(msg) {
                        let _ = child.kill().await;
                        if let Some(done) = done {
                            let _ = done.send(());
                        }
                        return Err(Outcome::Shutdown);
                    }
                }
            }
        }
    }

    /// Sends `uptime` and waits for the response carrying its token.
    async fn probe(&mut self, chan: &mut Channel, pending: &mut Pending) -> Result<(), Outcome> {
        let token = self.token();
        let frame =
            crate::netstring::encode(&json!({"command": "uptime", "token": token.to_string()}));
        if chan.write(frame, self.timing.ready_timeout).await.is_err() {
            return Err(Outcome::Down { ran: None });
        }
        let deadline = tokio::time::sleep(self.timing.ready_timeout);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                read = chan.read() => {
                    let mut answered = false;
                    for ev in read.events {
                        if matches!(&ev, SipEvent::Response { token: t, .. } if *t == token) {
                            answered = true;
                        } else {
                            self.on_event(ev, pending).await;
                        }
                    }
                    if answered {
                        return Ok(());
                    }
                    if read.broken {
                        return Err(Outcome::Down { ran: None });
                    }
                }
                _ = &mut deadline => return Err(Outcome::Down { ran: None }),
                msg = self.cmd_rx.recv() => {
                    if let Some(done) = reject_or_stop(msg) {
                        // Stop requested: report it through the caller as a shutdown.
                        if let Some(done) = done {
                            let _ = done.send(());
                        }
                        return Err(Outcome::Shutdown);
                    }
                }
            }
        }
    }

    /// Sends `uanew` for every account. False if the connection broke.
    async fn register_accounts(&mut self, chan: &mut Channel, pending: &mut Pending) -> bool {
        for i in 0..self.accounts.len() {
            let token = self.token();
            let (line, secret) = &self.accounts[i];
            let aor = format!("sip:{}@{}", line.user(), line.host());
            let encoded = encode_command(&Command::UaNew(line.clone()), token, Some(secret));
            let bytes = match encoded {
                Ok(b) => b,
                Err(_) => {
                    self.emit(SipEvent::RegistrationFailed {
                        aor,
                        reason: "account line is invalid".to_owned(),
                    })
                    .await;
                    continue;
                }
            };
            pending.insert(
                token,
                Kind::UaNew { aor: Some(aor) },
                None,
                Instant::now() + self.timing.command_timeout,
            );
            if chan
                .write(bytes, self.timing.command_timeout)
                .await
                .is_err()
            {
                return false;
            }
        }
        true
    }

    /// Handles one command; false if the connection broke while writing.
    async fn on_command(
        &mut self,
        chan: &mut Channel,
        pending: &mut Pending,
        cmd: Command,
        reply: oneshot::Sender<Result<Response, ControlError>>,
    ) -> bool {
        let token = self.token();
        let secret = match &cmd {
            Command::UaNew(l) => self
                .accounts
                .iter()
                .find(|(a, _)| a.user() == l.user() && a.host() == l.host())
                .map(|(_, s)| s),
            _ => None,
        };
        let bytes = match encode_command(&cmd, token, secret) {
            Ok(b) => b,
            Err(EncodeError::Emergency) => {
                let _ = reply.send(Err(ControlError::Emergency));
                return true;
            }
            Err(e) => {
                let _ = reply.send(Err(ControlError::Rejected(e.to_string())));
                return true;
            }
        };
        let kind = match cmd {
            Command::Dial(_) => Kind::Dial,
            Command::UaNew(_) => Kind::UaNew { aor: None },
            _ => Kind::Other,
        };
        pending.insert(
            token,
            kind,
            Some(reply),
            Instant::now() + self.timing.command_timeout,
        );
        if chan
            .write(bytes, self.timing.command_timeout)
            .await
            .is_err()
        {
            pending.fail_all(&ControlError::Closed);
            return false;
        }
        true
    }

    async fn on_event(&mut self, ev: SipEvent, pending: &mut Pending) {
        match ev {
            // `data` may echo a password: it is consumed here and never forwarded.
            SipEvent::Response { token, ok, data } => {
                let Some(r) = pending.resolve(token, ok, data, &self.scrubber) else {
                    return;
                };
                if let Some(id) = r.dialed_call.and_then(|s| CallId::new(&s).ok()) {
                    self.calls.insert(id);
                }
                if let Kind::UaNew { aor: Some(aor) } = r.kind
                    && !r.ok
                {
                    self.emit(SipEvent::RegistrationFailed {
                        aor,
                        reason: "baresip rejected the account".to_owned(),
                    })
                    .await;
                }
            }
            ev => {
                match &ev {
                    SipEvent::Incoming { call, .. }
                    | SipEvent::Ringing { call }
                    | SipEvent::Established { call }
                    | SipEvent::Held { call }
                    | SipEvent::Resumed { call } => {
                        self.calls.insert(call.clone());
                    }
                    SipEvent::Closed { call, .. } => {
                        self.calls.remove(call);
                    }
                    _ => {}
                }
                self.emit(ev).await;
            }
        }
    }

    /// Graceful stop: `quit`, a short grace period, then kill.
    async fn quit(&mut self, chan: &mut Channel, child: &mut Child) {
        let frame = crate::netstring::encode(&json!({"command": "quit", "token": "0"}));
        let _ = chan.write(frame, Duration::from_secs(1)).await;
        if tokio::time::timeout(Duration::from_secs(2), child.wait())
            .await
            .is_err()
        {
            let _ = child.kill().await;
        }
    }
}

/// Answers a command that arrived while baresip is not connected. `Some(done)` means stop
/// (`done` to be acknowledged once cleanup is finished; `None` inside if every handle is gone).
fn reject_or_stop(msg: Option<Msg>) -> Option<Option<oneshot::Sender<()>>> {
    match msg {
        None => Some(None),
        Some(Msg::Shutdown { done }) => Some(Some(done)),
        Some(Msg::Command { reply, .. }) => {
            let _ = reply.send(Err(ControlError::NotRunning));
            None
        }
    }
}

/// Reads a pipe to its end, storing scrubbed lines in the shared tail.
async fn read_tail<R: tokio::io::AsyncRead + Unpin>(
    mut pipe: R,
    tail: Tail,
    scrubber: Arc<Scrubber>,
    hide_len: usize,
) {
    let mut line: Vec<u8> = Vec::new();
    let mut overflow = false;
    let mut buf = [0u8; 2048];
    loop {
        let n = match pipe.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        for &b in &buf[..n] {
            if b == b'\n' {
                push_line(&tail, &scrubber, &line, overflow, hide_len);
                line.clear();
                overflow = false;
            } else if !overflow {
                if line.len() >= TAIL_LINE_BYTES {
                    overflow = true;
                } else {
                    line.push(b);
                }
            }
        }
    }
    if !line.is_empty() {
        push_line(&tail, &scrubber, &line, overflow, hide_len);
    }
}

/// Stores one scrubbed line. A line that was cut at the size limit may end inside a secret, which
/// the scrubber (whole occurrences only) would not mask: it is scrubbed first, then its last
/// `hide_len` bytes are dropped, which removes any partial secret at the cut.
fn push_line(tail: &Tail, scrubber: &Scrubber, raw: &[u8], truncated: bool, hide_len: usize) {
    let text = String::from_utf8_lossy(raw);
    let text = text.trim_end_matches('\r');
    if text.trim().is_empty() {
        return;
    }
    let mut scrubbed = scrubber.scrub(text);
    if truncated {
        let mut keep = scrubbed.len().saturating_sub(hide_len.max(1));
        while !scrubbed.is_char_boundary(keep) {
            keep -= 1;
        }
        scrubbed.truncate(keep);
        scrubbed.push_str("…[truncated]");
    }
    if let Ok(mut t) = tail.lock() {
        if t.len() == TAIL_LINES {
            t.pop_front();
        }
        t.push_back(scrubbed);
    }
}
