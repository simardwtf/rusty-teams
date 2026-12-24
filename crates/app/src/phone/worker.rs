//! One owner for all windows and Teams orgs. Only immutable views cross back to GPUI.
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, TimeDelta, Utc};
use phone_core::{
    AccessReport, CountryCode, FetchQuery, OutgoingSms, PhoneNumber, ProviderError, ProviderFuture,
    ProviderNumber, Secret, SendOutcome, SipRegistration, SmsPeer, SmsProvider, SmsRules,
    Transport,
};
use phone_core::{NumberRoute, SipAccount};
use phone_sip::{BinaryError, CallId};
use phone_store::{CallRow, ConversationId, DEFAULT_ACCOUNT, MessageId, MessageStatus, PhoneStore};
use phone_voipms::{SipServer, Timeouts, VoipMsClient};
use state::phone::{
    account_choice,
    call_model::{CallNotice, CallRow as LiveRow, CallState},
    credentials::{
        CredError, Keyring, SecretStore, delete_account_entries, load_api_password_async,
        sip_entry, store_api_password_async,
    },
    demo,
    model::{Banner, PhoneModel},
    notify::arrival,
    send::SendError,
    settings::{PAUSE_SENDING, PhoneSettings},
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
    /// Saves the settings page; the engine restarts when a call setting changed.
    Settings(PhoneSettings, oneshot::Sender<ResultUi<()>>),
    /// A new SIP password for the number calls register as.
    ReplaceSip(Secret, oneshot::Sender<ResultUi<()>>),
    /// The app is closing: stop the calls (the server hears the goodbye) and end the worker.
    Quit,
    /// Deletes the account's keyring entries and stops sync and calls; history stays.
    Remove(oneshot::Sender<ResultUi<()>>),
    /// An empty name removes the alias.
    Alias(SmsPeer, String, oneshot::Sender<ResultUi<()>>),
    /// Sets one of the three account choices on the worker's own settings, so a page with an
    /// older snapshot cannot undo another pick.
    Choose(ChoiceEdit, oneshot::Sender<ResultUi<()>>),
    /// The provider's sub accounts, number routes and SIP servers for the pickers.
    Choices(oneshot::Sender<ResultUi<Choices>>),
}

/// One account choice; a blank value clears it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ChoiceEdit {
    SubAccount(String),
    Number(String),
    Server(String),
}

/// What the owner can choose from, as the provider lists it now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Choices {
    pub accounts: Vec<SipAccount>,
    pub routes: Vec<NumberRoute>,
    pub servers: Vec<SipServer>,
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
    /// Locale key of the missing piece (account, sub account, number, server, password) that
    /// keeps calls off.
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
    /// Why the calls that failed in this run did, by history row id.
    pub failures: Arc<BTreeMap<i64, String>>,
    pub numbers: Arc<[ProviderNumber]>,
    pub email: String,
    pub connected: bool,
    pub paused: bool,
    pub settings: PhoneSettings,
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
            failures: Arc::default(),
            numbers: Arc::default(),
            email: String::new(),
            connected: false,
            paused: false,
            settings: PhoneSettings::default(),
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

const DEMO_SIP_USER: &str = "100000_demo";
const VOIPMS_ENDPOINT: &str = "https://voip.ms/api/v1/rest.php";

/// The server list `--demo` offers: fictional hosts, no network.
fn demo_servers() -> Vec<SipServer> {
    ["one", "two", "three"]
        .into_iter()
        .map(|name| SipServer {
            pop: name.into(),
            name: format!("Demo {name}"),
            hostname: format!("{name}.sip.example.net"),
            country: "CA".into(),
        })
        .collect()
}

/// The three lists, fetched together; any failure fails all, so a half list never reaches a
/// picker.
async fn load_choices(client: &VoipMsClient) -> ResultUi<Choices> {
    let (accounts, routes, servers) = tokio::join!(
        client.sip_accounts(),
        client.number_routes(),
        client.servers()
    );
    match (accounts, routes, servers) {
        (Ok(accounts), Ok(routes), Ok(servers)) => Ok(Choices {
            accounts,
            routes,
            servers,
        }),
        _ => Err("phone.choose.load_failed"),
    }
}

/// What `--demo` offers besides the servers.
fn demo_choices() -> Choices {
    Choices {
        accounts: vec![SipAccount {
            username: DEMO_SIP_USER.into(),
            description: "Demo".into(),
            encrypted: Some(true),
        }],
        routes: vec![NumberRoute {
            e164: demo::own_number(),
            pop: "one".into(),
            sip_username: Some(DEMO_SIP_USER.into()),
        }],
        servers: demo_servers(),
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
                sip_username: Some(DEMO_SIP_USER.into()),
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

/// The secret store of `--demo`: nothing is stored, so nothing is deleted.
struct NoSecrets;

impl SecretStore for NoSecrets {
    fn delete(&self, _: String) -> state::phone::credentials::SecretFuture {
        Box::pin(async { Ok(()) })
    }
    fn set(&self, _: String, _: Secret) -> state::phone::credentials::SecretFuture {
        Box::pin(async { Ok(()) })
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
    /// Where `Remove` deletes the account's secrets from.
    secrets: Arc<dyn SecretStore>,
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
    /// The plan the engine in flight or running was started with.
    started_plan: Option<PlanKey>,
    /// A fixed provider for tests; demo otherwise uses `DemoProvider`.
    provider: Option<Arc<dyn SmsProvider>>,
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
    view.settings = PhoneSettings::load(&store)?;
    view.paused = view.settings.pause_sending;
    if demo {
        // Chosen, not stored: the demo's calls and screenshots work from the start.
        view.settings.sub_account = Some(DEMO_SIP_USER.into());
        view.settings.default_number = Some(demo::own_number().as_e164().to_owned());
        view.settings.sip_server = demo_servers().first().map(|server| server.hostname.clone());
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
    // What the first sync of the demo provider lists.
    view.numbers = vec![ProviderNumber {
        e164: demo::own_number(),
        provider_ref: "demo".into(),
        sms_enabled: true,
        sip_username: Some(DEMO_SIP_USER.into()),
    }]
    .into();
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
    settings: PhoneSettings,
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

/// A `CallPlan` that can be compared: own number, SIP user, host.
type PlanKey = Result<(String, String, String), &'static str>;

/// What the engine registers with, from the saved choices.
#[derive(Debug)]
struct CallPlan {
    own: PhoneNumber,
    username: String,
    host: String,
}

/// The saved choices a call start needs, or the locale key of the first one missing. A default
/// number the last sync no longer lists counts as not chosen.
fn call_plan(
    has_account: bool,
    numbers: &[ProviderNumber],
    settings: &PhoneSettings,
) -> Result<CallPlan, &'static str> {
    if !has_account {
        return Err("phone.calls.setup.no_account");
    }
    let username = settings
        .sub_account
        .clone()
        .ok_or("phone.calls.setup.no_sub_account")?;
    let own = account_choice::default_number(settings, numbers)
        .ok_or("phone.calls.setup.no_default_number")?
        .e164
        .clone();
    let host = settings
        .sip_server
        .clone()
        .ok_or("phone.calls.setup.no_server")?;
    Ok(CallPlan {
        own,
        username,
        host,
    })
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
    let mut sip = SipView::initial();
    let settings = request.settings;
    let configured = settings.baresip_path.clone();
    let found = tokio::task::spawn_blocking(move || phone_sip::locate(configured.as_deref()))
        .await
        .unwrap_or(Err(BinaryError::NotFound));
    sip.baresip = Some(baresip_status(&found));
    let plan = call_plan(request.has_account, &request.numbers, &settings);
    sip.missing = if found.is_err() {
        None
    } else {
        plan.as_ref().err().copied()
    };
    let (
        Ok(_),
        Ok(CallPlan {
            own,
            username,
            host,
        }),
    ) = (&found, plan)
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
        settings,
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
    async fn open(
        demo: bool,
        starter: CallStarter,
        secrets: Arc<dyn SecretStore>,
        provider: Option<Arc<dyn SmsProvider>>,
    ) -> ResultUi<Self> {
        let (store, mut view) = blocking(move || load(demo)).await?;
        view.loading = false;
        let mut worker = Self {
            store,
            secrets,
            demo,
            focused: false,
            viewing: false,
            sends: SendTracker::default(),
            service: None,
            calls: None,
            ended: HashSet::new(),
            starter,
            starting: None,
            started_plan: None,
            provider,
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
        self.started_plan = Some(self.plan_key());
        let request = StartRequest {
            demo: self.demo,
            store: self.store.clone(),
            has_account: !self.view.email.is_empty(),
            numbers: self.view.numbers.clone(),
            settings: self.view.settings.clone(),
        };
        self.starting = Some(tokio::spawn((self.starter)(request)));
    }

    /// What a start would register with now.
    fn plan_key(&self) -> PlanKey {
        call_plan(
            !self.view.email.is_empty(),
            &self.view.numbers,
            &self.view.settings,
        )
        .map(|plan| (plan.own.as_e164().to_owned(), plan.username, plan.host))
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
        // Added to, never replaced: a restarted engine starts with none.
        if snapshot
            .failures
            .keys()
            .any(|id| !self.view.failures.contains_key(id))
        {
            Arc::make_mut(&mut self.view.failures)
                .extend(snapshot.failures.iter().map(|(id, why)| (*id, why.clone())));
        }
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
            let mut found = Vec::new();
            for conv in convs {
                if let Some(arrival) = arrival(&store, conv, since)? {
                    found.push((conv, arrival.text));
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
        let provider: Arc<dyn SmsProvider> = if let Some(provider) = &self.provider {
            provider.clone()
        } else if self.demo {
            Arc::new(DemoProvider)
        } else {
            let password = match load_api_password_async(DEFAULT_ACCOUNT.into()).await {
                Ok(password) => password,
                Err(CredError::Missing) => return Ok(()),
                Err(_) => return Err(KEYRING_ERROR),
            };
            Arc::new(VoipMsClient::new(
                VOIPMS_ENDPOINT.parse().expect("VoIP.ms endpoint"),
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
                // Read when a first sync runs: a changed setting applies to the next one.
                backfill_days: self.view.settings.backfill_days,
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

    /// Stores the settings of the settings page. The three account choices are the worker's
    /// own: the page's copy may lag, so they only change through `choose`.
    async fn apply_settings(&mut self, new: PhoneSettings) -> ResultUi<()> {
        let kept = &self.view.settings;
        let new = PhoneSettings {
            sip_server: kept.sip_server.clone(),
            sub_account: kept.sub_account.clone(),
            default_number: kept.default_number.clone(),
            ..new
        };
        self.store_settings(new).await
    }

    async fn choose(&mut self, edit: ChoiceEdit) -> ResultUi<()> {
        let mut new = self.view.settings.clone();
        let value = |text: String| Some(text).filter(|text| !text.trim().is_empty());
        match edit {
            ChoiceEdit::SubAccount(text) => new.sub_account = value(text),
            ChoiceEdit::Number(text) => new.default_number = value(text),
            ChoiceEdit::Server(text) => new.sip_server = value(text),
        }
        self.store_settings(new).await
    }

    /// Saves `new`. Pausing reaches the running sync at once, a changed call setting restarts
    /// the engine, and the backfill is read by the next first sync. A changed sub account
    /// takes the previous one's SIP password out of the keyring first; when that fails nothing
    /// changes.
    async fn store_settings(&mut self, new: PhoneSettings) -> ResultUi<()> {
        let new = new.normalized();
        let previous = self.view.settings.normalized().sub_account;
        let mut stale: Vec<String> = match (&previous, &new.sub_account) {
            (Some(previous), chosen) if chosen.as_ref() != Some(previous) => {
                vec![previous.clone()]
            }
            // An upgrade: calls used the first number's SIP user, whose password the keyring
            // may still hold, with the other numbers' users.
            (None, Some(chosen)) => self
                .view
                .numbers
                .iter()
                .filter_map(|number| number.sip_username.clone())
                .filter(|user| user != chosen)
                .collect(),
            _ => Vec::new(),
        };
        stale.sort();
        stale.dedup();
        for user in stale {
            self.secrets
                .delete(sip_entry(DEFAULT_ACCOUNT, &user))
                .await
                .map_err(|_| KEYRING_ERROR)?;
        }
        let (store, saved) = (self.store.clone(), new.clone());
        blocking(move || saved.save(&store)).await?;
        let old = std::mem::replace(&mut self.view.settings, new.clone());
        self.view.paused = new.pause_sending;
        if old.pause_sending != new.pause_sending
            && let Some(service) = &self.service
        {
            service.handle.pause_sending(new.pause_sending);
        }
        if old.engine_differs(&new) {
            self.restart_calls().await;
        }
        Ok(())
    }

    /// Stores the SIP password for the chosen sub account.
    async fn replace_sip(&mut self, password: Secret) -> ResultUi<()> {
        let username = self
            .view
            .settings
            .sub_account
            .clone()
            .ok_or("phone.settings.error.no_sip_user")?;
        self.secrets
            .set(sip_entry(DEFAULT_ACCOUNT, &username), password)
            .await
            .map_err(|_| KEYRING_ERROR)?;
        self.restart_calls().await;
        Ok(())
    }

    /// Signs the account out: sync and calls stop, then the API password and every SIP
    /// password leave the keyring. The SMS and call history stay. When the keyring refuses,
    /// the account stays listed so Remove can be tried again.
    async fn remove_account(&mut self) -> ResultUi<()> {
        self.stop().await;
        if let Some(start) = self.starting.take() {
            start.abort();
        }
        self.stop_calls().await;
        let mut usernames: Vec<String> = self
            .view
            .numbers
            .iter()
            .filter_map(|number| number.sip_username.clone())
            .chain(self.view.settings.sub_account.clone())
            .collect();
        usernames.sort();
        usernames.dedup();
        delete_account_entries(&*self.secrets, DEFAULT_ACCOUNT, &usernames)
            .await
            .map_err(|_| KEYRING_ERROR)?;
        let store = self.store.clone();
        let cleared = PhoneSettings {
            sub_account: None,
            default_number: None,
            ..self.view.settings.clone()
        };
        let saved = cleared.clone();
        blocking(move || {
            store.upsert_account(DEFAULT_ACCOUNT, "voipms", "VoIP.ms", "", Utc::now())?;
            store.replace_numbers(DEFAULT_ACCOUNT, &[])?;
            saved.save(&store)
        })
        .await?;
        self.view.settings = cleared;
        self.view.email.clear();
        self.view.numbers = Arc::default();
        self.view.error = None;
        self.view.sync = SyncState::Idle;
        Ok(())
    }

    fn choices(&self, reply: oneshot::Sender<ResultUi<Choices>>) {
        if self.demo {
            let _ = reply.send(Ok(demo_choices()));
            return;
        }
        let email = self.view.email.clone();
        tokio::spawn(async move {
            let result = match load_api_password_async(DEFAULT_ACCOUNT.into()).await {
                Ok(password) => {
                    let client = VoipMsClient::new(
                        VOIPMS_ENDPOINT.parse().expect("VoIP.ms endpoint"),
                        email,
                        password,
                        Timeouts::default(),
                    );
                    load_choices(&client).await
                }
                Err(_) => Err(KEYRING_ERROR),
            };
            let _ = reply.send(result);
        });
    }

    async fn command(&mut self, command: Command) -> ResultUi<()> {
        match command {
            // `run_with` ends its loop on Quit before a command is run; the arm completes the match.
            Command::Quit => return Ok(()),
            Command::Choices(reply) => {
                self.choices(reply);
                return Ok(());
            }
            Command::Choose(edit, done) => {
                let result = self.choose(edit).await;
                let _ = done.send(result);
                result?;
            }
            Command::Settings(settings, done) => {
                let result = self.apply_settings(settings).await;
                let _ = done.send(result);
                result?;
            }
            Command::ReplaceSip(password, done) => {
                let result = self.replace_sip(password).await;
                let _ = done.send(result);
                result?;
            }
            Command::Remove(done) => {
                let result = self.remove_account().await;
                let _ = done.send(result);
                result?;
            }
            Command::Alias(peer, name, done) => {
                let store = self.store.clone();
                let result = blocking(move || store.set_alias(&peer, &name)).await;
                let _ = done.send(result);
                result?;
            }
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
                    store.set_setting(PAUSE_SENDING, if paused { "true" } else { "false" })
                })
                .await?;
                self.view.paused = paused;
                self.view.settings.pause_sending = paused;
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
    let secrets: Arc<dyn SecretStore> = if demo {
        // Demo never touches the keyring.
        Arc::new(NoSecrets)
    } else {
        Arc::new(Keyring)
    };
    run_with(demo, commands, updates, engine_starter(), secrets, None).await;
}

/// How long a quit waits for a call engine start that is still in flight.
const QUIT_START_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

async fn run_with(
    demo: bool,
    mut commands: mpsc::UnboundedReceiver<Command>,
    updates: watch::Sender<Snapshot>,
    starter: CallStarter,
    secrets: Arc<dyn SecretStore>,
    provider: Option<Arc<dyn SmsProvider>>,
) {
    let mut worker = match Worker::open(demo, starter, secrets, provider).await {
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
                    // A SIP user may have come with the numbers: a start already in flight
                    // began without them, so it starts over.
                    // The default number may have left the list: an engine that runs on an
                    // older plan starts over too.
                    if worker.starting.is_some()
                        || (worker.calls.is_some()
                            && worker.started_plan.as_ref() != Some(&worker.plan_key()))
                    {
                        worker.restart_calls().await;
                    } else {
                        worker.start_calls();
                    }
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
        if matches!(command, Command::Quit) {
            break;
        }
        if let Err(error) = worker.command(command).await {
            worker.view.error = Some(error);
        }
    }
    // A start in flight may be about to bring baresip up: it gets a moment to finish, so that
    // its calls are stopped with the others; one that hangs (a keyring prompt) is cut off.
    if let Some(mut start) = worker.starting.take() {
        match tokio::time::timeout(QUIT_START_WAIT, &mut start).await {
            Ok(outcome) => worker.call_engine_started(outcome),
            Err(_) => start.abort(),
        }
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

        use state::phone::credentials::{SecretFuture, SecretStore};
        use state::phone::send::SendError;
        use state::phone::settings::{PhoneSettings, Ringtone};

        use super::super::{
            CallCommand, CallStarter, Calls, CallsStart, ChoiceEdit, Command, SipView, Snapshot,
            call_plan, load_choices, run_with, sip_registration,
        };
        use state::phone::credentials::sip_entry;

        /// Records the entries asked to be deleted (`.0`) and stored (`.1`); nothing touches a
        /// keyring and no password value is kept.
        #[derive(Clone, Default)]
        struct FakeSecrets(Arc<Mutex<Vec<String>>>, Arc<Mutex<Vec<String>>>);

        impl SecretStore for FakeSecrets {
            fn delete(&self, entry: String) -> SecretFuture {
                self.0.lock().unwrap().push(entry);
                Box::pin(async { Ok(()) })
            }
            fn set(&self, entry: String, _: Secret) -> SecretFuture {
                self.1.lock().unwrap().push(entry);
                Box::pin(async { Ok(()) })
            }
        }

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
            logging_starter(engines, Arc::default(), None)
        }

        /// Like the engine start: remembers the settings it was given and, with `profile`,
        /// writes the baresip profile `config` from them.
        fn logging_starter(
            engines: Engines,
            seen: Arc<Mutex<Vec<PhoneSettings>>>,
            profile: Option<std::path::PathBuf>,
        ) -> CallStarter {
            Arc::new(move |request| {
                let engines = engines.clone();
                seen.lock().unwrap().push(request.settings.clone());
                if let Some(root) = &profile {
                    phone_sip::PrivateProfile::create(root, &request.settings.profile_config(1))
                        .unwrap();
                }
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
            task: tokio::task::JoinHandle<()>,
        }

        impl Rig {
            fn start(starter: CallStarter) -> Self {
                Self::start_with(starter, FakeSecrets::default())
            }

            fn start_with(starter: CallStarter, secrets: FakeSecrets) -> Self {
                Self::start_listing(starter, secrets, None)
            }

            fn start_listing(
                starter: CallStarter,
                secrets: FakeSecrets,
                provider: Option<Arc<dyn phone_core::SmsProvider>>,
            ) -> Self {
                let (commands, rx) = mpsc::unbounded_channel();
                let (updates, views) = watch::channel(Snapshot::initial());
                let task = tokio::spawn(run_with(
                    true,
                    rx,
                    updates,
                    starter,
                    Arc::new(secrets),
                    provider,
                ));
                Self {
                    commands,
                    views,
                    task,
                }
            }

            async fn settings(&self, settings: PhoneSettings) {
                let (done, saved) = oneshot::channel();
                self.commands
                    .send(Command::Settings(settings, done))
                    .unwrap();
                saved.await.unwrap().unwrap();
            }

            async fn choose(&self, edit: ChoiceEdit) {
                let (done, chosen) = oneshot::channel();
                self.commands.send(Command::Choose(edit, done)).unwrap();
                chosen.await.unwrap().unwrap();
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
            // Number discovery finishing while the start hangs starts over once (below);
            // wait for that, then Check again must not stack another start.
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while starts.load(Ordering::SeqCst) < 2 {
                assert!(std::time::Instant::now() < deadline, "discovery restarts");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            rig.call(CallCommand::RetrySip).await;
            assert_eq!(starts.load(Ordering::SeqCst), 2);
            assert!(!rig.views.borrow().sip.running);
        }

        #[tokio::test]
        async fn a_start_that_ends_just_after_quit_gets_its_calls_stopped() {
            let engines = Engines::default();
            let started = Arc::new(AtomicUsize::new(0));
            let (inner, counted) = (fake_starter(engines.clone()), started.clone());
            // The engine comes up 300 ms after the start began.
            let starter: CallStarter = Arc::new(move |request| {
                counted.fetch_add(1, Ordering::SeqCst);
                let start = inner(request);
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    start.await
                })
            });
            let rig = Rig::start(starter);
            while started.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            rig.commands.send(Command::Quit).unwrap();
            tokio::time::timeout(Duration::from_secs(10), rig.task)
                .await
                .expect("the worker ended")
                .unwrap();
            let engines = engines.lock().unwrap();
            assert!(!engines.is_empty(), "the start was waited for, not aborted");
            assert!(
                engines.iter().all(|(events, _)| events.is_closed()),
                "the engine that came up was shut down"
            );
        }

        #[tokio::test]
        async fn quit_ends_the_worker_and_stops_the_calls() {
            let engines = Engines::default();
            let mut rig = Rig::start(fake_starter(engines.clone()));
            rig.until("engine running", |v| {
                v.sip.running && v.numbers.iter().any(|n| n.sip_username.is_some())
            })
            .await;
            let (events, _) = engines.lock().unwrap().last().unwrap().clone();
            assert!(!events.is_closed());
            // The sender stays alive: only the command ends the worker, as when the app quits.
            rig.commands.send(Command::Quit).unwrap();
            tokio::time::timeout(Duration::from_secs(10), &mut rig.task)
                .await
                .expect("the worker ended")
                .unwrap();
            assert!(events.is_closed(), "the call service was shut down");
            drop(rig.commands);
        }

        #[tokio::test]
        async fn check_again_restarts_only_an_engine_that_cannot_register() {
            let engines = Engines::default();
            let mut rig = Rig::start(fake_starter(engines.clone()));
            // Number discovery may restart the first start; count from the engine after it.
            rig.until("engine running", |v| {
                v.sip.running && v.numbers.iter().any(|n| n.sip_username.is_some())
            })
            .await;
            let base = engines.lock().unwrap().len() - 1;
            let (events, _) = engines.lock().unwrap()[base].clone();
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
                base + 1,
                "a registered engine stays"
            );

            // The supervisor gives up: Check again shuts it down and starts a new one.
            engines.lock().unwrap()[base]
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
            assert_eq!(engines.lock().unwrap().len(), base + 2);
            assert!(events.is_closed(), "the old engine's service was shut down");

            // A rejected certificate: Check again starts over, verification stays on.
            let (events, _) = engines.lock().unwrap()[base + 1].clone();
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
            assert_eq!(engines.lock().unwrap().len(), base + 3);
        }

        #[tokio::test]
        async fn saving_credentials_restarts_a_registered_engine() {
            let engines = Engines::default();
            let mut rig = Rig::start(fake_starter(engines.clone()));
            // Number discovery may restart the first start; count from the engine after it.
            rig.until("engine running", |v| {
                v.sip.running && v.numbers.iter().any(|n| n.sip_username.is_some())
            })
            .await;
            let base = engines.lock().unwrap().len() - 1;
            let (events, _) = engines.lock().unwrap()[base].clone();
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
            assert_eq!(engines.lock().unwrap().len(), base + 2);
            assert!(events.is_closed(), "the old engine's service was shut down");
        }

        #[tokio::test]
        async fn number_discovery_during_a_hanging_start_starts_over() {
            let starts = Arc::new(AtomicUsize::new(0));
            let counted = starts.clone();
            let seen_numbers = Arc::new(Mutex::new(Vec::new()));
            let seen = seen_numbers.clone();
            // The first start hangs like a locked keyring; the second one finishes.
            let engines = Engines::default();
            let fake = fake_starter(engines.clone());
            let starter: CallStarter = Arc::new(move |request| {
                seen.lock().unwrap().push(request.numbers.len());
                if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                    Box::pin(std::future::pending())
                } else {
                    fake(request)
                }
            });
            let mut rig = Rig::start(starter);
            rig.until("restarted engine runs", |v| v.sip.running).await;
            assert_eq!(starts.load(Ordering::SeqCst), 2);
            let seen = seen_numbers.lock().unwrap().clone();
            assert!(
                seen[1] > seen[0],
                "the restart sees the discovered numbers: {seen:?}"
            );
        }

        #[tokio::test]
        async fn audio_change_rewrites_config_and_restarts_engine() {
            let profile = tempfile::tempdir().unwrap();
            let engines = Engines::default();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let starter =
                logging_starter(engines.clone(), seen.clone(), Some(profile.path().into()));
            let mut rig = Rig::start(starter);
            // Number discovery may restart the first start; settle on the engine after it.
            rig.until("engine running", |v| {
                v.sip.running && v.numbers.iter().any(|n| n.sip_username.is_some())
            })
            .await;
            let config = || std::fs::read_to_string(profile.path().join("config")).unwrap();
            assert!(!config().contains("audio_player"), "{}", config());
            let started = engines.lock().unwrap().len();
            let (events, _) = engines.lock().unwrap().last().unwrap().clone();

            let mut settings = rig.views.borrow().settings.clone();
            settings.audio_module = "alsa".into();
            settings.audio_device_out = "hw:1,0".into();
            settings.ringtone = Ringtone::Silent;
            rig.settings(settings.clone()).await;
            rig.until("restarted", |v| {
                v.sip.running && v.settings == settings.normalized()
            })
            .await;
            assert_eq!(engines.lock().unwrap().len(), started + 1);
            assert!(events.is_closed(), "the old engine was shut down");
            assert_eq!(seen.lock().unwrap().last(), Some(&settings));
            let text = config();
            assert!(text.contains("audio_player \"alsa,hw:1,0\""), "{text}");
            assert!(text.contains("audio_path"), "{text}");

            // Settings the engine does not read leave it running.
            settings.preview_text = true;
            settings.backfill_days = 60;
            settings.pause_sending = true;
            rig.settings(settings.clone()).await;
            let view = rig.until("paused", |v| v.paused).await;
            assert_eq!(view.settings.backfill_days, 60);
            // Pausing reached the running sync: it refuses the send itself.
            let (reply, answer) = oneshot::channel();
            rig.commands
                .send(Command::Send(view.selected.unwrap(), "hello".into(), reply))
                .unwrap();
            assert_eq!(answer.await.unwrap(), Err(SendError::Paused));
            assert_eq!(engines.lock().unwrap().len(), started + 1);
        }

        #[tokio::test]
        async fn remove_account_deletes_keyring_entries_and_keeps_history() {
            let secrets = FakeSecrets::default();
            let engines = Engines::default();
            let mut rig = Rig::start_with(fake_starter(engines.clone()), secrets.clone());
            let before = rig
                .until("synced with a SIP user", |v| {
                    v.ready() && v.sip.running && v.numbers.iter().any(|n| n.sip_username.is_some())
                })
                .await;
            assert!(!before.model.conversations().is_empty());
            assert!(!before.calls.is_empty());
            let (events, _) = engines.lock().unwrap().last().unwrap().clone();

            let (done, removed) = oneshot::channel();
            rig.commands.send(Command::Remove(done)).unwrap();
            removed.await.unwrap().unwrap();

            assert_eq!(
                *secrets.0.lock().unwrap(),
                [
                    format!("{DEMO}.api", DEMO = phone_store::DEFAULT_ACCOUNT),
                    format!("{}.sip.100000_demo", phone_store::DEFAULT_ACCOUNT),
                ]
            );
            let after = rig
                .until("signed out", |v| v.email.is_empty() && !v.connected)
                .await;
            assert!(!after.sip.running && after.numbers.is_empty());
            assert!(events.is_closed(), "the call engine was shut down");
            assert_eq!(
                after.model.conversations().len(),
                before.model.conversations().len(),
                "SMS history stays"
            );
            assert_eq!(after.calls.len(), before.calls.len(), "call history stays");
        }

        fn number(e164: &str, sip: Option<&str>) -> phone_core::ProviderNumber {
            phone_core::ProviderNumber {
                e164: PhoneNumber::parse(e164, CountryCode::NANP).unwrap(),
                provider_ref: e164.into(),
                sms_enabled: true,
                sip_username: sip.map(Into::into),
            }
        }

        #[test]
        fn calls_stay_off_until_each_choice_is_made() {
            let numbers = [
                number("+14385550100", Some("100000_first")),
                number("+15145550111", None),
            ];
            let mut settings = PhoneSettings::default();
            let plan = |s: &PhoneSettings| call_plan(true, &numbers, s);
            assert_eq!(
                plan(&settings).err(),
                Some("phone.calls.setup.no_sub_account")
            );
            settings.sub_account = Some("100000_mine".into());
            assert_eq!(
                plan(&settings).err(),
                Some("phone.calls.setup.no_default_number")
            );
            settings.default_number = Some("+15145550111".into());
            assert_eq!(plan(&settings).err(), Some("phone.calls.setup.no_server"));
            settings.sip_server = Some("montreal1.voip.ms".into());
            let ready = plan(&settings).unwrap();
            assert_eq!(ready.username, "100000_mine");
            assert_eq!(ready.own.as_e164(), "+15145550111");
            assert_eq!(ready.host, "montreal1.voip.ms");
            assert_eq!(
                call_plan(false, &numbers, &settings).err(),
                Some("phone.calls.setup.no_account")
            );
        }

        #[test]
        fn a_vanished_default_number_turns_calls_off() {
            let settings = PhoneSettings {
                sub_account: Some("100000_mine".into()),
                default_number: Some("+19995550123".into()),
                sip_server: Some("montreal1.voip.ms".into()),
                ..PhoneSettings::default()
            };
            let numbers = [number("+14385550100", Some("100000_mine"))];
            assert_eq!(
                call_plan(true, &numbers, &settings).err(),
                Some("phone.calls.setup.no_default_number")
            );
        }

        #[tokio::test]
        async fn the_sip_password_is_stored_for_the_chosen_sub_account() {
            let secrets = FakeSecrets::default();
            let mut rig = Rig::start_with(fake_starter(Engines::default()), secrets.clone());
            rig.until("loaded", |v| v.ready()).await;
            rig.choose(ChoiceEdit::SubAccount("100000_chosen".into()))
                .await;
            let (done, stored) = oneshot::channel();
            rig.commands
                .send(Command::ReplaceSip(Secret::new("fake".into()), done))
                .unwrap();
            stored.await.unwrap().unwrap();
            assert_eq!(
                *secrets.1.lock().unwrap(),
                [sip_entry(DEFAULT_ACCOUNT, "100000_chosen")]
            );
        }

        #[tokio::test]
        async fn changing_the_sub_account_deletes_the_old_password() {
            let secrets = FakeSecrets::default();
            let mut rig = Rig::start_with(fake_starter(Engines::default()), secrets.clone());
            rig.until("loaded", |v| v.ready()).await;
            rig.choose(ChoiceEdit::SubAccount("100000_next".into()))
                .await;
            let deleted = secrets.0.lock().unwrap().clone();
            assert_eq!(deleted, [sip_entry(DEFAULT_ACCOUNT, "100000_demo")]);
            assert!(!deleted.contains(&sip_entry(DEFAULT_ACCOUNT, "100000_next")));
            // The same choice again deletes nothing.
            rig.choose(ChoiceEdit::SubAccount("100000_next".into()))
                .await;
            assert_eq!(secrets.0.lock().unwrap().len(), 1);
        }

        #[tokio::test]
        async fn removing_the_account_clears_the_choices() {
            let secrets = FakeSecrets::default();
            let mut rig = Rig::start_with(fake_starter(Engines::default()), secrets.clone());
            rig.until("loaded", |v| v.ready()).await;
            rig.choose(ChoiceEdit::SubAccount("100000_chosen".into()))
                .await;
            let (done, removed) = oneshot::channel();
            rig.commands.send(Command::Remove(done)).unwrap();
            removed.await.unwrap().unwrap();
            let after = rig.until("signed out", |v| v.email.is_empty()).await;
            assert_eq!(after.settings.sub_account, None);
            assert_eq!(after.settings.default_number, None);
            assert!(
                secrets
                    .0
                    .lock()
                    .unwrap()
                    .contains(&sip_entry(DEFAULT_ACCOUNT, "100000_chosen"))
            );
        }

        #[tokio::test]
        async fn a_failed_list_leaves_the_saved_choices() {
            let client = phone_voipms::VoipMsClient::new(
                "http://127.0.0.1:1/".parse().unwrap(),
                "owner@example.com".into(),
                Secret::new("fake".into()),
                phone_voipms::Timeouts::default(),
            );
            assert_eq!(
                load_choices(&client).await.err(),
                Some("phone.choose.load_failed")
            );
            let mut rig = Rig::start(fake_starter(Engines::default()));
            let before = rig.until("loaded", |v| v.ready()).await.settings;
            let (reply, answer) = oneshot::channel();
            rig.commands.send(Command::Choices(reply)).unwrap();
            let _ = answer.await;
            rig.settings(before.clone()).await;
            let after = rig.until("settled", |_| true).await.settings;
            assert_eq!(after.sub_account, before.sub_account);
            assert_eq!(after.default_number, before.default_number);
        }

        #[tokio::test]
        async fn two_quick_choices_both_stay() {
            let mut rig = Rig::start(fake_starter(Engines::default()));
            rig.until("loaded", |v| v.ready()).await;
            for edit in [
                ChoiceEdit::SubAccount("100000_a".into()),
                ChoiceEdit::Number("+15145550111".into()),
                ChoiceEdit::Server("toronto1.voip.ms".into()),
            ] {
                let (done, _) = oneshot::channel();
                rig.commands.send(Command::Choose(edit, done)).unwrap();
            }
            let view = rig
                .until("all three", |v| {
                    v.settings.sip_server.as_deref() == Some("toronto1.voip.ms")
                })
                .await;
            assert_eq!(view.settings.sub_account.as_deref(), Some("100000_a"));
            assert_eq!(
                view.settings.default_number.as_deref(),
                Some("+15145550111")
            );
        }

        #[tokio::test]
        async fn a_stale_settings_save_keeps_the_choices() {
            let mut rig = Rig::start(fake_starter(Engines::default()));
            let stale = rig.until("loaded", |v| v.ready()).await.settings;
            rig.choose(ChoiceEdit::SubAccount("100000_a".into())).await;
            rig.choose(ChoiceEdit::Number("+15145550111".into())).await;
            rig.choose(ChoiceEdit::Server("toronto1.voip.ms".into()))
                .await;
            // A page that still holds the snapshot from before saves an unrelated change.
            rig.settings(PhoneSettings {
                backfill_days: 7,
                ..stale.clone()
            })
            .await;
            let view = rig.until("saved", |v| v.settings.backfill_days == 7).await;
            assert_eq!(view.settings.sub_account.as_deref(), Some("100000_a"));
            assert_eq!(
                view.settings.default_number.as_deref(),
                Some("+15145550111")
            );
            assert_eq!(
                view.settings.sip_server.as_deref(),
                Some("toronto1.voip.ms")
            );
            // And after Remove the stale values do not come back.
            let (done, removed) = oneshot::channel();
            rig.commands.send(Command::Remove(done)).unwrap();
            removed.await.unwrap().unwrap();
            rig.settings(stale).await;
            let view = rig.until("signed out", |v| v.email.is_empty()).await;
            assert_eq!(view.settings.sub_account, None);
            assert_eq!(view.settings.default_number, None);
        }

        /// A provider whose number list the test changes.
        struct Listing(Mutex<Vec<phone_core::ProviderNumber>>);

        impl phone_core::SmsProvider for Listing {
            fn check_access(&self) -> phone_core::ProviderFuture<'_, phone_core::AccessReport> {
                Box::pin(async { Ok(phone_core::AccessReport { seen_ip: None }) })
            }
            fn list_numbers(
                &self,
            ) -> phone_core::ProviderFuture<'_, Vec<phone_core::ProviderNumber>> {
                let numbers = self.0.lock().unwrap().clone();
                Box::pin(async move { Ok(numbers) })
            }
            fn send_sms<'a>(
                &'a self,
                _: &'a phone_core::OutgoingSms,
            ) -> phone_core::ProviderFuture<'a, phone_core::SendOutcome> {
                Box::pin(async { Err(phone_core::ProviderError::Malformed) })
            }
            fn fetch_sms(
                &self,
                _: phone_core::FetchQuery,
            ) -> phone_core::ProviderFuture<'_, Vec<phone_core::ProviderSms>> {
                Box::pin(async { Ok(Vec::new()) })
            }
        }

        #[tokio::test]
        async fn a_default_number_that_vanishes_in_discovery_restarts_the_engine() {
            let demo_number = state::phone::demo::own_number();
            let listed = |e164: &str| phone_core::ProviderNumber {
                e164: PhoneNumber::parse(e164, CountryCode::NANP).unwrap(),
                provider_ref: e164.into(),
                sms_enabled: true,
                sip_username: Some("100000_demo".into()),
            };
            let provider = Arc::new(Listing(Mutex::new(vec![phone_core::ProviderNumber {
                e164: demo_number.clone(),
                provider_ref: "demo".into(),
                sms_enabled: true,
                sip_username: Some("100000_demo".into()),
            }])));
            let engines = Engines::default();
            let mut rig = Rig::start_listing(
                fake_starter(engines.clone()),
                FakeSecrets::default(),
                Some(provider.clone()),
            );
            rig.until("running", |v| v.sip.running).await;
            // The first discovery lists the same number: no restart.
            rig.until("discovered", |v| {
                v.numbers.iter().any(|n| n.provider_ref == "demo")
            })
            .await;
            tokio::time::sleep(Duration::from_millis(200)).await;
            let started = engines.lock().unwrap().len();
            *provider.0.lock().unwrap() = vec![listed("+15145550111")];
            rig.commands.send(Command::Refresh).unwrap();
            rig.until("replaced", |v| {
                v.numbers.iter().all(|n| n.provider_ref != "demo") && !v.numbers.is_empty()
            })
            .await;
            tokio::time::timeout(Duration::from_secs(5), async {
                while engines.lock().unwrap().len() <= started {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the engine restarted without the vanished number");
        }

        #[tokio::test]
        async fn the_first_sub_account_deletes_other_numbers_legacy_passwords() {
            let secrets = FakeSecrets::default();
            let mut rig = Rig::start_with(fake_starter(Engines::default()), secrets.clone());
            rig.until("loaded", |v| v.ready() && !v.numbers.is_empty())
                .await;
            // An upgrade: no sub account chosen yet.
            rig.choose(ChoiceEdit::SubAccount(String::new())).await;
            secrets.0.lock().unwrap().clear();
            rig.choose(ChoiceEdit::SubAccount("100000_new".into()))
                .await;
            assert_eq!(
                *secrets.0.lock().unwrap(),
                [sip_entry(DEFAULT_ACCOUNT, "100000_demo")]
            );
            // Choosing the number's own user keeps its password.
            rig.choose(ChoiceEdit::SubAccount(String::new())).await;
            secrets.0.lock().unwrap().clear();
            rig.choose(ChoiceEdit::SubAccount("100000_demo".into()))
                .await;
            assert!(secrets.0.lock().unwrap().is_empty());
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
