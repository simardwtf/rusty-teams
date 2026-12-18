//! One owner for all windows and Teams orgs. Only immutable views cross back to GPUI.
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, TimeDelta, Utc};
use phone_core::{
    AccessReport, CountryCode, FetchQuery, OutgoingSms, PhoneNumber, ProviderError, ProviderFuture,
    ProviderNumber, Secret, SendOutcome, SipRegistration, SmsPeer, SmsProvider, SmsRules,
    Transport,
};
use phone_sip::{BinaryError, CallId};
use phone_store::{CallRow, ConversationId, DEFAULT_ACCOUNT, MessageId, MessageStatus, PhoneStore};
use phone_voipms::{Timeouts, VoipMsClient};
use state::phone::{
    call_model::{CallNotice, CallRow as LiveRow, CallState},
    credentials::{CredError, load_api_password_async, store_api_password_async},
    demo,
    model::{Banner, PhoneModel},
    notify::{PREVIEW_TEXT, preview_on},
    send::SendError,
    setup::{BaresipStatus, RegState, sms_ready},
    sip_service::{
        CallsSnapshot, DialUiError, SipConfig, SipService, StartError, baresip_status, history_peer,
    },
    sync::{SyncConfig, SyncEvent, SyncHandle, SyncService, SyncState},
};
use tokio::sync::{mpsc, oneshot, watch};

/// Replies with `Err(locale key)` when the call command did not go through.
pub(super) type CallReply = oneshot::Sender<Result<(), &'static str>>;

pub(super) enum Command {
    Save(String, Secret, oneshot::Sender<()>),
    Focus(bool),
    Viewing(bool),
    Pause(bool),
    Retry,
    Refresh,
    Open(ConversationId),
    New(PhoneNumber, PhoneNumber),
    Send(
        ConversationId,
        String,
        oneshot::Sender<Result<MessageId, SendError>>,
    ),
    RetrySend(MessageId),
    ConfirmedAgain(MessageId),
    Calls(CallCommand),
}

pub(super) enum CallCommand {
    Dial(String, CallReply),
    Act(CallId, CallAction, CallReply),
    Dtmf(CallId, char),
    DismissNotice,
    RetrySip,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CallAction {
    Accept,
    Decline,
    Hangup,
    Hold,
    Resume,
    Mute(bool),
}

/// Numbers typed without a country code: VoIP.ms numbers are North American.
pub(super) const COUNTRY: CountryCode = CountryCode::NANP;
/// Settings keys the phone settings page (Task 17) writes.
const SIP_SERVER: &str = "sip_server";
const BARESIP_PATH: &str = "baresip_path";
const SIP_TLS_PORT: u16 = 5061;
pub(super) const EMERGENCY: &str = "phone.calls.emergency";
const CALL_NOT_READY: &str = "phone.calls.error.not_ready";

/// A call that has not ended, with its peer as the history will store it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LiveCall {
    pub row: LiveRow,
    pub peer: SmsPeer,
}

/// What the setup card says about calls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SipView {
    /// `None` until baresip was looked for.
    pub baresip: Option<BaresipStatus>,
    pub registration: RegState,
    /// Locale key of the missing piece (SIP user, server, password) that keeps calls off.
    pub missing: Option<&'static str>,
    pub running: bool,
}

impl SipView {
    fn initial() -> Self {
        Self {
            baresip: None,
            registration: RegState::NotConfigured,
            missing: None,
            running: false,
        }
    }
}

fn live_calls(snapshot: &CallsSnapshot) -> Vec<LiveCall> {
    snapshot
        .calls
        .iter()
        .filter(|row| !matches!(row.state, CallState::Closed { .. }))
        .map(|row| LiveCall {
            peer: history_peer(&row.peer, COUNTRY),
            row: row.clone(),
        })
        .collect()
}

/// New incoming SMS kept for the toasts; the GPUI side shows those it has not seen.
const ARRIVALS_KEPT: usize = 16;

/// A new incoming SMS, for its toast.
#[derive(Clone)]
pub(super) struct Arrival {
    /// Increases with every arrival.
    pub seq: u64,
    pub conv: ConversationId,
    /// The SMS text, only while the preview setting is on.
    pub text: Option<String>,
    /// The conversation was on screen in a focused window.
    pub on_screen: bool,
}

impl std::fmt::Debug for Arrival {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Arrival")
            .field("seq", &self.seq)
            .field("conv", &self.conv)
            .field("on_screen", &self.on_screen)
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub(super) struct Snapshot {
    pub model: Arc<PhoneModel>,
    pub selected: Option<ConversationId>,
    pub calls: Arc<[CallRow]>,
    pub numbers: Arc<[ProviderNumber]>,
    pub email: String,
    pub connected: bool,
    pub paused: bool,
    pub sync: SyncState,
    pub error: Option<&'static str>,
    pub loading: bool,
    pub live: Arc<[LiveCall]>,
    pub current: Option<CallId>,
    pub notice: Option<CallNotice>,
    pub sip: SipView,
    pub arrivals: Arc<[Arrival]>,
}

impl Snapshot {
    pub fn initial() -> Self {
        Self {
            model: Arc::new(PhoneModel::new(DEFAULT_ACCOUNT, SmsRules::default())),
            selected: None,
            calls: Arc::default(),
            numbers: Arc::default(),
            email: String::new(),
            connected: false,
            paused: false,
            sync: SyncState::Idle,
            error: None,
            loading: true,
            live: Arc::default(),
            current: None,
            notice: None,
            sip: SipView::initial(),
            arrivals: Arc::default(),
        }
    }

    pub fn access_error(&self) -> Option<ProviderError> {
        match self.model.banner() {
            Some(Banner::BadCredentials) => Some(ProviderError::BadCredentials),
            Some(Banner::NotAllowedIp { seen_ip }) => Some(ProviderError::NotAllowedIp { seen_ip }),
            _ => None,
        }
    }

    pub fn ready(&self) -> bool {
        sms_ready(self.connected, self.access_error().as_ref())
    }

    /// Calls can be placed: the call engine runs and is registered.
    pub fn can_call(&self) -> bool {
        self.sip.running && self.sip.registration == RegState::Registered
    }
}

// Demo sends exercise the same claims, rows and event stream, but never leave memory.
struct DemoProvider;

impl SmsProvider for DemoProvider {
    fn check_access(&self) -> ProviderFuture<'_, AccessReport> {
        Box::pin(async {
            Ok(AccessReport {
                seen_ip: Some("192.0.2.7".into()),
            })
        })
    }
    fn list_numbers(&self) -> ProviderFuture<'_, Vec<ProviderNumber>> {
        Box::pin(async {
            Ok(vec![ProviderNumber {
                e164: demo::own_number(),
                provider_ref: "demo".into(),
                sms_enabled: true,
                sip_username: None,
            }])
        })
    }
    fn send_sms<'a>(&'a self, _: &'a OutgoingSms) -> ProviderFuture<'a, SendOutcome> {
        Box::pin(async {
            Ok(SendOutcome::Sent {
                provider_id: uuid::Uuid::new_v4().to_string(),
            })
        })
    }
    fn fetch_sms(&self, _: FetchQuery) -> ProviderFuture<'_, Vec<phone_core::ProviderSms>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

struct Service {
    handle: SyncHandle,
    events: mpsc::Receiver<SyncEvent>,
    states: watch::Receiver<SyncState>,
    provider: Arc<dyn SmsProvider>,
    discover: bool,
    discovery: Option<tokio::task::JoinHandle<Result<Vec<ProviderNumber>, ProviderError>>>,
}

impl Drop for Service {
    fn drop(&mut self) {
        self.handle.shutdown();
        if let Some(task) = &self.discovery {
            task.abort();
        }
    }
}

type ResultUi<T> = Result<T, &'static str>;
const DATABASE_ERROR: &str = "phone.error.database";
const KEYRING_ERROR: &str = "phone.error.keyring";

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> phone_store::Result<T> + Send + 'static,
) -> ResultUi<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| DATABASE_ERROR)?
        .map_err(|_| DATABASE_ERROR)
}

struct Worker {
    store: PhoneStore,
    demo: bool,
    focused: bool,
    viewing: bool,
    sends: SendTracker,
    service: Option<Service>,
    calls: Option<Calls>,
    /// Ended calls already in the history list.
    ended: HashSet<CallId>,
    starter: CallStarter,
    /// The call engine start in flight; its outcome is picked up by the run loop.
    starting: Option<tokio::task::JoinHandle<CallsStart>>,
    view: Snapshot,
    /// Only SMS from this time on get a toast: none for the backfill or for messages that came
    /// while the app was closed.
    started: DateTime<Utc>,
    arrival_seq: u64,
}

/// The app-wide call service. Commands run on their own tasks: a slow engine answer never
/// holds up SMS.
struct Calls {
    service: Arc<SipService>,
    snapshots: watch::Receiver<CallsSnapshot>,
}

/// The next call snapshot; `None` when there is no call service (the branch stays off).
async fn calls_changed(calls: &mut Option<Calls>) -> Option<CallsSnapshot> {
    let calls = calls.as_mut()?;
    calls.snapshots.changed().await.ok()?;
    Some(calls.snapshots.borrow_and_update().clone())
}

fn dial_error(error: DialUiError) -> &'static str {
    match error {
        DialUiError::Emergency => EMERGENCY,
        DialUiError::Number(_) => "phone.calls.error.number",
        DialUiError::Refused(_) | DialUiError::Engine(_) => "phone.calls.error.dial",
    }
}

/// The sends this panel started, and which of them came back unsent (the request never
/// left, the row is `queued` again). Only those read "Will send when online" while polling
/// works; other queued rows are about to go out with the next flush.
#[derive(Clone, Default)]
struct SendTracker {
    /// Claimed by a Send, Retry or Send again whose outcome is not stored yet.
    claimed: HashSet<MessageId>,
    returned: HashSet<MessageId>,
}

impl SendTracker {
    fn claimed(&mut self, id: MessageId) {
        self.returned.remove(&id);
        self.claimed.insert(id);
    }

    /// A successful poll flushes the queue: nothing is held back any more.
    fn synced(&mut self) {
        self.returned.clear();
    }

    fn settle(&mut self, store: &PhoneStore) -> phone_store::Result<()> {
        let mut claimed = HashSet::new();
        for id in self.claimed.drain() {
            match store.message(id)?.map(|row| row.status) {
                Some(MessageStatus::Sending) => {
                    claimed.insert(id);
                }
                Some(MessageStatus::Queued) => {
                    self.returned.insert(id);
                }
                _ => {}
            }
        }
        self.claimed = claimed;
        let mut returned = std::mem::take(&mut self.returned);
        for id in returned.clone() {
            if store.message(id)?.map(|row| row.status) != Some(MessageStatus::Queued) {
                returned.remove(&id);
            }
        }
        self.returned = returned;
        Ok(())
    }
}

fn load(demo: bool) -> phone_store::Result<(PhoneStore, Snapshot)> {
    let store = if demo {
        let db = PhoneStore::open_in_memory()?;
        db.upsert_account(
            DEFAULT_ACCOUNT,
            "voipms",
            "VoIP.ms",
            "owner@example.com",
            Utc::now(),
        )?;
        demo::seed(&db)?;
        db
    } else {
        PhoneStore::open(&crate::data_path("phone").join("phone.db"))?
    };
    let mut view = Snapshot::initial();
    view.email = store.api_user(DEFAULT_ACCOUNT)?.unwrap_or_default();
    view.numbers = store.numbers(DEFAULT_ACCOUNT)?.into();
    view.calls = store.recent_calls(100)?.into();
    view.paused = store.get_setting("pause_sending")?.as_deref() == Some("true");
    if demo {
        view.selected = store
            .list_conversations(DEFAULT_ACCOUNT)?
            .first()
            .map(|row| row.id);
    }
    Ok((store, view))
}

fn build_model(
    store: &PhoneStore,
    selected: Option<ConversationId>,
    sync: SyncState,
    reading: bool,
    sends: &mut SendTracker,
) -> phone_store::Result<PhoneModel> {
    if let (true, Some(id)) = (reading, selected) {
        store.mark_read(id)?;
    }
    sends.settle(store)?;
    let rules = SmsRules::default();
    let mut model = PhoneModel::new(DEFAULT_ACCOUNT, rules);
    model.reload(store)?;
    model.set_sync_state(sync);
    let usage = rules.usage(store.sent_since(Utc::now() - TimeDelta::hours(24))?);
    model.apply_event(store, &SyncEvent::DailyUsage(usage))?;
    if let Some(id) = selected {
        model.load_thread(store, id)?;
    }
    for id in &sends.returned {
        model.send_returned(*id);
    }
    Ok(model)
}

/// The demo account as the panel shows it once connected. Layout tests run on GPUI's
/// deterministic scheduler, which must never be woken from the runtime's threads.
#[cfg(test)]
pub(super) fn demo_snapshot() -> Snapshot {
    let (store, mut view) = load(true).expect("demo data");
    view.loading = false;
    view.connected = true;
    view.model = Arc::new(
        build_model(
            &store,
            view.selected,
            SyncState::Idle,
            false,
            &mut SendTracker::default(),
        )
        .expect("demo model"),
    );
    // The scripted call service of `--demo`, as it shows right after start: one ringing call.
    let ring = demo::ringing_row();
    view.live = vec![LiveCall {
        peer: history_peer(&ring.peer, COUNTRY),
        row: ring,
    }]
    .into();
    view.sip = SipView {
        baresip: Some(BaresipStatus::Found),
        registration: RegState::Registered,
        missing: None,
        running: true,
    };
    view
}

/// What a call engine start produced: the service, when one started, and what the setup card
/// says.
pub(super) struct CallsStart {
    calls: Option<Calls>,
    sip: SipView,
}

/// What a start needs, copied from the worker when the start begins.
pub(super) struct StartRequest {
    demo: bool,
    store: PhoneStore,
    has_account: bool,
    numbers: Arc<[ProviderNumber]>,
}

/// Starts the call engine. Injected so tests can hold a start open or fake the engine.
pub(super) type CallStarter = Arc<
    dyn Fn(StartRequest) -> std::pin::Pin<Box<dyn std::future::Future<Output = CallsStart> + Send>>
        + Send
        + Sync,
>;

fn engine_starter() -> CallStarter {
    Arc::new(|request| Box::pin(start_engine(request)))
}

/// The registration calls use: TLS with mandatory SRTP, always. There is no setting or retry
/// path that relaxes either, so a rejected certificate stays rejected until it verifies.
fn sip_registration(host: &str, username: String) -> SipRegistration {
    SipRegistration {
        host: host.trim().to_owned(),
        port: SIP_TLS_PORT,
        transport: Transport::Tls,
        srtp_mandatory: true,
        username,
    }
}

/// Looks for baresip, checks the SIP pieces and starts the service. Runs on its own task:
/// the version probe, a keyring that waits for an unlock prompt and the profile creation never
/// hold up the worker loop.
async fn start_engine(request: StartRequest) -> CallsStart {
    let store = Arc::new(Mutex::new(request.store.clone()));
    if request.demo {
        let (service, snapshots) = demo::start_calls(store);
        return CallsStart {
            calls: Some(Calls {
                service: Arc::new(service),
                snapshots,
            }),
            sip: SipView {
                baresip: Some(BaresipStatus::Found),
                registration: RegState::Registering,
                missing: None,
                running: true,
            },
        };
    }
    let settings = request.store.clone();
    let mut sip = SipView::initial();
    let (server, path) = match blocking(move || {
        Ok((
            settings.get_setting(SIP_SERVER)?,
            settings.get_setting(BARESIP_PATH)?,
        ))
    })
    .await
    {
        Ok(settings) => settings,
        Err(error) => {
            sip.missing = Some(error);
            return CallsStart { calls: None, sip };
        }
    };
    let path = path
        .filter(|path| !path.trim().is_empty())
        .map(PathBuf::from);
    let configured = path.clone();
    let found = tokio::task::spawn_blocking(move || phone_sip::locate(configured.as_deref()))
        .await
        .unwrap_or(Err(BinaryError::NotFound));
    sip.baresip = Some(baresip_status(&found));
    let number = request
        .numbers
        .iter()
        .find_map(|n| Some((n.e164.clone(), n.sip_username.clone()?)));
    let server = server.filter(|server| !server.trim().is_empty());
    sip.missing = if found.is_err() {
        None
    } else if !request.has_account {
        Some("phone.calls.setup.no_account")
    } else if number.is_none() {
        Some("phone.calls.setup.no_sip_user")
    } else if server.is_none() {
        Some("phone.calls.setup.no_server")
    } else {
        None
    };
    let (Ok(_), None, Some((own, username)), Some(host)) = (&found, sip.missing, number, server)
    else {
        return CallsStart { calls: None, sip };
    };
    let config = SipConfig {
        account: DEFAULT_ACCOUNT.into(),
        own,
        default_country: COUNTRY,
        data_dir: crate::data_path("phone")
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default(),
        baresip_path: path,
    };
    let mut calls = None;
    match SipService::start(config, &sip_registration(&host, username), store).await {
        Ok((service, snapshots)) => {
            sip.registration = RegState::Registering;
            sip.running = true;
            calls = Some(Calls {
                service: Arc::new(service),
                snapshots,
            });
        }
        Err(StartError::Baresip(error)) => sip.baresip = Some(baresip_status(&Err(error))),
        Err(StartError::Password(CredError::Missing)) => {
            sip.missing = Some("phone.calls.setup.no_password");
        }
        Err(StartError::Password(CredError::Keyring(_))) => sip.missing = Some(KEYRING_ERROR),
        Err(StartError::InsecureServer | StartError::Account(_)) => {
            sip.missing = Some("phone.calls.setup.bad_account");
        }
        Err(StartError::Profile(_)) => sip.missing = Some("phone.calls.setup.profile"),
    }
    CallsStart { calls, sip }
}

/// Whether "Check again" restarts the engine: it is not running, or it runs but cannot
/// register. A registered or registering engine is left alone.
fn needs_restart(sip: &SipView) -> bool {
    !sip.running
        || matches!(
            sip.registration,
            RegState::Failed(_) | RegState::NotConfigured | RegState::CertificateRejected
        )
}

impl Worker {
    async fn open(demo: bool, starter: CallStarter) -> ResultUi<Self> {
        let (store, mut view) = blocking(move || load(demo)).await?;
        view.loading = false;
        let mut worker = Self {
            store,
            demo,
            focused: false,
            viewing: false,
            sends: SendTracker::default(),
            service: None,
            calls: None,
            ended: HashSet::new(),
            starter,
            starting: None,
            view,
            started: Utc::now(),
            arrival_seq: 0,
        };
        if !worker.view.email.is_empty()
            && let Err(error) = worker.start().await
        {
            worker.view.error = Some(error);
        }
        worker.start_calls();
        worker.reload().await?;
        Ok(worker)
    }

    /// Starts the call engine on its own task unless one runs or is starting; the outcome
    /// arrives in the run loop. SMS never waits for it.
    fn start_calls(&mut self) {
        if self.calls.is_some() || self.starting.is_some() {
            return;
        }
        let request = StartRequest {
            demo: self.demo,
            store: self.store.clone(),
            has_account: !self.view.email.is_empty(),
            numbers: self.view.numbers.clone(),
        };
        self.starting = Some(tokio::spawn((self.starter)(request)));
    }

    fn call_engine_started(&mut self, outcome: Result<CallsStart, tokio::task::JoinError>) {
        match outcome {
            Ok(outcome) => {
                self.view.sip = outcome.sip;
                self.calls = outcome.calls;
            }
            Err(_) => {
                log::warn!("phone: the call engine start task failed");
                self.view.sip.missing = Some("phone.calls.setup.start_failed");
            }
        }
    }

    /// Drops a start in flight, shuts the running engine down and starts again with the
    /// current account and settings.
    async fn restart_calls(&mut self) {
        if let Some(start) = self.starting.take() {
            start.abort();
        }
        self.stop_calls().await;
        self.start_calls();
    }

    async fn stop_calls(&mut self) {
        if let Some(calls) = self.calls.take() {
            calls.service.shutdown().await;
        }
        self.view.live = Arc::default();
        self.view.current = None;
        self.view.notice = None;
        self.view.sip = SipView::initial();
        self.ended.clear();
    }

    async fn on_calls(&mut self, snapshot: CallsSnapshot) {
        self.view.live = live_calls(&snapshot).into();
        self.view.current = snapshot.current.clone();
        self.view.notice = snapshot.notice;
        self.view.sip.registration = snapshot.registration.clone();
        // The service writes a call's history row before it publishes the call as closed.
        let ended: HashSet<CallId> = snapshot
            .calls
            .iter()
            .filter(|row| matches!(row.state, CallState::Closed { .. }))
            .map(|row| row.id.clone())
            .collect();
        if ended.iter().any(|id| !self.ended.contains(id)) {
            let store = self.store.clone();
            match blocking(move || store.recent_calls(100)).await {
                Ok(rows) => self.view.calls = rows.into(),
                Err(error) => self.view.error = Some(error),
            }
        }
        self.ended = ended;
    }

    /// Records the newest incoming SMS of each conversation in `convs` for its toast.
    async fn note_received(&mut self, convs: Vec<ConversationId>) -> ResultUi<()> {
        if convs.is_empty() {
            return Ok(());
        }
        let store = self.store.clone();
        let since = self.started;
        let newest = blocking(move || {
            let preview = preview_on(store.get_setting(PREVIEW_TEXT)?.as_deref());
            let mut found = Vec::new();
            for conv in convs {
                let latest = store
                    .list_messages(conv)?
                    .into_iter()
                    .filter(|m| m.status == MessageStatus::Received)
                    .max_by_key(|m| (m.sent_at.unwrap_or(m.created_at), m.id.0));
                if let Some(m) = latest.filter(|m| m.sent_at.unwrap_or(m.created_at) >= since) {
                    found.push((conv, preview.then_some(m.body)));
                }
            }
            Ok(found)
        })
        .await?;
        if newest.is_empty() {
            return Ok(());
        }
        let mut arrivals = self.view.arrivals.to_vec();
        for (conv, text) in newest {
            self.arrival_seq += 1;
            arrivals.push(Arrival {
                seq: self.arrival_seq,
                conv,
                text,
                on_screen: self.focused && self.viewing && self.view.selected == Some(conv),
            });
        }
        let excess = arrivals.len().saturating_sub(ARRIVALS_KEPT);
        arrivals.drain(..excess);
        self.view.arrivals = arrivals.into();
        Ok(())
    }

    /// Call commands never touch the SMS model.
    async fn call_command(&mut self, command: CallCommand) {
        let service = self.calls.as_ref().map(|calls| calls.service.clone());
        let can_call = self.view.can_call();
        match command {
            CallCommand::Dial(text, reply) => match service {
                Some(service) if can_call => {
                    tokio::spawn(async move {
                        let _ = reply.send(service.dial(&text).await.map_err(dial_error));
                    });
                }
                _ => {
                    let refused = if phone_core::is_emergency(&text) {
                        EMERGENCY
                    } else {
                        CALL_NOT_READY
                    };
                    let _ = reply.send(Err(refused));
                }
            },
            CallCommand::Act(call, action, reply) => match service {
                Some(service) => {
                    tokio::spawn(async move {
                        let result = match action {
                            CallAction::Accept => service.accept(&call).await,
                            CallAction::Decline => service.decline(&call).await,
                            CallAction::Hangup => service.hangup(&call).await,
                            CallAction::Hold => service.hold(&call).await,
                            CallAction::Resume => service.resume(&call).await,
                            CallAction::Mute(muted) => service.mute(&call, muted).await,
                        };
                        let _ = reply.send(result.map_err(|_| "phone.calls.error.action"));
                    });
                }
                None => {
                    let _ = reply.send(Err(CALL_NOT_READY));
                }
            },
            CallCommand::Dtmf(call, digit) => {
                if let Some(service) = service {
                    tokio::spawn(async move {
                        if let Err(error) = service.dtmf(&call, &digit.to_string()).await {
                            log::warn!("phone: DTMF not sent: {error}");
                        }
                    });
                }
            }
            CallCommand::DismissNotice => {
                if let Some(service) = service {
                    service.dismiss_notice();
                }
            }
            CallCommand::RetrySip => {
                if self.starting.is_none() && needs_restart(&self.view.sip) {
                    self.restart_calls().await;
                }
            }
        }
    }

    async fn stop(&mut self) {
        self.view.connected = false;
        if let Some(service) = self.service.take() {
            service.handle.shutdown();
            service.handle.stopped().await;
        }
    }

    async fn start(&mut self) -> ResultUi<()> {
        let provider: Arc<dyn SmsProvider> = if self.demo {
            Arc::new(DemoProvider)
        } else {
            let password = match load_api_password_async(DEFAULT_ACCOUNT.into()).await {
                Ok(password) => password,
                Err(CredError::Missing) => return Ok(()),
                Err(_) => return Err(KEYRING_ERROR),
            };
            Arc::new(VoipMsClient::new(
                "https://voip.ms/api/v1/rest.php"
                    .parse()
                    .expect("VoIP.ms endpoint"),
                self.view.email.clone(),
                password,
                Timeouts::default(),
            ))
        };
        let (handle, states, events) = SyncService::start(
            provider.clone(),
            Arc::new(Mutex::new(self.store.clone())),
            SyncConfig {
                focused: self.focused,
                ..Default::default()
            },
        );
        handle.pause_sending(self.view.paused);
        self.service = Some(Service {
            handle,
            states,
            events,
            provider,
            discover: true,
            discovery: None,
        });
        self.view.sync = SyncState::Polling;
        self.view.connected = true;
        Ok(())
    }

    // Keep only the displayed history, not a copy of every thread ever opened. One read per
    // event burst; include claims immediately, before the provider has replied.
    async fn reload(&mut self) -> ResultUi<()> {
        let store = self.store.clone();
        let selected = self.view.selected;
        let sync = self.view.sync.clone();
        let reading = self.viewing && self.focused;
        let mut sends = self.sends.clone();
        let (model, sends) = blocking(move || {
            let model = build_model(&store, selected, sync, reading, &mut sends)?;
            Ok((model, sends))
        })
        .await?;
        self.sends = sends;
        self.view.model = Arc::new(model);
        Ok(())
    }

    // A failed keyring write keeps the old credentials running.
    async fn save(&mut self, email: String, password: Secret) -> ResultUi<()> {
        self.stop().await;
        self.view.error = None;
        let keyring = if self.demo {
            Ok(())
        } else {
            store_api_password_async(DEFAULT_ACCOUNT.into(), password)
                .await
                .map_err(|_| KEYRING_ERROR)
        };
        if keyring.is_ok() {
            let store = self.store.clone();
            self.view.email = blocking(move || {
                store.upsert_account(DEFAULT_ACCOUNT, "voipms", "VoIP.ms", &email, Utc::now())?;
                Ok(email)
            })
            .await?;
        }
        let started = if self.view.email.is_empty() {
            Ok(())
        } else {
            self.start().await
        };
        if started.is_ok() {
            // New credentials: the engine starts again with them.
            self.restart_calls().await;
        }
        keyring.and(started)
    }

    async fn command(&mut self, command: Command) -> ResultUi<()> {
        match command {
            Command::Calls(command) => {
                self.call_command(command).await;
                return Ok(());
            }
            Command::Focus(focused) => {
                self.focused = focused;
                if let Some(service) = &self.service {
                    service.handle.set_focused(focused);
                }
                if !self.viewing {
                    return Ok(());
                }
            }
            Command::Viewing(viewing) => {
                if self.viewing == viewing {
                    return Ok(());
                }
                self.viewing = viewing;
            }
            Command::Save(email, password, done) => {
                let result = self.save(email, password).await;
                let _ = done.send(());
                result?;
            }
            Command::Pause(paused) => {
                let store = self.store.clone();
                blocking(move || {
                    store.set_setting("pause_sending", if paused { "true" } else { "false" })
                })
                .await?;
                self.view.paused = paused;
                if let Some(service) = &self.service {
                    service.handle.pause_sending(paused);
                }
            }
            Command::Open(id) => {
                let store = self.store.clone();
                blocking(move || store.mark_read(id)).await?;
                self.view.selected = Some(id);
            }
            Command::New(own, peer) => {
                let store = self.store.clone();
                self.view.selected = Some(
                    blocking(move || {
                        let id = store.ensure_conversation(DEFAULT_ACCOUNT, &own, &peer)?;
                        store.mark_read(id)?;
                        Ok(id)
                    })
                    .await?,
                );
            }
            Command::Retry | Command::Refresh => {
                if let Some(service) = &mut self.service {
                    service.discover = true;
                    if matches!(command, Command::Retry) {
                        service.handle.retry();
                    } else {
                        service.handle.poll_now();
                    }
                }
                self.view.error = None;
            }
            Command::Send(conv, body, reply) => {
                let result = match &self.service {
                    Some(service) if self.view.ready() => service.handle.send(conv, body).await,
                    _ => Err(SendError::Stopped),
                };
                if let Ok(id) = &result {
                    self.sends.claimed(*id);
                }
                let _ = reply.send(result);
            }
            Command::RetrySend(id) | Command::ConfirmedAgain(id) => {
                let service = self.service.as_ref().ok_or("phone.error.send")?;
                let result = if matches!(command, Command::RetrySend(_)) {
                    service.handle.retry_send(id).await
                } else {
                    service.handle.send_again(id, true).await
                };
                if result.is_ok() {
                    self.sends.claimed(id);
                }
                self.view.error = result.err().map(|_| "phone.error.send");
            }
        }
        self.reload().await
    }
}

pub(super) async fn run(
    demo: bool,
    commands: mpsc::UnboundedReceiver<Command>,
    updates: watch::Sender<Snapshot>,
) {
    run_with(demo, commands, updates, engine_starter()).await;
}

async fn run_with(
    demo: bool,
    mut commands: mpsc::UnboundedReceiver<Command>,
    updates: watch::Sender<Snapshot>,
    starter: CallStarter,
) {
    let mut worker = match Worker::open(demo, starter).await {
        Ok(worker) => worker,
        Err(error) => {
            updates.send_modify(|view| {
                view.error = Some(error);
                view.loading = false;
            });
            return;
        }
    };
    loop {
        updates.send_replace(worker.view.clone());
        let command = if let Some(service) = &mut worker.service {
            tokio::select! {
                command = commands.recv() => command,
                Ok(()) = service.states.changed() => {
                    worker.view.sync = service.states.borrow_and_update().clone();
                    if worker.view.sync == SyncState::Idle {
                        worker.sends.synced();
                    }
                    if worker.view.sync == SyncState::Idle && service.discover && service.discovery.is_none() {
                        service.discover = false;
                        let provider = service.provider.clone();
                        service.discovery = Some(tokio::spawn(async move { provider.list_numbers().await }));
                    }
                    if let Err(error) = worker.reload().await { worker.view.error = Some(error); }
                    continue;
                }
                Some(first) = service.events.recv() => {
                    let mut received = Vec::new();
                    let mut next = Some(first);
                    while let Some(event) = next {
                        if let SyncEvent::Received { conv, .. } = event {
                            received.push(conv);
                        }
                        next = service.events.try_recv().ok();
                    }
                    if let Err(error) = worker.reload().await { worker.view.error = Some(error); }
                    if let Err(error) = worker.note_received(received).await { worker.view.error = Some(error); }
                    continue;
                }
                Some(snapshot) = calls_changed(&mut worker.calls) => {
                    worker.on_calls(snapshot).await;
                    continue;
                }
                outcome = async { worker.starting.as_mut().unwrap().await }, if worker.starting.is_some() => {
                    worker.starting = None;
                    worker.call_engine_started(outcome);
                    continue;
                }
                result = async { service.discovery.as_mut().unwrap().await }, if service.discovery.is_some() => {
                    service.discovery = None;
                    if let Ok(Ok(numbers)) = result {
                        let store = worker.store.clone();
                        match blocking(move || {
                            store.replace_numbers(DEFAULT_ACCOUNT, &numbers)?;
                            Ok(numbers)
                        }).await {
                            Ok(numbers) => worker.view.numbers = numbers.into(),
                            Err(error) => worker.view.error = Some(error),
                        }
                    } else {
                        worker.view.error = Some("phone.error.numbers");
                    }
                    // A SIP user may have come with the numbers.
                    worker.start_calls();
                    continue;
                }
            }
        } else {
            tokio::select! {
                command = commands.recv() => command,
                Some(snapshot) = calls_changed(&mut worker.calls) => {
                    worker.on_calls(snapshot).await;
                    continue;
                }
                outcome = async { worker.starting.as_mut().unwrap().await }, if worker.starting.is_some() => {
                    worker.starting = None;
                    worker.call_engine_started(outcome);
                    continue;
                }
            }
        };
        let Some(command) = command else { break };
        if let Err(error) = worker.command(command).await {
            worker.view.error = Some(error);
        }
    }
    if let Some(start) = worker.starting.take() {
        start.abort();
    }
    worker.stop_calls().await;
    worker.stop().await;
}

#[cfg(test)]
mod tests {
    use phone_core::{CountryCode, PhoneNumber};
    use phone_store::{ConversationId, DEFAULT_ACCOUNT, MessageId, PhoneStore};
    use state::phone::model::RowStatus;
    use state::phone::sync::SyncState;

    use super::{SendTracker, build_model};

    fn queued_row() -> (PhoneStore, ConversationId, MessageId) {
        let store = PhoneStore::open_in_memory().unwrap();
        let number = |s| PhoneNumber::parse(s, CountryCode::NANP).unwrap();
        let conv = store
            .ensure_conversation(
                DEFAULT_ACCOUNT,
                &number("+1 438 555 0100"),
                &number("+1 438 555 0101"),
            )
            .unwrap();
        let id = store.insert_outgoing(conv, "test").unwrap();
        (store, conv, id)
    }

    fn status(store: &PhoneStore, conv: ConversationId, sends: &mut SendTracker) -> RowStatus {
        let model = build_model(store, Some(conv), SyncState::Idle, false, sends).unwrap();
        model.thread(conv)[0].status.clone()
    }

    #[test]
    fn a_queued_row_nobody_handed_back_is_about_to_send() {
        let (store, conv, _) = queued_row();
        let mut sends = SendTracker::default();
        assert_eq!(status(&store, conv, &mut sends), RowStatus::Sending);
        assert_eq!(status(&store, conv, &mut sends), RowStatus::Sending);
    }

    #[test]
    fn only_a_send_that_came_back_unsent_waits_for_the_network() {
        let (store, conv, id) = queued_row();
        let other = store.insert_outgoing(conv, "other").unwrap();
        let mut sends = SendTracker::default();
        assert!(store.claim_for_send(id).unwrap());
        sends.claimed(id);
        assert_eq!(status(&store, conv, &mut sends), RowStatus::Sending);
        assert!(store.unclaim(id).unwrap());
        let model = build_model(&store, Some(conv), SyncState::Idle, false, &mut sends).unwrap();
        let row = |m: MessageId| {
            let row = model.thread(conv).iter().find(|row| row.id == m).unwrap();
            row.status.clone()
        };
        assert_eq!(row(id), RowStatus::WillSendOnline);
        assert_eq!(row(other), RowStatus::Sending);
        // The next successful poll flushes the queue.
        sends.synced();
        assert_eq!(status(&store, conv, &mut sends), RowStatus::Sending);
    }

    #[test]
    fn a_returned_row_is_forgotten_once_it_leaves_the_queue() {
        let (store, conv, id) = queued_row();
        let mut sends = SendTracker::default();
        assert!(store.claim_for_send(id).unwrap());
        sends.claimed(id);
        assert!(store.unclaim(id).unwrap());
        assert_eq!(status(&store, conv, &mut sends), RowStatus::WillSendOnline);
        assert!(store.claim_for_send(id).unwrap());
        assert_eq!(status(&store, conv, &mut sends), RowStatus::Sending);
        assert!(sends.returned.is_empty() && sends.claimed.is_empty());
    }

    mod call_engine {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        use phone_core::{CountryCode, PhoneNumber, Secret, Transport};
        use phone_sip::{Command as SipCommand, EngineState, Response, SipEvent};
        use phone_store::DEFAULT_ACCOUNT;
        use state::phone::setup::{BaresipStatus, RegState};
        use state::phone::sip_service::{Engine, EngineFuture, SipService};
        use tokio::sync::{mpsc, oneshot, watch};

        use super::super::{
            CallCommand, CallStarter, Calls, CallsStart, Command, SipView, Snapshot, run_with,
            sip_registration,
        };

        struct Accepting;

        impl Engine for Accepting {
            fn send(&self, _: SipCommand) -> EngineFuture<'_> {
                Box::pin(async {
                    Ok(Response {
                        ok: true,
                        data: String::new(),
                    })
                })
            }
        }

        /// The event and engine-state senders of each fake engine started.
        type Engines = Arc<Mutex<Vec<(mpsc::Sender<SipEvent>, watch::Sender<EngineState>)>>>;

        fn fake_starter(engines: Engines) -> CallStarter {
            Arc::new(move |request| {
                let engines = engines.clone();
                Box::pin(async move {
                    let (events, rx) = mpsc::channel(8);
                    let (state, state_rx) = watch::channel(EngineState::Running);
                    let (service, snapshots) = SipService::from_parts(
                        Arc::new(Accepting),
                        rx,
                        state_rx,
                        Arc::new(Mutex::new(request.store)),
                        DEFAULT_ACCOUNT.into(),
                        PhoneNumber::parse("+1 438 555 0100", CountryCode::NANP).unwrap(),
                        CountryCode::NANP,
                    );
                    engines.lock().unwrap().push((events, state));
                    CallsStart {
                        calls: Some(Calls {
                            service: Arc::new(service),
                            snapshots,
                        }),
                        sip: SipView {
                            baresip: Some(BaresipStatus::Found),
                            registration: RegState::Registering,
                            missing: None,
                            running: true,
                        },
                    }
                })
            })
        }

        struct Rig {
            commands: mpsc::UnboundedSender<Command>,
            views: watch::Receiver<Snapshot>,
        }

        impl Rig {
            fn start(starter: CallStarter) -> Self {
                let (commands, rx) = mpsc::unbounded_channel();
                let (updates, views) = watch::channel(Snapshot::initial());
                tokio::spawn(run_with(true, rx, updates, starter));
                Self { commands, views }
            }

            async fn until(&mut self, what: &str, f: impl Fn(&Snapshot) -> bool) -> Snapshot {
                tokio::time::timeout(Duration::from_secs(10), self.views.wait_for(f))
                    .await
                    .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
                    .expect("worker alive")
                    .clone()
            }

            /// Sends a call command and waits until the worker handled it (commands run in
            /// order, so a dial's answer comes after everything sent before it).
            async fn call(&self, command: CallCommand) {
                self.commands.send(Command::Calls(command)).unwrap();
                let (reply, answer) = oneshot::channel();
                self.commands
                    .send(Command::Calls(CallCommand::Dial(String::new(), reply)))
                    .unwrap();
                let _ = answer.await;
            }
        }

        #[tokio::test]
        async fn sms_sends_while_the_call_engine_start_hangs() {
            let starts = Arc::new(AtomicUsize::new(0));
            let counted = starts.clone();
            // A start that never finishes, like a keyring waiting for an unlock prompt.
            let starter: CallStarter = Arc::new(move |_| {
                counted.fetch_add(1, Ordering::SeqCst);
                Box::pin(std::future::pending())
            });
            let mut rig = Rig::start(starter);
            let view = rig
                .until("SMS ready", |v| {
                    !v.loading && v.ready() && v.selected.is_some()
                })
                .await;
            let (reply, answer) = oneshot::channel();
            rig.commands
                .send(Command::Send(view.selected.unwrap(), "hello".into(), reply))
                .unwrap();
            let sent = tokio::time::timeout(Duration::from_secs(10), answer)
                .await
                .expect("the send is handled while the call engine starts")
                .unwrap();
            assert!(sent.is_ok(), "{sent:?}");
            assert_eq!(starts.load(Ordering::SeqCst), 1);
            // Check again while the start hangs does not stack a second start.
            rig.call(CallCommand::RetrySip).await;
            assert_eq!(starts.load(Ordering::SeqCst), 1);
            assert!(!rig.views.borrow().sip.running);
        }

        #[tokio::test]
        async fn check_again_restarts_only_an_engine_that_cannot_register() {
            let engines = Engines::default();
            let mut rig = Rig::start(fake_starter(engines.clone()));
            rig.until("engine running", |v| v.sip.running).await;
            let (events, _) = engines.lock().unwrap()[0].clone();
            events
                .send(SipEvent::Registered {
                    aor: "sip:demo@demo.invalid".into(),
                })
                .await
                .unwrap();
            rig.until("registered", |v| v.can_call()).await;
            rig.call(CallCommand::RetrySip).await;
            assert_eq!(
                engines.lock().unwrap().len(),
                1,
                "a registered engine stays"
            );

            // The supervisor gives up: Check again shuts it down and starts a new one.
            engines.lock().unwrap()[0]
                .1
                .send_replace(EngineState::Failed("gave up".into()));
            rig.until("failed", |v| {
                matches!(v.sip.registration, RegState::Failed(_))
            })
            .await;
            rig.call(CallCommand::RetrySip).await;
            rig.until("restarted", |v| {
                v.sip.running && v.sip.registration == RegState::Registering
            })
            .await;
            assert_eq!(engines.lock().unwrap().len(), 2);
            assert!(events.is_closed(), "the old engine's service was shut down");

            // A rejected certificate: Check again starts over, verification stays on.
            let (events, _) = engines.lock().unwrap()[1].clone();
            events
                .send(SipEvent::RegistrationFailed {
                    aor: "sip:demo@demo.invalid".into(),
                    reason: "Protocol error".into(),
                })
                .await
                .unwrap();
            rig.until("certificate rejected", |v| {
                v.sip.registration == RegState::CertificateRejected
            })
            .await;
            rig.call(CallCommand::RetrySip).await;
            rig.until("restarted again", |v| {
                v.sip.running && v.sip.registration == RegState::Registering
            })
            .await;
            assert_eq!(engines.lock().unwrap().len(), 3);
        }

        #[tokio::test]
        async fn saving_credentials_restarts_a_registered_engine() {
            let engines = Engines::default();
            let mut rig = Rig::start(fake_starter(engines.clone()));
            rig.until("engine running", |v| v.sip.running).await;
            let (events, _) = engines.lock().unwrap()[0].clone();
            events
                .send(SipEvent::Registered {
                    aor: "sip:demo@demo.invalid".into(),
                })
                .await
                .unwrap();
            rig.until("registered", |v| v.can_call()).await;
            let (done, saved) = oneshot::channel();
            rig.commands
                .send(Command::Save(
                    "owner@example.com".into(),
                    Secret::new("not-a-real-password".into()),
                    done,
                ))
                .unwrap();
            saved.await.unwrap();
            rig.call(CallCommand::DismissNotice).await;
            rig.until("restarted", |v| v.sip.running).await;
            assert_eq!(engines.lock().unwrap().len(), 2);
            assert!(events.is_closed(), "the old engine's service was shut down");
        }

        #[test]
        fn calls_always_register_over_tls_with_srtp() {
            let registration = sip_registration(" sip.example.com ", "100000_phone".into());
            assert_eq!(registration.host, "sip.example.com");
            assert_eq!(registration.transport, Transport::Tls);
            assert!(registration.srtp_mandatory);
        }
    }
}
