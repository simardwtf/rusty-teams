//! Shared state of the omp panel: the host, the sessions opened in this run,
//! the session history and the dialogs omp waits on. One per app, because the
//! host must be one per app: the first panel creates it, every panel view
//! observes it.
//!
//! Process work (locating omp, opening sessions, prompts, answers) runs on
//! the network runtime; results come back through `runtime::spawn`'s channel
//! and a session's events through the host's bounded channel, read by a task
//! on the UI executor. Nothing here waits on a process on the UI thread,
//! except the bounded `shutdown(true)` at app quit, when nothing is drawn any
//! more.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use ::omp::{
    BinaryError, Bridge, ConfigStore, EndReason, Event, ExitInfo, HostError, HostEvent, HostLimits,
    LiveSession, NoModelCause, OmpBinary, OmpHost, ProfileDir, RpcClient, RpcError, SessionHandle,
    SessionSummary, SpawnConfig, UiAnswer, UiRequest,
};
use app_widgets::views::app_hooks;
use gpui_kit::*;
use serde_json::{Value, json};
use state::omp::{ApprovalQueue, BridgeModel, SessionActions, SessionListModel, TranscriptModel};
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::composer::SendMode;
use crate::app_state::AppState;
use crate::i18n::{tr, tr_with};
use crate::runtime;

/// Local setting (`meta` table): where omp is, when it is not on `PATH` or in
/// `~/.local/bin`.
const BINARY_PATH_KEY: &str = "omp_binary_path";
const PROFILE_FOLDER: &str = "omp";
const DEFAULT_ACCOUNT: &str = "default";
/// Events applied in one UI update.
const EVENT_BATCH: usize = 256;
/// Time a closed session's child gets to exit before it is killed.
pub(super) const CLOSE_GRACE: Duration = Duration::from_secs(5);
const ABORT_WAIT: Duration = Duration::from_secs(5);
/// Longest the app's quit waits for omp: the model-list probes (killed at
/// once) and `shutdown(true)`, whose abort, close and daemon stop take at
/// most [`::omp::SHUTDOWN_LIMIT`].
const QUIT_WAIT: Duration = ::omp::SHUTDOWN_LIMIT.saturating_add(Duration::from_secs(1));
/// What the app-quit hook waits for omp when the quit skipped the closing
/// phase (a restart that quits directly): gpui gives quit hooks 200 ms.
const QUIT_FALLBACK_WAIT: Duration = Duration::from_millis(150);
/// Longest the model-list child may take, from start to answer.
pub const PICKER_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a model list stays fresh: a dialog opened sooner starts no child.
const MODELS_FRESH: Duration = Duration::from_secs(60);
/// Lines of a crashed child's stderr shown in its banner.
const STDERR_LINES: usize = 3;
/// Longest name the panel gives a session from its first prompt.
pub const SESSION_NAME_CHARS: usize = 60;
/// Flags of the short-lived child that only lists models: no session file, no
/// tools, nothing that reads the project.
const PICKER_ARGS: &[&str] = &[
    "--mode",
    "rpc-ui",
    "--no-session",
    "--no-tools",
    "--no-lsp",
    "--no-extensions",
    "--no-skills",
    "--no-rules",
    "--no-context-files",
    "--no-title",
];

pub struct OmpWorkspaceHandle(pub Entity<OmpWorkspace>);

impl Global for OmpWorkspaceHandle {}

pub fn workspace(cx: &App) -> Option<Entity<OmpWorkspace>> {
    cx.try_global::<OmpWorkspaceHandle>()
        .map(|handle| handle.0.clone())
}

/// The app's workspace, made on first use.
pub fn workspace_or_install(app: &Entity<AppState>, cx: &mut App) -> Entity<OmpWorkspace> {
    if let Some(workspace) = workspace(cx) {
        return workspace;
    }
    let demo = app.read(cx).mode.demo;
    let workspace = cx.new(|cx| OmpWorkspace::new(app.clone(), demo, cx));
    cx.set_global(OmpWorkspaceHandle(workspace.clone()));
    // The rail is in a feature crate below the app: it gets the count through a global.
    publish_pending(&workspace, cx);
    cx.observe(&workspace, |workspace, cx| publish_pending(&workspace, cx))
        .detach();
    workspace
}

fn publish_pending(workspace: &Entity<OmpWorkspace>, cx: &mut App) {
    let pending = workspace.read(cx).pending_requests();
    if pending != app_hooks::omp_pending(cx) {
        cx.set_global(app_hooks::OmpPending(pending));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// omp was not looked for yet: that happens when the panel first shows.
    Idle,
    Locating,
    Ready,
    Setup(SetupProblem),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupProblem {
    NotFound,
    NotExecutable(PathBuf),
    TooOld {
        found: String,
        need: String,
    },
    VersionUnreadable,
    /// The app has no data folder to keep the omp profile in.
    NoProfile,
}

impl SetupProblem {
    fn of(error: BinaryError) -> Self {
        match error {
            BinaryError::NotFound => SetupProblem::NotFound,
            BinaryError::NotExecutable(path) => SetupProblem::NotExecutable(path),
            BinaryError::TooOld { found, need } => SetupProblem::TooOld {
                found,
                need: need.to_owned(),
            },
            BinaryError::VersionUnreadable => SetupProblem::VersionUnreadable,
        }
    }
}

/// Where a session stands, as far as its child goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    /// The child is starting or resuming.
    Opening,
    Ready,
    /// The child died without being asked; the stderr tail says why.
    Crashed {
        stderr: Vec<String>,
    },
    /// Opening failed.
    Failed(String),
}

/// What applying events asks the workspace to do.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// omp waits for an answer to a request the panel cannot show.
    Cancel(String),
    /// The child the user closed is gone: forget the session.
    Closed,
    /// Session files may have changed (a new title, a new file).
    Rescan,
    /// The child ended for a restart (new settings): open the session again.
    Resume,
}

/// A session opened in this run: live, parked, crashed or opening.
pub struct OmpSession {
    pub id: String,
    pub cwd: PathBuf,
    /// The model it runs on, as omp names it.
    pub model: Option<String>,
    /// The name the panel gave it from its first prompt: omp does not title
    /// sessions in RPC mode.
    pub name: Option<String>,
    /// A message waiting for the session to open on another model (its
    /// saved model was gone); sent once it does.
    pending: Option<Outgoing>,
    /// A message that did not reach omp, for the composer once this session
    /// is shown.
    pub(super) unsent: Option<String>,
    pub transcript: TranscriptModel,
    pub approvals: ApprovalQueue,
    /// What the action bar may do, and its entry picker.
    pub actions: SessionActions,
    pub phase: Phase,
    pub(super) handle: Option<SessionHandle>,
    /// A prompt was sent and its `prompt_result` has not come.
    prompt_pending: bool,
    /// Between `agent_start` and `agent_end`.
    agent_running: bool,
    /// The user closed it; its end is not a crash.
    pub(super) closing: bool,
    /// Its child was closed to start a new one on the current settings.
    restarting: bool,
    last_activity: Instant,
    /// Which child the events belong to: a resume makes a new one.
    pub(super) generation: u64,
    _pump: Option<Task<()>>,
}

impl OmpSession {
    pub fn new(id: String, cwd: PathBuf, phase: Phase) -> Self {
        OmpSession {
            id,
            cwd,
            model: None,
            name: None,
            pending: None,
            unsent: None,
            transcript: TranscriptModel::default(),
            approvals: ApprovalQueue::default(),
            actions: SessionActions::default(),
            phase,
            handle: None,
            prompt_pending: false,
            agent_running: false,
            closing: false,
            restarting: false,
            last_activity: Instant::now(),
            generation: 0,
            _pump: None,
        }
    }

    /// A turn (or the prompt that starts one) is running.
    pub fn busy(&self) -> bool {
        self.prompt_pending || self.agent_running
    }

    pub fn live(&self) -> bool {
        self.handle.is_some()
    }

    /// Its child started while the Teams bridge was on: it has the Teams
    /// tools and runs in the asking mode.
    pub fn pinned(&self) -> bool {
        self.handle
            .as_ref()
            .is_some_and(|handle| handle.approval_pin.is_some())
    }

    pub fn closing(&self) -> bool {
        self.closing
    }

    pub(super) fn set_busy(&mut self, busy: bool) {
        self.prompt_pending = busy;
        self.agent_running = busy;
    }

    /// Names the session from `text` when it has no title yet (neither a
    /// saved one nor one given in this run). The name to send to omp, once.
    pub fn name_from(&mut self, text: &str, saved_title: Option<&str>) -> Option<String> {
        let name = name_from_prompt(text, self.name.as_deref().or(saved_title))?;
        self.name = Some(name.clone());
        Some(name)
    }

    /// The user answered a card. `None` when the card is gone (answered
    /// already, cancelled by omp, or its child ended): nothing is sent.
    pub fn answer(&mut self, request_id: &str, answer: UiAnswer) -> Option<Reply> {
        let request = self.approvals.answer(request_id)?;
        Some(Reply { request, answer })
    }

    /// Applies one event of this session's child.
    pub fn apply(&mut self, event: HostEvent, effects: &mut Vec<Effect>) {
        self.last_activity = Instant::now();
        match event {
            HostEvent::Event(event) => self.apply_event(event, effects),
            HostEvent::Ended { reason, info } => self.ended(reason, info, effects),
        }
    }

    fn apply_event(&mut self, event: Event, effects: &mut Vec<Effect>) {
        match &event {
            Event::UiRequest(request) => {
                if shows(request) {
                    self.approvals.push(request.clone());
                } else if request.expects_answer() {
                    effects.push(Effect::Cancel(request.id.clone()));
                }
                return;
            }
            Event::UiCancel { target_id } => {
                self.approvals.cancel(target_id);
                return;
            }
            Event::Agent { kind, .. } if kind == "agent_start" => self.agent_running = true,
            Event::Agent { kind, .. } if kind == "agent_end" => self.agent_running = false,
            Event::PromptResult { .. } => self.prompt_pending = false,
            Event::SessionSettled => {
                self.set_busy(false);
                self.actions.settled();
                effects.push(Effect::Rescan);
            }
            Event::Exited(info) => {
                // The host turns this into `Ended`; handled the same if it comes.
                self.ended(EndReason::Crashed, info.clone(), effects);
                return;
            }
            _ => {}
        }
        self.transcript.apply(&event);
    }

    fn ended(&mut self, reason: EndReason, info: ExitInfo, effects: &mut Vec<Effect>) {
        // Nobody waits on the dialogs of a child that is gone.
        self.approvals.clear();
        self.handle = None;
        self.set_busy(false);
        self.transcript.apply(&Event::Exited(info.clone()));
        if self.closing {
            effects.push(Effect::Closed);
            return;
        }
        if self.restarting {
            self.restarting = false;
            effects.push(Effect::Resume);
            return;
        }
        match reason {
            EndReason::Crashed | EndReason::Overflow => {
                let skip = info.stderr_tail.len().saturating_sub(STDERR_LINES);
                self.phase = Phase::Crashed {
                    stderr: info.stderr_tail.into_iter().skip(skip).collect(),
                };
            }
            // Parked or evicted children come back on the next prompt, unseen:
            // the host parks or evicts none that still runs a command.
            EndReason::Parked | EndReason::Evicted | EndReason::Shutdown => {}
        }
        effects.push(Effect::Rescan);
    }
}

/// Tool approvals always get a card. Unsupported request payloads are
/// cancelled rather than blocking omp.
fn shows(request: &UiRequest) -> bool {
    match request.method.as_str() {
        "select" => request.approval || !request.options.is_empty(),
        "confirm" => true,
        "input" | "editor" => true,
        "form" | "ask" => super::dialog_fields::Dialog::parse(request).is_some(),
        _ => false,
    }
}

/// The name for a session without a title: the prompt's first non-blank
/// line, trimmed, at most [`SESSION_NAME_CHARS`] characters. `None` when the
/// session has a title already.
pub fn name_from_prompt(text: &str, title: Option<&str>) -> Option<String> {
    if title.is_some_and(|title| !title.trim().is_empty()) {
        return None;
    }
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    let name = match line.char_indices().nth(SESSION_NAME_CHARS) {
        Some((cut, _)) => line[..cut].trim_end(),
        None => line,
    };
    Some(name.to_owned())
}

/// A prompt on its way, and the name it gives the session once omp took it.
struct Outgoing {
    text: String,
    mode: SendMode,
    name: Option<String>,
}

pub use ::omp::ModelRow;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Models {
    #[default]
    Unknown,
    Loading,
    Ready(Vec<ModelRow>),
    /// omp has no model it can use: it lists none, and starts no session,
    /// until a provider is signed in or a model is added, or (the other
    /// cause) `enabledModels` matches one.
    NoModel(NoModelCause),
    Failed(String),
}

/// Why omp gave no answer to a request made outside a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskError {
    /// omp does not start: the profile has no model it can use
    /// ([`RpcError::no_model_cause`]).
    NoModel(NoModelCause),
    /// Anything else, as the text to show.
    Failed(String),
}

impl AskError {
    fn of(error: RpcError) -> Self {
        match error.no_model_cause() {
            Some(cause) => AskError::NoModel(cause),
            None => AskError::Failed(error.to_string()),
        }
    }

    fn failed(key: &str) -> Self {
        AskError::Failed(tr(key))
    }
}

impl std::fmt::Display for AskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AskError::NoModel(cause) => f.write_str(&no_model_text(*cause)),
            AskError::Failed(text) => f.write_str(text),
        }
    }
}

/// What a start without a model says: a new profile is told to sign in or
/// add a model; a profile whose `enabledModels` matches nothing with
/// credentials is told to change that setting (it may well be signed in).
pub fn no_model_text(cause: NoModelCause) -> String {
    tr(match cause {
        NoModelCause::NoModel => "omp.error.no_model",
        NoModelCause::EnabledModels => "omp.error.no_enabled_models",
    })
}

/// The rows of a `get_model_picker` answer.
pub fn picker_rows(answer: &Value) -> Vec<ModelRow> {
    ::omp::models::parse_picker(answer)
}

/// Where a quit stands, as far as omp goes: a running turn asks first. Once
/// nothing else can keep the app open, the children, model-list probes and
/// the daemon are closed off the UI thread, then the app goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QuitPhase {
    #[default]
    Idle,
    /// The question is on screen.
    Asking,
    /// "Stop and quit" was the answer. It holds until the quit ends; nothing
    /// is closed yet.
    Agreed,
    /// Children and probes are being closed (bounded by [`QUIT_WAIT`]).
    Closing,
    /// omp is closed; the quit may go on.
    Done,
}

/// What a quit request does now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuitStep {
    /// Nothing of omp's is left: quit.
    Proceed,
    /// A turn runs: ask first.
    Ask,
    /// Close omp first, then quit.
    Close,
    /// The question or the closing is under way.
    Wait,
}

impl QuitPhase {
    /// The start of a quit, which closes nothing. `turns`: turns running in
    /// live children; `question_open`: the question is still on screen.
    pub fn on_request(self, turns: usize, question_open: bool) -> QuitStep {
        match self {
            QuitPhase::Done | QuitPhase::Agreed => QuitStep::Proceed,
            QuitPhase::Closing => QuitStep::Wait,
            QuitPhase::Asking if question_open => QuitStep::Wait,
            // Idle, or a question that went away with its window: ask again.
            QuitPhase::Asking | QuitPhase::Idle if turns > 0 => QuitStep::Ask,
            QuitPhase::Asking | QuitPhase::Idle => QuitStep::Proceed,
        }
    }

    /// The end of a quit, when nothing else keeps the app open. `work`:
    /// something to close (a host, which may have children and a daemon, or
    /// a probe).
    pub fn on_leaving(self, work: bool) -> QuitStep {
        match self {
            QuitPhase::Done => QuitStep::Proceed,
            QuitPhase::Closing => QuitStep::Wait,
            QuitPhase::Idle | QuitPhase::Asking | QuitPhase::Agreed if work => QuitStep::Close,
            QuitPhase::Idle | QuitPhase::Asking | QuitPhase::Agreed => QuitStep::Proceed,
        }
    }

    pub fn after(self, step: QuitStep) -> QuitPhase {
        match step {
            QuitStep::Ask => QuitPhase::Asking,
            QuitStep::Close => QuitPhase::Closing,
            QuitStep::Proceed | QuitStep::Wait => self,
        }
    }

    /// The question's answer: "Stop and quit" (`stop`), or Cancel and Escape.
    pub fn answered(self, stop: bool) -> QuitPhase {
        match (self, stop) {
            (QuitPhase::Asking, true) => QuitPhase::Agreed,
            (QuitPhase::Asking, false) => QuitPhase::Idle,
            (phase, _) => phase,
        }
    }

    /// The app stays open: the next quit asks again.
    pub fn cancelled(self) -> QuitPhase {
        match self {
            QuitPhase::Agreed => QuitPhase::Idle,
            phase => phase,
        }
    }

    pub fn closed(self) -> QuitPhase {
        match self {
            QuitPhase::Closing => QuitPhase::Done,
            phase => phase,
        }
    }

    /// A new message after a quit that did not happen asks again next time.
    pub fn sent(self) -> QuitPhase {
        match self {
            QuitPhase::Done => QuitPhase::Idle,
            phase => phase,
        }
    }
}

/// Model-list children in flight, so quitting closes them before omp's
/// daemon is stopped, and none starts after.
#[derive(Default)]
pub struct Probes {
    closed: bool,
    provider_keys: Option<::omp::models::ProviderKeyLookup>,
    running: Vec<Arc<RpcClient>>,
    in_flight: usize,
}

pub type ProbeSet = Arc<(Mutex<Probes>, tokio::sync::Notify)>;

fn probes_lock(probes: &ProbeSet) -> MutexGuard<'_, Probes> {
    probes.0.lock().unwrap_or_else(PoisonError::into_inner)
}

fn probes_in_flight(probes: &ProbeSet) -> usize {
    probes_lock(probes).in_flight
}

/// A probe's place in the set until it ends, however it ends.
struct ProbeSlot(ProbeSet);

impl Drop for ProbeSlot {
    fn drop(&mut self) {
        probes_lock(&self.0).in_flight -= 1;
        self.0.1.notify_waiters();
    }
}

/// An answer to send: the request a card asked and what the user chose.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub request: UiRequest,
    pub answer: UiAnswer,
}

pub enum WorkspaceEvent {
    /// The session's saved model is gone: ask for another one.
    PickModel { session_id: String, saved: String },
}

pub struct OmpWorkspace {
    app: Entity<AppState>,
    demo: bool,
    pub status: Status,
    host: Option<Arc<OmpHost>>,
    binary: Option<OmpBinary>,
    profile: Option<ProfileDir>,
    /// `omp config` over the app's profile, for the settings page.
    config: Option<Arc<ConfigStore>>,
    history: Vec<SessionSummary>,
    pub sessions: Vec<OmpSession>,
    pub list: SessionListModel,
    pub selected: Option<String>,
    /// Settings another feature holds (the Teams bridge pins the approval
    /// mode): the settings page shows them and refuses to write them.
    locked_settings: Vec<String>,
    /// The Teams MCP bridge of the profile (off by default), once omp is
    /// found; see `bridge_settings`.
    pub(super) bridge: Option<Arc<Bridge>>,
    /// What the Teams bridge card shows.
    pub bridge_model: BridgeModel,
    /// What the bridge registered: the MCP URL and a fingerprint of the
    /// token, to notice a new token or port.
    pub(super) bridge_endpoint: Option<(String, u64)>,
    /// Holds the approval mode while the bridge is on (`bridge_settings`).
    pub(super) bridge_watch: Option<Task<()>>,
    pub(super) bridge_api: Option<Subscription>,
    /// omp's effective approval mode approves every tool call.
    pub unsafe_mode: Option<String>,
    /// `tools.approval` or `bash.patterns` would let a tool or command run
    /// without asking. The yolo banner is [`Self::unsafe_mode`].
    pub unasked_rules: Option<String>,
    /// omp has no model it can use, so no session starts: the panel says
    /// why and leads to the providers page, or to the settings when
    /// `enabledModels` is the cause. Known once omp was asked to start (a
    /// session, the model list, the providers page).
    pub no_model: Option<NoModelCause>,
    /// A failure that belongs to no session.
    pub notice: Option<String>,
    pub models: Models,
    /// When the models were listed, and whether a listing runs.
    models_at: Option<std::time::Instant>,
    models_loading: bool,
    probes: ProbeSet,
    pub quit: QuitPhase,
    next_generation: u64,
    _quit_hook: Subscription,
}

impl EventEmitter<WorkspaceEvent> for OmpWorkspace {}

impl OmpWorkspace {
    pub(super) fn new(app: Entity<AppState>, demo: bool, cx: &mut Context<Self>) -> Self {
        let quit_hook = cx.on_app_quit(|this, _| {
            let closed = this.close_on_exit();
            async move {
                if let Some(closed) = closed {
                    let _ = closed.await;
                }
            }
        });
        let mut workspace = OmpWorkspace {
            app,
            demo,
            status: if demo { Status::Ready } else { Status::Idle },
            host: None,
            binary: None,
            profile: None,
            config: None,
            history: Vec::new(),
            sessions: Vec::new(),
            list: SessionListModel::default(),
            selected: None,
            locked_settings: Vec::new(),
            bridge: None,
            bridge_model: BridgeModel::default(),
            bridge_endpoint: None,
            bridge_watch: None,
            bridge_api: None,
            unsafe_mode: None,
            unasked_rules: None,
            no_model: None,
            notice: None,
            models: Models::Unknown,
            models_at: None,
            models_loading: false,
            probes: ProbeSet::default(),
            quit: QuitPhase::Idle,
            next_generation: 0,
            _quit_hook: quit_hook,
        };
        if demo {
            // The demo bridge only flips its card and the lock.
            workspace.bridge_model.set_server_running(true);
            let (sessions, history, selected) = super::demo::sessions();
            workspace.sessions = sessions;
            workspace.history = history;
            workspace.selected = Some(selected);
        }
        workspace.rebuild_list();
        workspace
    }

    pub fn is_demo(&self) -> bool {
        self.demo
    }

    pub fn session(&self, id: &str) -> Option<&OmpSession> {
        self.sessions.iter().find(|session| session.id == id)
    }

    pub(super) fn session_mut(&mut self, id: &str) -> Option<&mut OmpSession> {
        self.sessions.iter_mut().find(|session| session.id == id)
    }

    pub fn selected_session(&self) -> Option<&OmpSession> {
        self.session(self.selected.as_deref()?)
    }

    /// A session's title: the name the panel gave it, else its saved title.
    pub fn title(&self, id: &str) -> Option<&str> {
        if let Some(name) = self.session(id).and_then(|session| session.name.as_deref()) {
            return Some(name);
        }
        self.history
            .iter()
            .find(|summary| summary.id == id)
            .and_then(|summary| summary.title.as_deref())
    }

    /// Working folders of saved sessions, most recent first, once each.
    pub fn recent_folders(&self) -> Vec<PathBuf> {
        let mut folders: Vec<PathBuf> = Vec::new();
        for summary in &self.history {
            if !folders.contains(&summary.cwd) {
                folders.push(summary.cwd.clone());
            }
        }
        folders
    }

    /// Turns running in children that live: what a quit would abort.
    pub fn running_turns(&self) -> usize {
        self.sessions
            .iter()
            .filter(|session| session.live() && session.busy())
            .count()
    }

    /// Dialogs omp waits on, over every session.
    pub fn pending_requests(&self) -> usize {
        self.sessions
            .iter()
            .map(|session| session.approvals.pending().len())
            .sum()
    }

    pub fn select(&mut self, id: Option<String>, cx: &mut Context<Self>) {
        self.selected = id;
        cx.notify();
    }

    fn rebuild_list(&mut self) {
        let open: Vec<LiveSession> = self
            .sessions
            .iter()
            .map(|session| LiveSession {
                session_id: session.id.clone(),
                cwd: session.cwd.clone(),
                busy: session.busy(),
                last_activity: session.last_activity,
            })
            .collect();
        self.list = SessionListModel::build(&open, &self.history, SystemTime::now());
    }

    pub(super) fn changed(&mut self, cx: &mut Context<Self>) {
        self.rebuild_list();
        cx.notify();
    }

    /// Looks for omp the first time the panel shows.
    pub fn ensure_started(&mut self, cx: &mut Context<Self>) {
        if self.status == Status::Idle {
            self.locate(cx);
        }
    }

    pub fn binary_path(&self, cx: &App) -> Option<PathBuf> {
        self.app
            .read(cx)
            .store
            .meta(BINARY_PATH_KEY)
            .ok()
            .flatten()
            .filter(|path| !path.trim().is_empty())
            .map(PathBuf::from)
    }

    /// Remembers where omp is (blank: search) and looks again.
    pub fn set_binary_path(&mut self, path: &str, cx: &mut Context<Self>) {
        let path = path.trim();
        if let Err(error) = self.app.read(cx).store.set_meta(BINARY_PATH_KEY, path) {
            log::warn!("saving {BINARY_PATH_KEY} failed: {error}");
        }
        self.locate(cx);
    }

    pub fn locate(&mut self, cx: &mut Context<Self>) {
        if self.demo || self.host.is_some() || self.status == Status::Locating {
            return;
        }
        let Some(profile) = profile_dir() else {
            self.status = Status::Setup(SetupProblem::NoProfile);
            cx.notify();
            return;
        };
        let configured = self.binary_path(cx);
        self.status = Status::Locating;
        cx.notify();
        let probed = profile.clone();
        let found =
            runtime::spawn(async move { ::omp::locate(configured.as_deref(), &probed).await });
        cx.spawn(async move |this, cx| {
            let found = found.await;
            this.update(cx, |this, cx| {
                this.status = match found {
                    Ok(Ok(binary)) => this.adopt_binary(binary, profile, cx),
                    Ok(Err(error)) => Status::Setup(SetupProblem::of(error)),
                    Err(_) => Status::Setup(SetupProblem::VersionUnreadable),
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn adopt_binary(
        &mut self,
        binary: OmpBinary,
        profile: ProfileDir,
        cx: &mut Context<Self>,
    ) -> Status {
        // Before any child: a crash may have left a registration behind.
        let bridge = Arc::new(Bridge::new(profile.clone()));
        if let Err(error) = bridge.sweep() {
            log::warn!("the Teams bridge could not clean up: {error}");
            self.bridge_model.set_error(Some(error.to_string()));
        }
        let pin = bridge.pinned_approval_mode().map(str::to_owned);
        let key_lookup = state::omp_provider_keys::load;
        probes_lock(&self.probes).provider_keys = Some(key_lookup);
        self.host = Some(Arc::new(
            OmpHost::new(binary.clone(), profile.clone(), HostLimits::default())
                .with_ask_dialog()
                .with_provider_keys(key_lookup)
                .with_approval_pin(pin),
        ));
        self.config = Some(Arc::new(ConfigStore::new(binary.clone(), profile.clone())));
        self.binary = Some(binary);
        self.profile = Some(profile);
        self.bridge = Some(bridge);
        super::bridge_settings::start(self, cx);
        self.rescan(cx);
        Status::Ready
    }

    /// Reads the session files again, off the UI thread.
    pub fn rescan(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = self.profile.as_ref().map(ProfileDir::sessions_dir) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let history = cx
                .background_executor()
                .spawn(async move { ::omp::scan_sessions(&dir) })
                .await;
            this.update(cx, |this, cx| {
                this.history = history;
                this.changed(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Starts a session in `cwd`. Resolves to the error to show, if any.
    pub fn start_session(
        &mut self,
        cwd: PathBuf,
        model: Option<ModelRow>,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), String>> {
        if self.demo {
            self.start_demo_session(cwd, model, cx);
            return Task::ready(Ok(()));
        }
        let Some(host) = self.host.clone() else {
            return Task::ready(Err(tr("omp.error.not_ready")));
        };
        let opened = runtime::spawn(async move {
            let handle = host
                .start_session(cwd.clone(), model.map(|row| row.model_ref()))
                .await?;
            let events = host.take_events(&handle.session_id);
            let state = handle.client.request("get_state", Value::Null).await.ok();
            Ok::<_, HostError>((cwd, handle, events, state))
        });
        cx.spawn(async move |this, cx| {
            let opened = opened.await.unwrap_or(Err(HostError::ShuttingDown));
            this.update(cx, |this, cx| match opened {
                Ok((cwd, handle, events, state)) => {
                    let id = handle.session_id.clone();
                    let mut session = OmpSession::new(id.clone(), cwd, Phase::Ready);
                    session.model = state.as_ref().and_then(model_label);
                    this.sessions.push(session);
                    this.attach(&id, handle, events, cx);
                    this.selected = Some(id);
                    this.unsafe_mode = None;
                    this.no_model = None;
                    this.changed(cx);
                    Ok(())
                }
                Err(error) => {
                    let message = this.describe(&error);
                    cx.notify();
                    Err(message)
                }
            })
            .unwrap_or_else(|_| Err(tr("omp.error.not_ready")))
        })
    }

    /// Opens a session of the list: selects it when it is open already,
    /// resumes it otherwise.
    pub fn open(&mut self, id: &str, cwd: PathBuf, cx: &mut Context<Self>) {
        self.selected = Some(id.to_owned());
        if self.session(id).is_some() {
            cx.notify();
            return;
        }
        if self.demo {
            self.sessions.push(super::demo::history_session(id, cwd));
            self.changed(cx);
            return;
        }
        self.sessions
            .push(OmpSession::new(id.to_owned(), cwd, Phase::Opening));
        self.resume(id, None, true, None, cx);
        self.changed(cx);
    }

    /// Resumes a session that is not live (crashed, parked, evicted, or
    /// failed to open), optionally on another model, with `reload` reading
    /// its transcript and `then` sent once it runs.
    fn resume(
        &mut self,
        id: &str,
        model: Option<ModelRow>,
        reload: bool,
        then: Option<Outgoing>,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = self.host.clone() else {
            return;
        };
        let Some(session) = self.session_mut(id) else {
            return;
        };
        session.phase = Phase::Opening;
        let cwd = session.cwd.clone();
        let session_id = id.to_owned();
        let opened = runtime::spawn(async move {
            let handle = host
                .resume_session(&session_id, &cwd, model.map(|row| row.model_ref()))
                .await?;
            let events = host.take_events(&session_id);
            let messages = match reload {
                true => Some(handle.client.messages().await),
                false => None,
            };
            let state = handle.client.request("get_state", Value::Null).await.ok();
            Ok::<_, HostError>((handle, events, messages, state))
        });
        let id = id.to_owned();
        cx.spawn(async move |this, cx| {
            let opened = opened.await.unwrap_or(Err(HostError::ShuttingDown));
            this.update(cx, |this, cx| {
                this.resumed(&id, opened, then, cx);
                this.changed(cx);
            })
            .ok();
        })
        .detach();
    }

    #[allow(clippy::type_complexity)]
    fn resumed(
        &mut self,
        id: &str,
        opened: Result<
            (
                SessionHandle,
                Option<mpsc::Receiver<HostEvent>>,
                Option<Result<Vec<Value>, RpcError>>,
                Option<Value>,
            ),
            HostError,
        >,
        then: Option<Outgoing>,
        cx: &mut Context<Self>,
    ) {
        match opened {
            Ok((handle, events, messages, state)) => {
                self.unsafe_mode = None;
                self.no_model = None;
                let model = state.as_ref().and_then(model_label);
                let attach_handle = handle.clone();
                let Some(session) = self.session_mut(id) else {
                    return;
                };
                session.phase = Phase::Ready;
                if events.is_some() {
                    session.transcript.clear_subagents();
                }
                if model.is_some() {
                    session.model = model;
                }
                match messages {
                    Some(Ok(messages)) => session.transcript.load_messages(&messages),
                    Some(Err(error)) => session.transcript.apply(&Event::Notice {
                        level: "error".to_owned(),
                        message: tr_with(
                            "omp.error.transcript",
                            &[("error", error.to_string().as_str())],
                        ),
                    }),
                    None => {}
                }
                self.attach(id, attach_handle, events, cx);
                if let Some(outgoing) = then {
                    self.spawn_prompt(id, handle, outgoing, false, cx);
                }
            }
            Err(HostError::ModelRestore { saved }) => {
                if let Some(session) = self.session_mut(id) {
                    session.phase = Phase::Failed(tr_with(
                        "omp.error.model_restore",
                        &[("model", saved.as_str())],
                    ));
                    session.set_busy(false);
                    // Sent once the session opens on the model the user picks.
                    session.pending = then;
                }
                cx.emit(WorkspaceEvent::PickModel {
                    session_id: id.to_owned(),
                    saved,
                });
            }
            Err(error) => {
                let message = self.describe(&error);
                if let Some(session) = self.session_mut(id) {
                    session.phase = Phase::Failed(message);
                    session.set_busy(false);
                    if let Some(outgoing) = then {
                        if outgoing.name.is_some() {
                            session.name = None;
                        }
                        session.unsent = Some(outgoing.text);
                    }
                }
            }
        }
    }

    /// Opens the session again on `model`, after its saved model was gone.
    pub fn resume_with_model(&mut self, id: &str, model: ModelRow, cx: &mut Context<Self>) {
        let then = self
            .session_mut(id)
            .and_then(|session| session.pending.take());
        self.resume(id, Some(model), true, then, cx);
        self.changed(cx);
    }

    /// The model dialog closed without a pick: the message that waited for
    /// it goes back to the composer.
    pub fn drop_pending(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(session) = self.session_mut(id) else {
            return;
        };
        let Some(outgoing) = session.pending.take() else {
            return;
        };
        if outgoing.name.is_some() {
            session.name = None;
        }
        session.unsent = Some(outgoing.text);
        cx.notify();
    }

    /// Whether a message of this session did not reach omp.
    pub fn has_unsent(&self, id: &str) -> bool {
        self.session(id)
            .is_some_and(|session| session.unsent.is_some())
    }

    /// The text of a message that did not reach omp, taken once.
    pub fn take_unsent(&mut self, id: &str) -> Option<String> {
        self.session_mut(id)?.unsent.take()
    }

    /// Restart after a crash: a new child, and the transcript read again.
    pub fn restart(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.demo {
            if let Some(session) = self.session_mut(id) {
                session.phase = Phase::Ready;
            }
            cx.notify();
            return;
        }
        self.resume(id, None, true, None, cx);
        self.changed(cx);
    }

    /// Hands the child to the session and starts reading its events. With no
    /// stream (the child was live already and its stream is being read) the
    /// old reader stays.
    fn attach(
        &mut self,
        id: &str,
        handle: SessionHandle,
        events: Option<mpsc::Receiver<HostEvent>>,
        cx: &mut Context<Self>,
    ) {
        // A child that started with the Teams tools while the bridge was
        // turning off (its start raced the switch) loses them at once.
        let stale = handle.approval_pin.is_some()
            && self
                .bridge
                .as_ref()
                .is_some_and(|bridge| bridge.pinned_approval_mode().is_none());
        let fresh = events.is_some().then(|| handle.client.clone());
        self.attach_events(id, handle, events, cx);
        if let Some(client) = fresh {
            self.watch_subagents(id, client, cx);
        }
        if stale {
            self.restart_sessions(true, |session| session.id == id, cx);
        }
    }

    fn attach_events(
        &mut self,
        id: &str,
        handle: SessionHandle,
        events: Option<mpsc::Receiver<HostEvent>>,
        cx: &mut Context<Self>,
    ) {
        self.next_generation += 1;
        let generation = self.next_generation;
        let Some(session) = self.session_mut(id) else {
            return;
        };
        session.handle = Some(handle);
        let Some(mut events) = events else {
            return;
        };
        session.generation = generation;
        let id = id.to_owned();
        session._pump = Some(cx.spawn(async move |this, cx| {
            while let Some(first) = events.recv().await {
                let mut batch = vec![first];
                while batch.len() < EVENT_BATCH {
                    match events.try_recv() {
                        Ok(event) => batch.push(event),
                        Err(_) => break,
                    }
                }
                let applied =
                    this.update(cx, |this, cx| this.apply_events(&id, generation, batch, cx));
                if applied.is_err() {
                    break;
                }
            }
        }));
    }

    fn apply_events(
        &mut self,
        id: &str,
        generation: u64,
        batch: Vec<HostEvent>,
        cx: &mut Context<Self>,
    ) {
        let mut effects = Vec::new();
        let Some(session) = self
            .session_mut(id)
            .filter(|session| session.generation == generation)
        else {
            // An earlier child of a session that was resumed since.
            return;
        };
        for event in batch {
            session.apply(event, &mut effects);
        }
        let client = session.handle.as_ref().map(|handle| handle.client.clone());
        let mut rescan = false;
        for effect in effects {
            match effect {
                Effect::Cancel(request_id) => {
                    if let Some(client) = client.clone() {
                        drop(runtime::spawn(async move {
                            let _ = client.answer_ui(&request_id, UiAnswer::Cancelled).await;
                        }));
                    }
                }
                Effect::Closed => {
                    self.forget(id);
                    rescan = true;
                }
                Effect::Rescan => rescan = true,
                Effect::Resume => self.resume(id, None, true, None, cx),
            }
        }
        if rescan {
            self.rescan(cx);
        }
        self.changed(cx);
    }

    fn forget(&mut self, id: &str) {
        self.sessions.retain(|session| session.id != id);
        if self.selected.as_deref() == Some(id) {
            self.selected = None;
        }
    }

    /// Sends the composer's text. A session whose child is gone (parked,
    /// evicted, crashed) is resumed first.
    pub fn send(&mut self, id: &str, text: String, mode: SendMode, cx: &mut Context<Self>) {
        let saved_title = self
            .history
            .iter()
            .find(|summary| summary.id == id)
            .and_then(|summary| summary.title.clone());
        if self.demo {
            if let Some(session) = self.session_mut(id) {
                session.name_from(&text, saved_title.as_deref());
            }
            super::demo::send(self, id, &text);
            self.changed(cx);
            return;
        }
        let Some(session) = self.session_mut(id) else {
            return;
        };
        let name = session.name_from(&text, saved_title.as_deref());
        session.last_activity = Instant::now();
        if mode == SendMode::Prompt {
            session.prompt_pending = true;
        }
        let handle = session.handle.clone();
        // A new turn after a quit that did not happen asks again.
        self.quit = self.quit.sent();
        let outgoing = Outgoing { text, mode, name };
        match handle {
            Some(handle) => self.spawn_prompt(id, handle, outgoing, true, cx),
            None => self.resume(id, None, false, Some(outgoing), cx),
        }
        self.changed(cx);
    }

    /// Sends the prompt, then names the session when the prompt brought a
    /// name. `retry`: a child parked or evicted at this very moment fails the
    /// prompt with `Exited`; the session is resumed and the prompt sent again,
    /// once.
    fn spawn_prompt(
        &mut self,
        id: &str,
        handle: SessionHandle,
        outgoing: Outgoing,
        retry: bool,
        cx: &mut Context<Self>,
    ) {
        let sent = runtime::spawn(async move {
            let result = handle
                .prompt(&outgoing.text, outgoing.mode.behavior())
                .await;
            let named = match (&result, &outgoing.name) {
                (Ok(()), Some(name)) => Some(
                    handle
                        .client
                        .request("set_session_name", json!({ "name": name }))
                        .await
                        .map(drop),
                ),
                _ => None,
            };
            (outgoing, result, named)
        });
        let id = id.to_owned();
        cx.spawn(async move |this, cx| {
            let Ok((outgoing, result, named)) = sent.await else {
                return;
            };
            this.update(cx, |this, cx| {
                match (result, named) {
                    (Ok(()), Some(Err(error))) => {
                        log::warn!("omp did not take the session name: {error}");
                    }
                    // The title slot changed: the list shows it from now on.
                    (Ok(()), Some(Ok(()))) => this.rescan(cx),
                    (Ok(()), None) => {}
                    (Err(RpcError::Exited(_)), _) if retry => {
                        if let Some(session) = this.session_mut(&id) {
                            session.handle = None;
                        }
                        this.resume(&id, None, false, Some(outgoing), cx);
                    }
                    (Err(error), _) => {
                        if let Some(session) = this.session_mut(&id) {
                            session.prompt_pending = false;
                            session.unsent = Some(outgoing.text.clone());
                            // The next prompt names it instead.
                            if outgoing.name.is_some() {
                                session.name = None;
                            }
                            session.transcript.apply(&Event::Notice {
                                level: "error".to_owned(),
                                message: tr_with(
                                    "omp.error.send",
                                    &[("error", error.to_string().as_str())],
                                ),
                            });
                        }
                    }
                }
                this.changed(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Stop: aborts the running turn.
    pub fn stop(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.demo {
            super::demo::stop(self, id);
            self.changed(cx);
            return;
        }
        if let Some(handle) = self.session(id).and_then(|session| session.handle.clone()) {
            drop(runtime::spawn(async move {
                let _ = handle.client.abort().await;
            }));
        }
    }

    /// Answers a dialog. A second answer, or one to a dialog omp cancelled or
    /// whose child ended, finds no card and sends nothing.
    pub fn answer(&mut self, id: &str, request_id: &str, answer: UiAnswer, cx: &mut Context<Self>) {
        let demo = self.demo;
        let Some(session) = self.session_mut(id) else {
            return;
        };
        let Some(reply) = session.answer(request_id, answer) else {
            return;
        };
        if demo {
            super::demo::answered(session, &reply.request, &reply.answer);
        } else if let Some(handle) = session.handle.clone() {
            drop(runtime::spawn(async move {
                let _ = handle
                    .client
                    .answer_ui(&reply.request.id, reply.answer)
                    .await;
            }));
        }
        self.changed(cx);
    }

    /// The app's local store (the preferred external browser lives there).
    pub fn store(&self, cx: &App) -> Arc<store::Store> {
        self.app.read(cx).store.clone()
    }

    /// What the providers page needs to talk to omp: the binary and profile,
    /// the probe set, and a live session's client when one is open (a client
    /// serves any request; otherwise a short-lived child does).
    pub fn backend(&self) -> Option<Backend> {
        Some(Backend {
            binary: self.binary.clone()?,
            profile: self.profile.clone()?,
            probes: self.probes.clone(),
            live: self
                .sessions
                .iter()
                .find_map(|session| session.handle.as_ref().map(|handle| handle.client.clone())),
        })
    }

    /// `omp config` over the app's profile, once omp is found.
    pub fn config_store(&self) -> Option<Arc<ConfigStore>> {
        self.config.clone()
    }

    pub fn locked_settings(&self) -> &[String] {
        &self.locked_settings
    }

    /// Holds `keys` (omp setting paths) against writes from the settings page.
    pub fn set_locked_settings(&mut self, keys: Vec<String>, cx: &mut Context<Self>) {
        if self.locked_settings != keys {
            self.locked_settings = keys;
            cx.notify();
        }
    }

    /// Sessions with a child running, not on their way out.
    pub fn live_sessions(&self) -> usize {
        self.sessions
            .iter()
            .filter(|session| session.live() && !session.closing && !session.restarting)
            .count()
    }

    /// Raises or clears the red "tools run without asking" banner from the
    /// settings page's reading of the effective approval mode.
    pub fn set_unsafe_mode(&mut self, mode: Option<String>, cx: &mut Context<Self>) {
        if self.unsafe_mode != mode {
            self.unsafe_mode = mode;
            cx.notify();
        }
    }

    /// Raises or clears the banner for an allow rule that skips asking.
    pub fn set_unasked_rules(&mut self, setting: Option<String>, cx: &mut Context<Self>) {
        if self.unasked_rules != setting {
            self.unasked_rules = setting;
            cx.notify();
        }
    }

    /// Raises or clears the "omp has no model" banner: the providers page
    /// knows after it asked omp for its providers.
    pub fn set_no_model(&mut self, no_model: Option<NoModelCause>, cx: &mut Context<Self>) {
        if self.no_model != no_model {
            self.no_model = no_model;
            cx.notify();
        }
    }

    /// Closes the child of each live session and opens it again, so it runs
    /// on the current settings (omp reads most of them at start). A session
    /// with a running turn is left alone unless `include_busy`: that turn
    /// would be aborted. Returns how many were restarted.
    pub fn restart_live_sessions(&mut self, include_busy: bool, cx: &mut Context<Self>) -> usize {
        self.restart_sessions(include_busy, |_| true, cx)
    }

    /// As [`OmpWorkspace::restart_live_sessions`], for the live sessions
    /// `pick` chooses.
    pub(super) fn restart_sessions(
        &mut self,
        include_busy: bool,
        pick: impl Fn(&OmpSession) -> bool,
        cx: &mut Context<Self>,
    ) -> usize {
        let mut restarted = 0;
        for session in &mut self.sessions {
            if session.closing
                || session.restarting
                || (session.busy() && !include_busy)
                || !pick(session)
            {
                continue;
            }
            let Some(handle) = session.handle.clone() else {
                continue;
            };
            session.restarting = true;
            restarted += 1;
            let busy = session.busy();
            drop(runtime::spawn(async move {
                if busy {
                    let _ = tokio::time::timeout(ABORT_WAIT, handle.client.abort()).await;
                }
                handle.client.close_shared(CLOSE_GRACE).await;
            }));
        }
        if restarted > 0 {
            self.changed(cx);
        }
        restarted
    }

    /// The host, once omp is found.
    pub(super) fn host(&self) -> Option<Arc<OmpHost>> {
        self.host.clone()
    }

    /// The app's omp profile, once omp is found.
    pub(super) fn profile(&self) -> Option<&ProfileDir> {
        self.profile.as_ref()
    }

    /// Stops every pinned session. A profile allow rule takes effect in a
    /// running child (measured), so the bridge watch calls this when the
    /// profile would skip asking.
    pub(super) fn stop_pinned_sessions(&mut self, cx: &mut Context<Self>) -> usize {
        let ids = running_pinned(&self.sessions);
        let count = ids.len();
        for id in ids {
            self.close(&id, cx);
        }
        count
    }

    /// Ends the session's child (aborting a running turn first); the session
    /// leaves the open list once the child is gone.
    pub fn close(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(session) = self.session_mut(id) else {
            return;
        };
        session.closing = true;
        match session.handle.clone() {
            Some(handle) => {
                let busy = session.busy();
                drop(runtime::spawn(async move {
                    if busy {
                        let _ = tokio::time::timeout(ABORT_WAIT, handle.client.abort()).await;
                    }
                    handle.client.close_shared(CLOSE_GRACE).await;
                }));
            }
            None => {
                self.forget(id);
                self.rescan(cx);
            }
        }
        self.changed(cx);
    }

    /// Fetches the models omp offers, for the new-session and model pickers:
    /// from a live child when there is one, else from a short-lived child
    /// that saves no session and loads no tools. A list younger than
    /// [`MODELS_FRESH`] is kept as it is; an older one stays on screen while
    /// it is refreshed.
    pub fn load_models(&mut self, cx: &mut Context<Self>) {
        let fresh = self.models_at.is_some_and(|at| at.elapsed() < MODELS_FRESH);
        if self.models_loading || (fresh && matches!(self.models, Models::Ready(_))) {
            return;
        }
        if self.demo {
            self.models = Models::Ready(super::demo::models());
            self.models_at = Some(std::time::Instant::now());
            cx.notify();
            return;
        }
        let live = self
            .sessions
            .iter()
            .find_map(|session| session.handle.as_ref().map(|handle| handle.client.clone()));
        let (Some(binary), Some(profile)) = (self.binary.clone(), self.profile.clone()) else {
            return;
        };
        let probes = self.probes.clone();
        let keep = matches!(self.models, Models::Ready(_));
        if !keep {
            self.models = Models::Loading;
        }
        self.models_loading = true;
        cx.notify();
        let answer = runtime::spawn(async move {
            match live {
                Some(client) => tokio::time::timeout(
                    PICKER_TIMEOUT,
                    client.request("get_model_picker", json!({})),
                )
                .await
                .map_err(|_| AskError::failed("omp.error.picker_timeout"))?
                .map_err(AskError::of),
                None => probe_models(binary, profile, probes, PICKER_TIMEOUT).await,
            }
        });
        cx.spawn(async move |this, cx| {
            let answer = answer
                .await
                .unwrap_or_else(|_| Err(AskError::failed("omp.error.not_ready")));
            this.update(cx, |this, cx| {
                this.models_loading = false;
                match answer {
                    Ok(answer) => {
                        this.models = Models::Ready(picker_rows(&answer));
                        this.models_at = Some(std::time::Instant::now());
                        this.no_model = None;
                    }
                    // Whatever was listed before, omp has no model now.
                    Err(AskError::NoModel(cause)) => {
                        this.models = Models::NoModel(cause);
                        this.no_model = Some(cause);
                    }
                    // A refresh that fails leaves the list it had.
                    Err(AskError::Failed(error)) if keep => {
                        log::warn!("refreshing omp's models failed: {error}")
                    }
                    Err(AskError::Failed(error)) => this.models = Models::Failed(error),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn dismiss_notice(&mut self, cx: &mut Context<Self>) {
        self.notice = None;
        cx.notify();
    }

    /// The text for an open failure. An unsafe approval mode also raises the
    /// panel's red banner, and a profile without a model the banner that
    /// leads to the providers page.
    fn describe(&mut self, error: &HostError) -> String {
        let (message, unsafe_mode) = describe(error);
        if unsafe_mode.is_some() {
            self.unsafe_mode = unsafe_mode;
        }
        if let Some(cause) = no_model(error) {
            self.no_model = Some(cause);
        }
        message
    }

    /// Something a quit has to close: a host (children, its daemon) or a
    /// model-list probe.
    pub fn has_quit_work(&self) -> bool {
        self.host.is_some() || probes_in_flight(&self.probes) > 0
    }

    /// Closes omp for a quit, off the UI thread: probes first, so none can
    /// start the daemon again, then every child (running turns aborted) and
    /// the daemon. `then` runs when that is done, or after [`QUIT_WAIT`].
    pub fn close_for_quit(
        &mut self,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut App) + 'static,
    ) {
        self.quit = QuitPhase::Closing;
        cx.notify();
        let host = self.host.clone();
        let probes = self.probes.clone();
        let closed = runtime::spawn(async move {
            let closing = async {
                close_probes(&probes).await;
                if let Some(host) = host {
                    host.shutdown(true).await;
                }
            };
            if tokio::time::timeout(QUIT_WAIT, closing).await.is_err() {
                log::warn!("omp did not close within {QUIT_WAIT:?} of quitting");
            }
        });
        cx.spawn(async move |this, cx| {
            let _ = closed.await;
            this.update(cx, |this, cx| {
                this.quit = this.quit.closed();
                cx.notify();
            })
            .ok();
            cx.update(then);
        })
        .detach();
    }

    /// The app quits without the closing phase (a restart that quits
    /// directly): starts closing omp on the network runtime and waits for it
    /// at most [`QUIT_FALLBACK_WAIT`], never blocking the UI thread.
    fn close_on_exit(&mut self) -> Option<tokio::sync::oneshot::Receiver<()>> {
        if self.quit == QuitPhase::Done || !self.has_quit_work() {
            return None;
        }
        let host = self.host.clone();
        let probes = self.probes.clone();
        let (done, finished) = tokio::sync::oneshot::channel();
        runtime::handle().spawn(async move {
            close_probes(&probes).await;
            if let Some(host) = host {
                host.shutdown(true).await;
            }
            let _ = done.send(());
        });
        Some(runtime::spawn(async move {
            let _ = tokio::time::timeout(QUIT_FALLBACK_WAIT, finished).await;
        }))
    }

    fn start_demo_session(
        &mut self,
        cwd: PathBuf,
        model: Option<ModelRow>,
        cx: &mut Context<Self>,
    ) {
        let id = uuid::Uuid::new_v4().to_string();
        let mut session = OmpSession::new(id.clone(), cwd, Phase::Ready);
        session.model =
            Some(model.map_or_else(|| super::demo::DEFAULT_MODEL.to_owned(), |row| row.name));
        self.sessions.push(session);
        self.selected = Some(id);
        self.changed(cx);
    }
}

/// `<app data dir>/omp/<account>`: the profile follows the app's `--account`.
fn profile_dir() -> Option<ProfileDir> {
    let account = ::store::account::process();
    let root = account
        .data_local_dir()?
        .join(PROFILE_FOLDER)
        .join(account.name().unwrap_or(DEFAULT_ACCOUNT));
    Some(ProfileDir::new(root))
}

/// `name (provider)` of the model in a `get_state` answer.
fn model_label(state: &Value) -> Option<String> {
    let model = &state["model"];
    let name = model["name"].as_str().or_else(|| model["id"].as_str())?;
    Some(match model["provider"].as_str() {
        Some(provider) => format!("{name} · {provider}"),
        None => name.to_owned(),
    })
}

/// Where the providers page sends its requests; see
/// [`OmpWorkspace::backend`].
#[derive(Clone)]
pub struct Backend {
    pub binary: OmpBinary,
    pub profile: ProfileDir,
    probes: ProbeSet,
    live: Option<Arc<RpcClient>>,
}

impl Backend {
    /// Read new provider configuration and credentials in a fresh child.
    pub(super) fn without_live_client(mut self) -> Self {
        self.live = None;
        self
    }

    /// Runs `work` on a live session's client, or on a probe child.
    pub async fn with_client<T, F>(
        self,
        work: impl FnOnce(Arc<RpcClient>) -> F,
    ) -> Result<T, AskError>
    where
        F: std::future::Future<Output = Result<T, RpcError>>,
    {
        match self.live {
            Some(client) => tokio::time::timeout(PICKER_TIMEOUT, work(client))
                .await
                .map_err(|_| AskError::failed("omp.error.picker_timeout"))?
                .map_err(AskError::of),
            None => {
                probe_client(self.binary, self.profile, self.probes, PICKER_TIMEOUT, work).await
            }
        }
    }
}

/// `get_model_picker` from a child started only for it; see [`probe_client`].
pub async fn probe_models(
    binary: OmpBinary,
    profile: ProfileDir,
    probes: ProbeSet,
    limit: Duration,
) -> Result<Value, AskError> {
    probe_client(binary, profile, probes, limit, |client| async move {
        client.request("get_model_picker", json!({})).await
    })
    .await
}

/// Runs `work` on a client of a child started only for it, in the profile
/// root, within `limit` from start to answer. On expiry the child is killed.
/// The child is registered in `probes`, so a quit closes it before the daemon
/// is stopped, and once the set is closed no probe starts.
/// [`AskError::NoModel`] when omp starts no child because the profile has no
/// model: the child only ever answers `work`, it is never sent a prompt.
pub async fn probe_client<T, F>(
    binary: OmpBinary,
    profile: ProfileDir,
    probes: ProbeSet,
    limit: Duration,
    work: impl FnOnce(Arc<RpcClient>) -> F,
) -> Result<T, AskError>
where
    F: std::future::Future<Output = Result<T, RpcError>>,
{
    let (_slot, provider_keys) = {
        let mut state = probes_lock(&probes);
        if state.closed {
            return Err(AskError::failed("omp.error.not_ready"));
        }
        state.in_flight += 1;
        (ProbeSlot(probes.clone()), state.provider_keys)
    };
    let deadline = tokio::time::Instant::now() + limit;
    profile
        .ensure()
        .map_err(|error| AskError::Failed(error.to_string()))?;
    let mut env = profile.child_env(std::env::vars_os());
    if let Some(lookup) = provider_keys {
        env = ::omp::models::inject_provider_keys(profile.clone(), env, lookup).await;
    }
    let config = SpawnConfig {
        binary: binary.path,
        args: PICKER_ARGS.iter().map(Into::into).collect(),
        env,
        cwd: profile.root().to_path_buf(),
        startup_timeout: deadline.saturating_duration_since(tokio::time::Instant::now()),
    };
    let (client, _events) = RpcClient::spawn(config).await.map_err(AskError::of)?;
    let client = Arc::new(client);
    let closed = {
        let mut state = probes_lock(&probes);
        if !state.closed {
            state.running.push(client.clone());
        }
        state.closed
    };
    if closed {
        client.close_shared(Duration::ZERO).await;
        return Err(AskError::failed("omp.error.not_ready"));
    }
    let answer = tokio::time::timeout_at(deadline, work(client.clone())).await;
    probes_lock(&probes)
        .running
        .retain(|running| !Arc::ptr_eq(running, &client));
    match answer {
        Ok(answer) => {
            client.close_shared(Duration::from_secs(2)).await;
            answer.map_err(AskError::of)
        }
        Err(_) => {
            client.close_shared(Duration::ZERO).await;
            Err(AskError::failed("omp.error.picker_timeout"))
        }
    }
}

/// Closes the model-list children and keeps new ones from starting; returns
/// once none is left.
pub async fn close_probes(probes: &ProbeSet) {
    let running = {
        let mut state = probes_lock(probes);
        state.closed = true;
        std::mem::take(&mut state.running)
    };
    for client in running {
        client.close_shared(Duration::ZERO).await;
    }
    loop {
        let notified = probes.1.notified();
        if probes_in_flight(probes) == 0 {
            return;
        }
        notified.await;
    }
}

/// Why, when a session did not open because omp has no model it can use
/// ([`RpcError::no_model_cause`]).
pub fn no_model(error: &HostError) -> Option<NoModelCause> {
    match error {
        HostError::Rpc(error) => error.no_model_cause(),
        _ => None,
    }
}

/// What an open failure says, and the approval mode it found when that is
/// the problem: the panel then shows its red banner.
pub fn describe(error: &HostError) -> (String, Option<String>) {
    let message = match error {
        HostError::UnsafeApprovalMode { found } => {
            return (
                tr_with("omp.error.unsafe", &[("mode", found.as_str())]),
                Some(found.clone()),
            );
        }
        HostError::WorkingDirMissing(path) => tr_with(
            "omp.error.no_folder",
            &[("path", path.display().to_string().as_str())],
        ),
        HostError::InUse => tr("omp.error.in_use"),
        HostError::TeamsToolsAllowed { tools } => tr_with(
            "omp.error.bridge_allowed",
            &[("tools", tools.join(", ").as_str())],
        ),
        HostError::ProfileUnprotected => tr("omp.error.bridge_unprotected"),
        HostError::BashPatternsAllowed { patterns } => tr_with(
            "omp.error.bridge_bash_allowed",
            &[("patterns", patterns.join(", ").as_str())],
        ),
        HostError::TooManyLive => tr("omp.error.too_many"),
        HostError::ModelRestore { saved } => {
            tr_with("omp.error.model_restore", &[("model", saved.as_str())])
        }
        HostError::ShuttingDown => tr("omp.error.not_ready"),
        HostError::OpenTimeout => tr("omp.error.open_timeout"),
        HostError::Profile(error) => tr_with(
            "omp.error.profile",
            &[("error", error.to_string().as_str())],
        ),
        HostError::Cli(message) => tr_with("omp.error.omp", &[("error", message.as_str())]),
        HostError::Rpc(error) => match error.no_model_cause() {
            // Not omp's exit status: what is missing, and the banner leads
            // to where it is fixed.
            Some(cause) => no_model_text(cause),
            None => tr_with("omp.error.omp", &[("error", error.to_string().as_str())]),
        },
    };
    (message, None)
}

/// The sessions whose child runs pinned and is not on its way out: what the
/// bridge watch stops when a profile rule would skip asking.
fn running_pinned(sessions: &[OmpSession]) -> Vec<String> {
    sessions
        .iter()
        .filter(|session| session.live() && session.pinned() && !session.closing())
        .map(|session| session.id.clone())
        .collect()
}

/// The red banner's text for an unsafe approval mode.
pub fn unsafe_banner(mode: &str) -> String {
    tr_with("omp.banner.unsafe", &[("mode", mode)])
}

/// The red banner's text for an allow rule in `setting`. Only a pinned start
/// (the Teams bridge on) is refused for such a rule, so only then does the
/// banner say that sessions stay closed.
pub fn unasked_banner(setting: &str, pinned: bool) -> String {
    let key = if pinned {
        "omp.banner.unasked_pinned"
    } else {
        "omp.banner.unasked"
    };
    tr_with(key, &[("setting", setting)])
}

#[cfg(test)]
pub(crate) mod tests {
    use app_widgets::views::app_hooks;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use ::omp::{
        EndReason, Event, ExitInfo, HostError, HostEvent, NoModelCause, OmpBinary, ProfileDir,
        RpcError, UiAnswer, UiRequest, Version,
    };
    use serde_json::json;

    use super::{
        AskError, Effect, OmpSession, OmpWorkspace, Phase, ProbeSet, QuitPhase, QuitStep,
        SESSION_NAME_CHARS, close_probes, describe, name_from_prompt, no_model, picker_rows,
        probe_models, probes_in_flight, probes_lock, running_pinned, shows, unasked_banner,
        unsafe_banner,
    };

    fn session() -> OmpSession {
        OmpSession::new("s1".into(), "/work/demo".into(), Phase::Ready)
    }

    fn request(id: &str, method: &str, approval: bool, options: &[&str]) -> UiRequest {
        UiRequest {
            id: id.into(),
            method: method.into(),
            title: Some("Allow tool: bash".into()),
            options: options.iter().map(|o| (*o).to_owned()).collect(),
            approval,
            tool_call_id: approval.then(|| "c1".to_owned()),
            raw: json!({}),
        }
    }

    fn apply(session: &mut OmpSession, event: Event) -> Vec<Effect> {
        let mut effects = Vec::new();
        session.apply(HostEvent::Event(event), &mut effects);
        effects
    }

    fn end(session: &mut OmpSession, reason: EndReason) -> Vec<Effect> {
        let mut effects = Vec::new();
        session.apply(
            HostEvent::Ended {
                reason,
                info: ExitInfo {
                    status: Some(1),
                    stderr_tail: vec!["a".into(), "b".into(), "c".into(), "boom".into()],
                },
            },
            &mut effects,
        );
        effects
    }

    #[gpui_kit::test]
    fn the_rail_count_follows_the_waiting_dialogs(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::AppContext as _;

        let store = std::sync::Arc::new(store::Store::open_in_memory().expect("in-memory store"));
        let mode = crate::app_state::Mode {
            demo: true,
            ..Default::default()
        };
        let (workspace, before) = cx.update(|cx| {
            let app = cx.new(|_| crate::app_state::AppState::new(store, mode));
            let workspace = super::workspace_or_install(&app, cx);
            (workspace, app_hooks::omp_pending(cx))
        });
        workspace.update(cx, |workspace, cx| {
            let session = workspace.sessions.first_mut().expect("a demo session");
            let approval = request("rail-1", "select", true, &["Approve", "Deny"]);
            apply(session, Event::UiRequest(approval));
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| app_hooks::omp_pending(cx)), before + 1);
    }

    #[test]
    fn a_tool_approval_is_shown_and_never_answered_for_the_user() {
        let mut session = session();
        let approval = request("r1", "select", true, &["Approve", "Deny"]);
        assert!(apply(&mut session, Event::UiRequest(approval)).is_empty());
        assert_eq!(session.approvals.pending().len(), 1);
        // Even without options it waits for the user.
        let bare = request("r2", "select", true, &[]);
        assert!(shows(&bare));
        assert!(apply(&mut session, Event::UiRequest(bare)).is_empty());
        assert_eq!(session.approvals.pending().len(), 2);
    }

    #[test]
    fn input_and_editor_are_shown_and_answered_once() {
        let mut session = session();
        for (method, text) in [("input", "hello"), ("editor", "first\nsecond")] {
            let request = request(method, method, false, &[]);
            assert!(apply(&mut session, Event::UiRequest(request)).is_empty());
            let value = UiAnswer::Value(text.into());
            assert_eq!(session.answer(method, value.clone()).unwrap().answer, value);
            assert!(session.answer(method, UiAnswer::Cancelled).is_none());
        }
    }

    #[test]
    fn recorded_form_and_ask_are_shown_and_unknown_form_does_not_remove_them() {
        let mut session = session();
        let raw: serde_json::Value =
            serde_json::from_str(include_str!("../../../omp/tests/fixtures/form.jsonl")).unwrap();
        for method in ["form", "ask"] {
            let mut supported = request(method, method, false, &[]);
            supported.raw = if method == "form" {
                raw.clone()
            } else {
                json!({"questions": [{"id": "color", "question": "Color?", "options": [{"label": "Green"}], "multi": false}]})
            };
            assert!(apply(&mut session, Event::UiRequest(supported)).is_empty());
        }
        let mut unsupported = request("unknown", "form", false, &[]);
        unsupported.raw = json!({"html": "<form><input type=file name=upload></form>"});
        assert_eq!(
            apply(&mut session, Event::UiRequest(unsupported)),
            [Effect::Cancel("unknown".into())]
        );
        for method in ["form", "ask"] {
            let answer =
                if method == "ask" {
                    UiAnswer::Ask(vec![::omp::AskAnswer {
                        id: "color".into(),
                        selected_options: vec!["Green".into()],
                        custom_input: None,
                    }])
                } else {
                    UiAnswer::Data(json!({
                "project": "demo", "region": "eu", "checks": ["lint"], "environment": "prod"
            }).as_object().unwrap().clone())
                };
            assert_eq!(
                session.answer(method, answer.clone()).unwrap().answer,
                answer
            );
        }
    }

    #[test]
    fn requests_the_panel_cannot_show_are_cancelled_and_presentation_ignored() {
        let mut session = session();
        for method in ["form", "ask", "from_the_future"] {
            let effects = apply(
                &mut session,
                Event::UiRequest(request(method, method, false, &[])),
            );
            assert_eq!(effects, [Effect::Cancel(method.to_owned())], "{method}");
        }
        for method in ["setWidget", "notify", "open_url"] {
            assert!(
                apply(
                    &mut session,
                    Event::UiRequest(request(method, method, false, &[]))
                )
                .is_empty(),
                "{method} takes no answer"
            );
        }
        let confirm = request("c", "confirm", false, &[]);
        assert!(apply(&mut session, Event::UiRequest(confirm)).is_empty());
        assert_eq!(session.approvals.pending().len(), 1);
        assert!(session.transcript.rows().is_empty());
    }

    #[test]
    fn a_cancelled_or_answered_dialog_does_not_come_back() {
        let mut session = session();
        let approval = request("r1", "select", true, &["Approve", "Deny"]);
        apply(&mut session, Event::UiRequest(approval.clone()));
        apply(
            &mut session,
            Event::UiCancel {
                target_id: "r1".into(),
            },
        );
        assert!(session.approvals.pending().is_empty());
        assert!(
            session.approvals.answer("r1").is_none(),
            "a click after omp timed the dialog out sends nothing"
        );
        apply(&mut session, Event::UiRequest(approval));
        assert!(
            session.approvals.pending().is_empty(),
            "re-delivered after the cancel"
        );

        let second = request("r2", "select", true, &["Approve", "Deny"]);
        apply(&mut session, Event::UiRequest(second.clone()));
        assert!(session.approvals.answer("r2").is_some());
        assert!(session.approvals.answer("r2").is_none(), "answered twice");
        apply(&mut session, Event::UiRequest(second));
        assert!(session.approvals.pending().is_empty());
    }

    #[test]
    fn a_crash_clears_the_dialogs_and_shows_the_stderr_tail() {
        let mut session = session();
        apply(
            &mut session,
            Event::UiRequest(request("r1", "select", true, &["Approve"])),
        );
        apply(
            &mut session,
            Event::Agent {
                kind: "agent_start".into(),
                raw: json!({"type":"agent_start"}),
            },
        );
        assert!(session.busy());
        let effects = end(&mut session, EndReason::Crashed);
        assert_eq!(effects, [Effect::Rescan]);
        assert!(session.approvals.pending().is_empty());
        assert!(!session.busy() && !session.live());
        assert_eq!(
            session.phase,
            Phase::Crashed {
                stderr: vec!["b".into(), "c".into(), "boom".into()]
            }
        );
        // The re-delivered request of the dead child opens no card.
        apply(
            &mut session,
            Event::UiRequest(request("r1", "select", true, &["Approve"])),
        );
        assert!(session.approvals.pending().is_empty());
    }

    #[test]
    fn parking_and_eviction_end_the_child_without_a_banner() {
        for reason in [EndReason::Parked, EndReason::Evicted, EndReason::Shutdown] {
            let mut session = session();
            assert_eq!(end(&mut session, reason), [Effect::Rescan]);
            assert_eq!(session.phase, Phase::Ready, "{reason:?}");
        }
        let mut session = session();
        end(&mut session, EndReason::Overflow);
        assert!(matches!(session.phase, Phase::Crashed { .. }));
    }

    #[test]
    fn the_end_of_a_child_the_user_closed_is_not_a_crash() {
        let mut session = session();
        session.closing = true;
        assert_eq!(end(&mut session, EndReason::Crashed), [Effect::Closed]);
        assert_eq!(session.phase, Phase::Ready);
    }

    #[test]
    fn a_child_closed_for_a_restart_comes_back_and_is_no_crash() {
        let mut session = session();
        session.restarting = true;
        assert_eq!(end(&mut session, EndReason::Crashed), [Effect::Resume]);
        assert_eq!(session.phase, Phase::Ready);
        assert!(!session.restarting);
        // The next end is an ordinary one again.
        assert_eq!(end(&mut session, EndReason::Crashed), [Effect::Rescan]);
        assert!(matches!(session.phase, Phase::Crashed { .. }));
    }

    #[test]
    fn busy_follows_the_turn_and_settles() {
        let mut session = session();
        session.prompt_pending = true;
        assert!(session.busy());
        apply(
            &mut session,
            Event::Agent {
                kind: "agent_start".into(),
                raw: json!({"type":"agent_start"}),
            },
        );
        apply(
            &mut session,
            Event::PromptResult {
                id: None,
                status: ::omp::PromptStatus::Completed,
                error: None,
            },
        );
        assert!(session.busy(), "the agent still runs");
        let effects = apply(&mut session, Event::SessionSettled);
        assert!(!session.busy());
        assert_eq!(effects, [Effect::Rescan]);
    }

    #[test]
    fn a_session_without_a_title_is_named_from_its_first_prompt() {
        assert_eq!(
            name_from_prompt("Fix the flaky test\nand explain why", None).as_deref(),
            Some("Fix the flaky test")
        );
        assert_eq!(
            name_from_prompt("\n\n   Split lex()  \nrest", None).as_deref(),
            Some("Split lex()"),
            "the first line with text, trimmed"
        );
        let long = name_from_prompt(&"a".repeat(70), None).unwrap();
        assert_eq!(long.chars().count(), SESSION_NAME_CHARS);
        assert_eq!(
            name_from_prompt(&"é".repeat(61), None),
            Some("é".repeat(60)),
            "counted in characters, cut on a character"
        );
        let spaced = format!("{} tail", "x".repeat(59));
        assert_eq!(
            name_from_prompt(&spaced, None),
            Some("x".repeat(59)),
            "no trailing space after the cut"
        );
        assert_eq!(
            name_from_prompt("-rf everything", None).as_deref(),
            Some("-rf everything")
        );
        assert_eq!(name_from_prompt(" \n\t", None), None);
        assert_eq!(name_from_prompt("A prompt", Some("Saved title")), None);
        assert_eq!(
            name_from_prompt("A prompt", Some("  ")).as_deref(),
            Some("A prompt"),
            "a blank title is no title"
        );
    }

    #[test]
    fn only_the_first_prompt_of_an_untitled_session_names_it() {
        let mut fresh = session();
        assert_eq!(
            fresh.name_from("First prompt", None).as_deref(),
            Some("First prompt")
        );
        assert_eq!(fresh.name_from("Second prompt", None), None);
        assert_eq!(fresh.name.as_deref(), Some("First prompt"));

        let mut saved = session();
        assert_eq!(
            saved.name_from("A prompt", Some("Refactor the parser")),
            None
        );
        assert!(saved.name.is_none());
    }

    #[test]
    fn an_answer_goes_out_once_and_never_for_a_card_that_is_gone() {
        let mut session = session();
        let approval = request("r1", "select", true, &["Approve", "Deny"]);
        assert!(
            apply(&mut session, Event::UiRequest(approval)).is_empty(),
            "nothing is answered for the user"
        );
        let reply = session
            .answer("r1", UiAnswer::Value("Deny".into()))
            .expect("the card answers");
        assert_eq!(reply.request.id, "r1");
        assert_eq!(reply.answer, UiAnswer::Value("Deny".into()));
        assert!(
            session
                .answer("r1", UiAnswer::Value("Approve".into()))
                .is_none(),
            "a second click sends nothing"
        );

        apply(
            &mut session,
            Event::UiRequest(request("r2", "select", true, &["Approve"])),
        );
        apply(
            &mut session,
            Event::UiCancel {
                target_id: "r2".into(),
            },
        );
        assert!(
            session
                .answer("r2", UiAnswer::Value("Approve".into()))
                .is_none(),
            "omp cancelled it (timeout): nothing is sent"
        );

        apply(
            &mut session,
            Event::UiRequest(request("r3", "select", true, &["Approve"])),
        );
        end(&mut session, EndReason::Crashed);
        assert!(
            session
                .answer("r3", UiAnswer::Value("Approve".into()))
                .is_none(),
            "its child ended: nothing is sent"
        );
    }

    #[test]
    fn an_unsafe_approval_mode_raises_the_red_banner() {
        let (message, unsafe_mode) = describe(&HostError::UnsafeApprovalMode {
            found: "yolo".into(),
        });
        assert_eq!(unsafe_mode.as_deref(), Some("yolo"));
        assert!(message.contains("yolo"), "{message}");
        let banner = unsafe_banner("yolo");
        assert!(
            banner.contains("yolo") && banner.contains("tools.approvalMode"),
            "{banner}"
        );
        for error in [
            HostError::InUse,
            HostError::TooManyLive,
            HostError::OpenTimeout,
        ] {
            assert!(describe(&error).1.is_none(), "{error}");
        }
    }

    /// An allow rule keeps sessions closed only while the Teams bridge pins
    /// the approval mode: without the pin the host checks no rule, and the
    /// banner must not say that sessions stay closed.
    #[test]
    fn the_allow_rule_banner_promises_closed_sessions_only_while_pinned() {
        let closed = "Sessions stay closed";
        let pinned = unasked_banner("bash.patterns", true);
        let plain = unasked_banner("bash.patterns", false);
        assert!(pinned.contains(closed), "{pinned}");
        assert!(!plain.contains(closed), "{plain}");
        for banner in [&pinned, &plain] {
            assert!(banner.contains("bash.patterns"), "{banner}");
        }
    }

    /// The first stderr line of omp 19.8.1 on a profile without a model.
    const NO_MODEL_STDERR: &str = "No default model selected. Use /login, set an API key environment variable, or select a local model with /model or --model.";

    /// And where `enabledModels` matches no model with credentials.
    const NO_ENABLED_STDERR: &str = "No model available matching enabledModels (anthropic/*) with usable credentials. Configure auth for an allowed provider or adjust enabledModels.";

    fn exited(stderr: &str) -> HostError {
        HostError::Rpc(RpcError::Exited(ExitInfo {
            status: Some(1),
            stderr_tail: vec![stderr.to_owned()],
        }))
    }

    #[test]
    fn a_start_without_a_model_names_what_is_missing_and_not_omps_exit() {
        let error = exited(NO_MODEL_STDERR);
        assert_eq!(no_model(&error), Some(NoModelCause::NoModel));
        let (message, unsafe_mode) = describe(&error);
        assert!(unsafe_mode.is_none());
        assert!(message.contains("no model"), "{message}");
        assert!(
            !message.contains("exited") && !message.contains("No default model selected"),
            "omp's own exit text is shown: {message}"
        );
        // enabledModels that matches nothing is not a new profile: the text
        // names the setting, and does not tell a signed-in user to sign in.
        let filtered = exited(NO_ENABLED_STDERR);
        assert_eq!(no_model(&filtered), Some(NoModelCause::EnabledModels));
        let (message, _) = describe(&filtered);
        assert!(message.contains("enabledModels"), "{message}");
        assert!(!message.contains("no model yet"), "{message}");
        assert!(
            !message.contains("exited") && !message.contains("usable credentials"),
            "omp's own exit text is shown: {message}"
        );
        // Every other exit keeps its text and raises nothing.
        let crash = exited("panic: something else");
        assert_eq!(no_model(&crash), None);
        let (message, _) = describe(&crash);
        assert!(message.contains("exited"), "{message}");
        assert_eq!(no_model(&HostError::InUse), None);
    }

    /// A stand-in for omp that writes `stderr` and exits with status 1.
    #[cfg(unix)]
    fn failing_omp(dir: &Path, stderr: &str) -> OmpBinary {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("omp");
        std::fs::write(&path, format!("#!/bin/sh\necho '{stderr}' >&2\nexit 1\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        OmpBinary {
            path,
            version: Version {
                major: 19,
                minor: 7,
                patch: 1,
            },
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn asking_omp_on_a_profile_without_a_model_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let listed = probe_models(
            failing_omp(dir.path(), NO_MODEL_STDERR),
            ProfileDir::new(dir.path().join("profile")),
            ProbeSet::default(),
            Duration::from_secs(20),
        )
        .await;
        assert_eq!(listed, Err(AskError::NoModel(NoModelCause::NoModel)));
        let text = AskError::NoModel(NoModelCause::NoModel).to_string();
        assert!(text.contains("no model"), "{text}");

        let dir = tempfile::tempdir().unwrap();
        let listed = probe_models(
            failing_omp(dir.path(), NO_ENABLED_STDERR),
            ProfileDir::new(dir.path().join("profile")),
            ProbeSet::default(),
            Duration::from_secs(20),
        )
        .await;
        assert_eq!(listed, Err(AskError::NoModel(NoModelCause::EnabledModels)));
        let text = AskError::NoModel(NoModelCause::EnabledModels).to_string();
        assert!(text.contains("enabledModels"), "{text}");
        // The notes the providers page shows for the two causes exist.
        for cause in [NoModelCause::NoModel, NoModelCause::EnabledModels] {
            let key = state::omp::ListState::Unanswered(cause).note_key().unwrap();
            assert_ne!(crate::i18n::tr(key), key, "{key} has no text");
        }

        let dir = tempfile::tempdir().unwrap();
        let listed = probe_models(
            failing_omp(dir.path(), "panic: something else"),
            ProfileDir::new(dir.path().join("profile")),
            ProbeSet::default(),
            Duration::from_secs(20),
        )
        .await;
        assert!(
            matches!(&listed, Err(AskError::Failed(text)) if text.contains("exited")),
            "{listed:?}"
        );
    }

    #[test]
    fn a_quit_asks_closes_then_goes_on() {
        use QuitPhase::{Agreed, Asking, Closing, Done, Idle};
        use QuitStep::{Ask, Close, Proceed, Wait};
        // A running turn asks; "Stop and quit" holds while the quit waits for
        // something else; at its end omp closes, and then the app goes.
        assert_eq!(Idle.on_request(1, false), Ask);
        let asking = Idle.after(Ask);
        assert_eq!(asking, Asking);
        assert_eq!(asking.on_request(1, true), Wait, "the question shows");
        let agreed = asking.answered(true);
        assert_eq!(agreed, Agreed);
        assert_eq!(agreed.on_request(1, false), Proceed, "asked once");
        assert_eq!(agreed.on_leaving(true), Close);
        let closing = agreed.after(Close);
        assert_eq!(closing, Closing);
        assert_eq!(closing.on_request(1, false), Wait);
        assert_eq!(closing.on_leaving(true), Wait);
        let done = closing.closed();
        assert_eq!(done, Done);
        assert_eq!(done.on_request(1, false), Proceed);
        assert_eq!(done.on_leaving(true), Proceed);
        // Cancel and Escape keep the app open.
        assert_eq!(Asking.answered(false), Idle);
        // So does whatever else ends the quit after the answer.
        assert_eq!(Agreed.cancelled(), Idle);
        assert_eq!(Closing.cancelled(), Closing);
        assert_eq!(Asking.cancelled(), Asking, "its question is still open");
        // A question that went away with its window asks again.
        assert_eq!(Asking.on_request(1, false), Ask);
        // No turn but children or a daemon: close without asking.
        assert_eq!(Idle.on_request(0, false), Proceed);
        assert_eq!(Idle.on_leaving(true), Close);
        // Nothing of omp's: quit at once.
        assert_eq!(Idle.on_leaving(false), Proceed);
        // A new message after a quit that did not happen asks again.
        assert_eq!(Done.sent(), Idle);
        assert_eq!(Asking.sent(), Asking);
        assert_eq!(Closing.sent(), Closing);
        // Answers and ends outside their phase change nothing.
        assert_eq!(Closing.answered(false), Closing);
        assert_eq!(Idle.closed(), Idle);
    }

    /// A stand-in for omp that starts, negotiates protocol v2 and then never
    /// answers: writes its pid next to itself. `omp config get` answers the
    /// asking mode and no other setting.
    #[cfg(unix)]
    fn silent_omp(dir: &Path) -> (OmpBinary, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("omp");
        let script = concat!(
            "#!/bin/sh\n",
            "if [ \"$1\" = config ]; then\n",
            "  case \"$3\" in\n",
            "    tools.approvalMode) echo '{\"value\":\"always-ask\"}' ;;\n",
            "    *) echo '{\"value\":null}' ;;\n",
            "  esac\n",
            "  exit 0\n",
            "fi\n",
            "echo $$ > \"$0.pid\"\n",
            "echo '{\"type\":\"ready\",\"protocolVersion\":1,\"supportedProtocolVersions\":[1,2]}'\n",
            "read -r line\n",
            "id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\"\\([^\"]*\\)\".*/\\1/p')\n",
            "printf '{\"id\":\"%s\",\"type\":\"response\",\"command\":\"negotiate_protocol\",\"success\":true,\"data\":{\"protocolVersion\":2}}\\n' \"$id\"\n",
            // Fd 3 keeps the child's stdout open, as omp keeps its own.
            "exec 3>&1\n",
            "exec cat > /dev/null\n",
        );
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let binary = OmpBinary {
            path: path.clone(),
            version: Version {
                major: 19,
                minor: 7,
                patch: 1,
            },
        };
        (binary, path.with_extension("pid"))
    }

    /// Gives the workspace a host of its own, as after omp was found, and with `turn` a session
    /// whose turn runs.
    #[cfg(unix)]
    pub(crate) fn give_host(
        workspace: &mut OmpWorkspace,
        dir: &Path,
        turn: bool,
    ) -> std::sync::Arc<::omp::OmpHost> {
        let (binary, _) = silent_omp(dir);
        let profile = ProfileDir::new(dir.join("profile"));
        let host = std::sync::Arc::new(::omp::OmpHost::new(
            binary,
            profile,
            ::omp::HostLimits::default(),
        ));
        workspace.demo = false;
        workspace.host = Some(host.clone());
        if turn {
            let mut session = OmpSession::new("busy".into(), dir.to_owned(), Phase::Ready);
            session.handle = Some(takes_session(&host, dir).expect("the stand-in starts"));
            session.agent_running = true;
            workspace.sessions = vec![session];
        }
        host
    }

    /// Starts a session, which a host that was told to shut down refuses.
    #[cfg(unix)]
    pub(crate) fn takes_session(
        host: &::omp::OmpHost,
        dir: &Path,
    ) -> Result<::omp::SessionHandle, HostError> {
        crate::runtime::handle().block_on(host.start_session(dir.to_owned(), None))
    }

    /// A profile allow rule takes effect in a running pinned child, so the
    /// bridge watch stops those. It stops no session that runs without the
    /// pin (it has no Teams tools), none already closing and none without a
    /// child.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_bridge_watch_stops_the_running_pinned_sessions_and_no_other() {
        use ::omp::{HostLimits, OmpHost};

        let dir = tempfile::tempdir().unwrap();
        let (binary, _) = silent_omp(dir.path());
        let profile = ProfileDir::new(dir.path().join("profile"));
        let host = |pin: Option<&str>| {
            OmpHost::new(binary.clone(), profile.clone(), HostLimits::default())
                .with_approval_pin(pin.map(str::to_owned))
        };
        let (pinned_host, plain_host) = (host(Some("always-ask")), host(None));
        let cwd = dir.path().to_path_buf();
        let pinned = pinned_host.start_session(cwd.clone(), None).await.unwrap();
        let plain = plain_host.start_session(cwd.clone(), None).await.unwrap();
        let open = |id: &str, handle: Option<&::omp::SessionHandle>| {
            let mut session = OmpSession::new(id.into(), cwd.clone(), Phase::Ready);
            session.handle = handle.cloned();
            session
        };
        let mut closing = open("closing", Some(&pinned));
        closing.closing = true;
        let sessions = [
            open("pinned", Some(&pinned)),
            open("plain", Some(&plain)),
            closing,
            open("parked", None),
        ];

        let stopped = running_pinned(&sessions);

        drop(sessions);
        pinned_host.shutdown(false).await;
        plain_host.shutdown(false).await;
        assert_eq!(stopped, ["pinned"]);
    }

    #[cfg(unix)]
    fn gone(pid_file: &Path) -> bool {
        let pid = std::fs::read_to_string(pid_file).unwrap();
        !Path::new(&format!("/proc/{}", pid.trim())).exists()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_model_list_that_never_comes_times_out_and_its_child_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let (binary, pid_file) = silent_omp(dir.path());
        let probes = ProbeSet::default();
        let started = std::time::Instant::now();
        let listed = probe_models(
            binary,
            ProfileDir::new(dir.path().join("profile")),
            probes.clone(),
            Duration::from_millis(800),
        )
        .await;
        assert!(listed.is_err(), "{listed:?}");
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(gone(&pid_file), "the child is killed");
        assert_eq!(probes_in_flight(&probes), 0);
        assert!(probes_lock(&probes).running.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn closing_the_probes_kills_a_running_one_and_starts_no_other() {
        let dir = tempfile::tempdir().unwrap();
        let (binary, pid_file) = silent_omp(dir.path());
        let profile = ProfileDir::new(dir.path().join("profile"));
        let probes = ProbeSet::default();
        let running = tokio::spawn(probe_models(
            binary.clone(),
            profile.clone(),
            probes.clone(),
            Duration::from_secs(60),
        ));
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while probes_lock(&probes).running.is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "the probe never started"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::timeout(Duration::from_secs(10), close_probes(&probes))
            .await
            .expect("close_probes returns once the probe is gone");
        assert!(running.await.unwrap().is_err());
        assert!(gone(&pid_file), "the running probe's child is killed");
        assert!(
            probe_models(binary, profile, probes, Duration::from_secs(60))
                .await
                .is_err(),
            "no probe starts once quitting closed the set"
        );
    }

    #[test]
    fn picker_rows_read_the_model_picker_answer() {
        let answer = json!({"recent":0,"total":2,"rows":[
            {"provider":"llama.cpp","id":"qwen","name":"qwen","thinking":["off"],"thinkingLevel":"off"},
            {"provider":"stub","id":"stub-model","name":"Stub","current":true},
            {"provider":"broken"}
        ]});
        let rows = picker_rows(&answer);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "qwen");
        assert!(!rows[0].current);
        assert_eq!(rows[1].model_ref().provider, "stub");
        assert_eq!(rows[1].model_ref().model_id, "stub-model");
        assert!(rows[1].current);
        assert!(picker_rows(&json!({})).is_empty());
    }
}
