//! The phone rail's call service (spec 7.3): starts baresip under the supervisor, feeds its
//! events into the [`CallModel`], writes one history row per finished call, and tracks the SIP
//! registration for the setup page.
//!
//! Commands go through the [`Engine`] trait so tests can run without baresip; the real engine
//! is [`SupervisorHandle`]. Nothing here holds a lock across an await.

use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use chrono::Utc;
use phone_core::Transport;
use phone_core::{
    CountryCode, DialError, Dialable, NumberError, PhoneNumber, SipRegistration, SmsPeer,
};
use phone_sip::{
    AccountError, AccountLine, BaresipBinary, BinaryError, CallId, Command, ControlError,
    DtmfDigits, EngineState, PrivateProfile, Response, SipEvent, Supervisor, SupervisorHandle,
    locate, pick_loopback_port,
};
use phone_store::{CallResult, PhoneStore};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use super::call_model::{CallEnd, CallModel, CallNotice, CallRow, CallState};
use super::credentials::{CredError, load_sip_password_async, scrubber_for_async};
use super::settings::PhoneSettings;
use super::setup::{BaresipStatus, RegState};

pub type EngineFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Response, ControlError>> + Send + 'a>>;

/// Where commands go. [`SupervisorHandle`] in the app, a recorder in tests.
pub trait Engine: Send + Sync {
    fn send(&self, cmd: Command) -> EngineFuture<'_>;
}

impl Engine for SupervisorHandle {
    fn send(&self, cmd: Command) -> EngineFuture<'_> {
        Box::pin(self.command(cmd))
    }
}

/// Why a dial was not placed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialUiError {
    /// An emergency number; nothing was sent.
    Emergency,
    Number(NumberError),
    /// baresip refused the dial (its text, secrets scrubbed).
    Refused(String),
    /// The engine is not running or did not answer.
    Engine(String),
}

impl std::fmt::Display for DialUiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Emergency => f.write_str("emergency numbers cannot be dialled from this app"),
            Self::Number(e) => e.fmt(f),
            Self::Refused(t) => write!(f, "the call was refused: {t}"),
            Self::Engine(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for DialUiError {}

/// Why an in-call command was not sent or did not work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallError {
    UnknownCall,
    /// The call is not in a state the command applies to.
    WrongState,
    /// `mute` and DTMF act on baresip's current call, which this is not.
    NotCurrent,
    BadDigits,
    Refused(String),
    Engine(String),
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownCall => f.write_str("no such call"),
            Self::WrongState => f.write_str("the call is not in a state that allows this"),
            Self::NotCurrent => f.write_str("this is not the active call"),
            Self::BadDigits => f.write_str("DTMF digits must be 0-9, *, #, A-D"),
            Self::Refused(t) => write!(f, "refused: {t}"),
            Self::Engine(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for CallError {}

/// Maps the located-binary result into the setup view's status.
pub fn baresip_status(found: &Result<BaresipBinary, BinaryError>) -> BaresipStatus {
    match found {
        Ok(_) => BaresipStatus::Found,
        Err(BinaryError::TooOld { found, need }) => BaresipStatus::TooOld {
            found: found.clone(),
            need: need.clone(),
        },
        Err(
            BinaryError::NotFound | BinaryError::NotExecutable(_) | BinaryError::VersionUnreadable,
        ) => BaresipStatus::Missing,
    }
}

/// A reason that names a TLS or certificate failure. baresip reports a failed server
/// verification as `Protocol error` (spike t1).
pub fn is_tls_failure(reason: &str) -> bool {
    let r = reason.to_ascii_lowercase();
    r == "protocol error"
        || ["tls", "ssl", "certificate", "x509", "verif"]
            .iter()
            .any(|k| r.contains(k))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LastReg {
    None,
    Ok,
    Failed(String),
    Certificate,
}

/// Folds engine state and registration events into the setup view's [`RegState`]. A rejected
/// certificate stays rejected until a registration succeeds; verification is never turned off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegTracker {
    engine: EngineState,
    last: LastReg,
}

impl Default for RegTracker {
    fn default() -> Self {
        Self {
            engine: EngineState::Starting,
            last: LastReg::None,
        }
    }
}

impl RegTracker {
    pub fn apply_engine(&mut self, state: &EngineState) {
        if matches!(
            state,
            EngineState::Restarting { .. } | EngineState::Failed(_)
        ) && self.last == LastReg::Ok
        {
            self.last = LastReg::None;
        }
        self.engine = state.clone();
    }

    pub fn apply_event(&mut self, ev: &SipEvent) {
        match ev {
            SipEvent::Registered { .. } => self.last = LastReg::Ok,
            SipEvent::RegistrationFailed { reason, .. } => {
                self.last = if is_tls_failure(reason) {
                    LastReg::Certificate
                } else {
                    LastReg::Failed(reason.clone())
                };
            }
            SipEvent::Closed { reason, .. }
                if self.last != LastReg::Ok && is_tls_failure(reason) =>
            {
                self.last = LastReg::Certificate;
            }
            _ => {}
        }
    }

    pub fn state(&self) -> RegState {
        match (&self.engine, &self.last) {
            (EngineState::Failed(why), _) => RegState::Failed(why.clone()),
            (EngineState::Restarting { .. }, _) => RegState::Registering,
            (_, LastReg::None) => RegState::Registering,
            (_, LastReg::Ok) => RegState::Registered,
            (_, LastReg::Failed(why)) => RegState::Failed(why.clone()),
            (_, LastReg::Certificate) => RegState::CertificateRejected,
        }
    }
}

/// What the view shows: calls, the current call, the latest notice and the registration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallsSnapshot {
    pub calls: Vec<CallRow>,
    /// The call `mute` and DTMF act on: established and last answered or resumed.
    pub current: Option<CallId>,
    pub notice: Option<CallNotice>,
    pub registration: RegState,
    /// Why each failed call failed, by history row id. Kept while this service runs.
    pub failures: Arc<BTreeMap<i64, String>>,
}

/// A server reason as it goes to the diagnostics log: no numbers, no addresses.
pub fn loggable_reason(reason: &str) -> String {
    let words: Vec<&str> = reason
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .map(|word| {
            let digits = word.chars().filter(char::is_ascii_digit).count();
            if word.contains('@') || digits >= 5 {
                "<removed>"
            } else {
                word
            }
        })
        .collect();
    words.join(" ").chars().take(120).collect()
}

/// Who and where the calls are placed from.
#[derive(Debug, Clone)]
pub struct SipConfig {
    pub account: String,
    /// The number calls are made from (history `own`).
    pub own: PhoneNumber,
    /// Numbers typed without a country code are read in this country.
    pub default_country: CountryCode,
    /// `<local data dir>`; the profile lives in `<data_dir>/phone/<account>/baresip/`.
    pub data_dir: PathBuf,
    /// The user's baresip path, audio and ringtone settings.
    pub settings: PhoneSettings,
}

#[derive(Debug)]
pub enum StartError {
    Baresip(BinaryError),
    /// The SIP password is not in the keyring (or the keyring failed).
    Password(CredError),
    /// The server settings are not TLS with mandatory SRTP; nothing is started.
    InsecureServer,
    Account(AccountError),
    Profile(io::Error),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Baresip(e) => e.fmt(f),
            Self::Password(e) => e.fmt(f),
            Self::InsecureServer => f.write_str("the SIP server settings are not TLS with SRTP"),
            Self::Account(e) => e.fmt(f),
            Self::Profile(e) => write!(f, "could not prepare the phone profile: {e}"),
        }
    }
}

impl std::error::Error for StartError {}

struct Inner {
    engine: Arc<dyn Engine>,
    model: Mutex<CallModel>,
    reg: Mutex<RegTracker>,
    store: Arc<Mutex<PhoneStore>>,
    account: String,
    own: PhoneNumber,
    country: CountryCode,
    snapshot: watch::Sender<CallsSnapshot>,
    failures: Mutex<Arc<BTreeMap<i64, String>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Inner {
    fn publish(&self) {
        let (calls, current, notice) = {
            let m = lock(&self.model);
            (
                m.calls().to_vec(),
                m.current().map(|row| row.id.clone()),
                m.notice(),
            )
        };
        let registration = lock(&self.reg).state();
        let failures = Arc::clone(&lock(&self.failures));
        self.snapshot.send_replace(CallsSnapshot {
            calls,
            current,
            notice,
            registration,
            failures,
        });
    }

    /// One history row per ended call, written on the blocking pool.
    async fn record(&self, ends: Vec<CallEnd>) {
        if ends.is_empty() {
            return;
        }
        let store = Arc::clone(&self.store);
        let account = self.account.clone();
        let own = self.own.clone();
        let country = self.country;
        let wrote = tokio::task::spawn_blocking(move || {
            let mut failed = Vec::new();
            for end in ends {
                let peer = history_peer(&end.peer, country);
                let store = lock(&store);
                let id = store.insert_call(&account, &own, &peer, end.direction, end.started_at);
                match id {
                    Ok(id) => {
                        if let Err(e) = store.finish_call(id, end.duration_s, end.result) {
                            log::warn!("call history: could not finish a row: {e}");
                        }
                        if end.result == CallResult::Failed && !end.reason.is_empty() {
                            failed.push((id.0, end.reason.clone()));
                        }
                    }
                    Err(e) => log::warn!("call history: could not write a row: {e}"),
                }
                if end.result == CallResult::Failed {
                    let reason = loggable_reason(&end.reason);
                    let reason = if reason.is_empty() {
                        "no reason given"
                    } else {
                        &reason
                    };
                    log::warn!("call failed: {reason}");
                }
            }
            failed
        })
        .await;
        if let Ok(failed) = &wrote
            && !failed.is_empty()
        {
            Arc::make_mut(&mut lock(&self.failures)).extend(failed.iter().cloned());
        }
        if wrote.is_err() {
            log::warn!("call history writer panicked");
        }
    }

    async fn on_event(&self, ev: SipEvent) {
        let ends = lock(&self.model).apply(&ev, Utc::now());
        lock(&self.reg).apply_event(&ev);
        self.record(ends).await;
        self.publish();
    }

    async fn on_engine(&self, state: EngineState) {
        lock(&self.reg).apply_engine(&state);
        let notice = match &state {
            EngineState::Restarting { .. } => Some(CallNotice::EngineRestarted),
            EngineState::Failed(_) => Some(CallNotice::EngineStopped),
            _ => None,
        };
        if let Some(notice) = notice {
            let ends = lock(&self.model).engine_down(notice, Utc::now());
            self.record(ends).await;
        }
        self.publish();
    }

    async fn pump(
        self: Arc<Self>,
        mut events: mpsc::Receiver<SipEvent>,
        mut state: watch::Receiver<EngineState>,
    ) {
        let initial = state.borrow_and_update().clone();
        self.on_engine(initial).await;
        let mut state_open = true;
        loop {
            tokio::select! {
                ev = events.recv() => match ev {
                    Some(ev) => self.on_event(ev).await,
                    None => {
                        let ends = lock(&self.model).engine_down(CallNotice::EngineStopped, Utc::now());
                        self.record(ends).await;
                        self.publish();
                        break;
                    }
                },
                changed = state.changed(), if state_open => match changed {
                    Ok(()) => {
                        let s = state.borrow_and_update().clone();
                        self.on_engine(s).await;
                    }
                    Err(_) => state_open = false,
                },
            }
        }
    }
}

/// The history peer for a SIP user part: a phone number when it is one, otherwise the
/// sanitised text (extension, alphanumeric id), and `anonymous` when nothing usable is left.
/// Every call gets a row.
pub fn history_peer(raw: &str, country: CountryCode) -> SmsPeer {
    PhoneNumber::parse(raw, country)
        .map(SmsPeer::Number)
        .ok()
        .or_else(|| SmsPeer::other(raw))
        .unwrap_or_else(|| SmsPeer::Other("anonymous".into()))
}

struct DialGuard<'a> {
    inner: &'a Inner,
    armed: bool,
}

impl Drop for DialGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            lock(&self.inner.model).dial_failed();
        }
    }
}

fn parse_call_id(data: &str) -> Option<CallId> {
    let rest = data.split_once("call id:")?.1;
    CallId::new(rest.split_whitespace().next()?).ok()
}

/// Seconds between registrations. baresip's default is 3600, but its SIP library closes a
/// connection after 900 s of silence; behind NAT nothing could then reach the app until the next
/// registration while the page still said "registered". 300 s is the interval VoIP.ms
/// recommends and keeps the connection open.
const REGISTER_EVERY_S: u32 = 300;

/// The account line sent to baresip for `registration`.
pub fn account_line(registration: &SipRegistration) -> Result<AccountLine, AccountError> {
    Ok(AccountLine::new(&registration.username, &registration.host)?.with_regint(REGISTER_EVERY_S))
}

/// The running call service; dropping it stops the event pump (baresip stops when the last
/// supervisor handle is dropped, or on [`shutdown`](Self::shutdown)).
pub struct SipService {
    inner: Arc<Inner>,
    handle: Option<SupervisorHandle>,
    pump: JoinHandle<()>,
}

impl Drop for SipService {
    fn drop(&mut self) {
        self.pump.abort();
    }
}

impl SipService {
    /// Starts baresip for `registration`. Needs a located baresip, the SIP password in the
    /// keyring and a TLS + SRTP server; otherwise nothing spawns.
    pub async fn start(
        cfg: SipConfig,
        registration: &SipRegistration,
        store: Arc<Mutex<PhoneStore>>,
    ) -> Result<(Self, watch::Receiver<CallsSnapshot>), StartError> {
        if registration.transport != Transport::Tls || !registration.srtp_mandatory {
            return Err(StartError::InsecureServer);
        }
        let configured = cfg.settings.baresip_path.clone();
        let bin = tokio::task::spawn_blocking(move || locate(configured.as_deref()))
            .await
            .unwrap_or(Err(BinaryError::NotFound))
            .map_err(StartError::Baresip)?;
        let line = account_line(registration).map_err(StartError::Account)?;
        let secret = load_sip_password_async(cfg.account.clone(), registration.username.clone())
            .await
            .map_err(StartError::Password)?;
        let (scrubber, complete) =
            scrubber_for_async(cfg.account.clone(), vec![registration.username.clone()])
                .await
                .map_err(StartError::Password)?;
        if !complete {
            log::warn!(
                "phone: the keyring could not be read in full; log scrubbing may be incomplete"
            );
        }
        let root = profile_dir(&cfg.data_dir, &cfg.account);
        let settings = cfg.settings.clone();
        let profile = tokio::task::spawn_blocking(move || -> io::Result<PrivateProfile> {
            settings.write_profile(&root, pick_loopback_port()?)
        })
        .await
        .map_err(|e| StartError::Profile(io::Error::other(e)))?
        .map_err(StartError::Profile)?;
        let (handle, events, state) =
            Supervisor::start(bin, profile, vec![(line, secret)], scrubber);
        Ok(Self::build(
            Some(handle.clone()),
            Arc::new(handle),
            events,
            state,
            store,
            cfg.account,
            cfg.own,
            cfg.default_country,
        ))
    }

    /// Runs the service over any engine and event source.
    pub fn from_parts(
        engine: Arc<dyn Engine>,
        events: mpsc::Receiver<SipEvent>,
        state: watch::Receiver<EngineState>,
        store: Arc<Mutex<PhoneStore>>,
        account: String,
        own: PhoneNumber,
        country: CountryCode,
    ) -> (Self, watch::Receiver<CallsSnapshot>) {
        Self::build(None, engine, events, state, store, account, own, country)
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        handle: Option<SupervisorHandle>,
        engine: Arc<dyn Engine>,
        events: mpsc::Receiver<SipEvent>,
        state: watch::Receiver<EngineState>,
        store: Arc<Mutex<PhoneStore>>,
        account: String,
        own: PhoneNumber,
        country: CountryCode,
    ) -> (Self, watch::Receiver<CallsSnapshot>) {
        let (snapshot, rx) = watch::channel(CallsSnapshot {
            calls: Vec::new(),
            current: None,
            notice: None,
            registration: RegState::Registering,
            failures: Arc::default(),
        });
        let inner = Arc::new(Inner {
            engine,
            model: Mutex::new(CallModel::new()),
            reg: Mutex::new(RegTracker::default()),
            store,
            account,
            own,
            country,
            snapshot,
            failures: Mutex::default(),
        });
        let pump = tokio::spawn(Arc::clone(&inner).pump(events, state));
        (
            Self {
                inner,
                handle,
                pump,
            },
            rx,
        )
    }

    pub fn snapshot(&self) -> CallsSnapshot {
        self.inner.snapshot.borrow().clone()
    }

    pub fn dismiss_notice(&self) {
        lock(&self.inner.model).take_notice();
        self.inner.publish();
    }

    /// Places a call. The number goes through [`Dialable::new`] first; an emergency number
    /// returns [`DialUiError::Emergency`] and nothing reaches the engine.
    pub async fn dial(&self, input: &str) -> Result<(), DialUiError> {
        let dialable = Dialable::new(input, self.inner.country).map_err(|e| match e {
            DialError::Emergency => DialUiError::Emergency,
            DialError::Number(n) => DialUiError::Number(n),
        })?;
        let peer = dialable.number().as_e164().to_owned();
        lock(&self.inner.model).dial_started();
        // Releases the in-flight count if this future is dropped before the dial resolves.
        let mut pending = DialGuard {
            inner: &self.inner,
            armed: true,
        };
        let answer = self.inner.engine.send(Command::Dial(dialable)).await;
        match answer {
            Ok(resp) if resp.ok => match parse_call_id(&resp.data) {
                Some(id) => {
                    pending.armed = false;
                    let ends = lock(&self.inner.model).begin_outgoing(id, &peer, Utc::now());
                    self.inner.record(ends).await;
                    self.inner.publish();
                    Ok(())
                }
                None => Err(DialUiError::Engine(
                    "the phone engine did not name the call".into(),
                )),
            },
            Ok(resp) => Err(DialUiError::Refused(resp.data)),
            Err(ControlError::Emergency) => Err(DialUiError::Emergency),
            Err(e) => Err(DialUiError::Engine(e.to_string())),
        }
    }

    fn state_of(&self, call: &CallId) -> Result<CallState, CallError> {
        lock(&self.inner.model)
            .call(call)
            .map(|r| r.state.clone())
            .ok_or(CallError::UnknownCall)
    }

    async fn send(&self, cmd: Command, ok_required: bool) -> Result<(), CallError> {
        match self.inner.engine.send(cmd).await {
            Ok(r) if r.ok || !ok_required => Ok(()),
            Ok(r) => Err(CallError::Refused(r.data)),
            Err(e) => Err(CallError::Engine(e.to_string())),
        }
    }

    /// Answers a ringing incoming call. A call already in progress is not held: both stay up
    /// and the user chooses (spec 7.3).
    pub async fn accept(&self, call: &CallId) -> Result<(), CallError> {
        if self.state_of(call)? != CallState::Incoming {
            return Err(CallError::WrongState);
        }
        lock(&self.inner.model).mark_accepted(call, true);
        let r = self
            .send(Command::Accept { call: call.clone() }, true)
            .await;
        if r.is_err() {
            lock(&self.inner.model).mark_accepted(call, false);
        }
        r
    }

    /// Rejects a ringing incoming call; its history result is `declined`.
    pub async fn decline(&self, call: &CallId) -> Result<(), CallError> {
        if self.state_of(call)? != CallState::Incoming {
            return Err(CallError::WrongState);
        }
        lock(&self.inner.model).mark_declined(call, true);
        let r = self
            .send(Command::Hangup { call: call.clone() }, true)
            .await;
        if r.is_err() {
            lock(&self.inner.model).mark_declined(call, false);
        }
        r
    }

    /// Ends a call; on a ringing incoming call this is a decline.
    pub async fn hangup(&self, call: &CallId) -> Result<(), CallError> {
        match self.state_of(call)? {
            CallState::Closed { .. } => Err(CallError::WrongState),
            CallState::Incoming => self.decline(call).await,
            _ => {
                self.send(Command::Hangup { call: call.clone() }, true)
                    .await
            }
        }
    }

    pub async fn hold(&self, call: &CallId) -> Result<(), CallError> {
        if !matches!(self.state_of(call)?, CallState::Established { .. }) {
            return Err(CallError::WrongState);
        }
        self.send(Command::Hold { call: call.clone() }, true).await
    }

    /// baresip answers `resume` with `ok:false` although it worked, so the answer is not
    /// checked; the `Resumed` event confirms.
    pub async fn resume(&self, call: &CallId) -> Result<(), CallError> {
        if self.state_of(call)? != CallState::Held {
            return Err(CallError::WrongState);
        }
        self.send(Command::Resume { call: call.clone() }, false)
            .await
    }

    fn require_current(&self, call: &CallId) -> Result<(), CallError> {
        let m = lock(&self.inner.model);
        let row = m.call(call).ok_or(CallError::UnknownCall)?;
        match m.current() {
            Some(cur) if cur.id == row.id => Ok(()),
            _ => Err(CallError::NotCurrent),
        }
    }

    /// Sets mute. baresip only toggles, so nothing is sent when the call is already in the
    /// requested state.
    pub async fn mute(&self, call: &CallId, muted: bool) -> Result<(), CallError> {
        self.require_current(call)?;
        let already = lock(&self.inner.model)
            .call(call)
            .is_some_and(|r| r.muted == muted);
        if already {
            return Ok(());
        }
        self.send(Command::Mute(muted), true).await?;
        lock(&self.inner.model).set_muted(call, muted);
        self.inner.publish();
        Ok(())
    }

    /// Sends DTMF on the established current call.
    pub async fn dtmf(&self, call: &CallId, digits: &str) -> Result<(), CallError> {
        let digits = DtmfDigits::new(digits).map_err(|_| CallError::BadDigits)?;
        self.require_current(call)?;
        self.send(
            Command::Dtmf {
                call: call.clone(),
                digits,
            },
            true,
        )
        .await
    }

    /// Stops baresip (a service built with `from_parts` has none of its own).
    pub async fn shutdown(&self) {
        if let Some(h) = &self.handle {
            h.shutdown().await;
        }
    }
}

fn profile_dir(data_dir: &Path, account: &str) -> PathBuf {
    data_dir.join("phone").join(account).join("baresip")
}
