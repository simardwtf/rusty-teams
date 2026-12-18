//! App-wide SMS sync service (spec 7.2, 7.7).
//!
//! One owner task polls the provider on a timer, so two polls never run at once: every 30 s
//! with the window focused, every 2 min in the background, and after a provider error a
//! doubling backoff up to 15 min that a success resets. `NotAllowedIp` and `BadCredentials`
//! pause polling in a needs-attention state without a retry loop: the address is checked again
//! after 15 min or on [`SyncHandle::retry`], the credentials only after
//! [`SyncHandle::credentials_changed`].
//!
//! A poll asks for messages from `last_seen − 1 h` to now (UTC), never more than 92 days back;
//! the first one goes back [`SyncConfig::backfill_days`]. Unconfirmed sends are reconciled
//! before the batch is stored, the batch is deduplicated by provider id, and `last_seen` moves
//! only once the batch is stored. Sending is in [`super::send`]. Store work runs on the blocking
//! pool; the store mutex is never held across an await. Events never hold the service back (see
//! [`EventSink`]).

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::future::{Future, pending};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Days, NaiveTime, TimeDelta, Utc};
use phone_core::{
    DailyUsage, Direction, FetchQuery, ProviderError, ProviderSms, SmsProvider, SmsRules,
};
use phone_store::{ConversationId, DEFAULT_ACCOUNT, MessageId, PhoneStore, Upsert};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until};

use super::send::{self, InFlight};
use crate::live_backoff::doubling;

/// Poll interval while the app window is focused.
pub const POLL_FOCUSED: Duration = Duration::from_secs(30);
/// Poll interval while it is not.
pub const POLL_BACKGROUND: Duration = Duration::from_secs(120);
/// Longest wait between failed polls.
pub const BACKOFF_MAX: Duration = Duration::from_secs(15 * 60);
/// After `NotAllowedIp` the address is checked again this long later, without a Retry.
pub const ALLOWLIST_RECHECK: Duration = Duration::from_secs(15 * 60);
/// Each poll window starts this long before the end of the last one.
pub const OVERLAP: TimeDelta = TimeDelta::hours(1);
/// Longest poll window in UTC calendar days, both ends included.
pub const MAX_RANGE_DAYS: u64 = 92;
/// Default first-sync backfill in days.
pub const BACKFILL_DAYS: u16 = 30;
/// Largest backfill setting.
pub const MAX_BACKFILL_DAYS: u16 = 90;
/// Capacity of the consumer's event channel; beyond it [`EventSink`] merges a backlog.
const EVENT_BUFFER: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncConfig {
    /// Phone account polled through the provider; conversations and `last_seen` are kept
    /// under it.
    pub account: String,
    pub rules: SmsRules,
    /// First-sync backfill in days, clamped to `1..=MAX_BACKFILL_DAYS`.
    pub backfill_days: u16,
    /// Whether the app window is focused at start (see [`SyncHandle::set_focused`]).
    pub focused: bool,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            account: DEFAULT_ACCOUNT.to_owned(),
            rules: SmsRules::default(),
            backfill_days: BACKFILL_DAYS,
            focused: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncState {
    Idle,
    Polling,
    /// The last poll failed; the next one starts at `until`.
    Backoff {
        until: Instant,
    },
    /// Polling waits for the user (see [`Attention`]).
    NeedsAttention(Attention),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attention {
    /// The credentials work but this address is not on the provider allowlist; `seen_ip` is
    /// the address the provider sees, when it reports one.
    NotAllowedIp { seen_ip: Option<String> },
    /// The provider refused the credentials.
    BadCredentials,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncEvent {
    /// `count` new incoming messages were stored in `conv`.
    Received { conv: ConversationId, count: u32 },
    /// A message was stored or changed state.
    MessageChanged(MessageId),
    /// The daily sending level changed (rolling 24 h).
    DailyUsage(DailyUsage),
}

/// State shared by the owner task, the handles and the send tasks.
pub(super) struct Shared {
    pub(super) provider: Arc<dyn SmsProvider>,
    store: Arc<Mutex<PhoneStore>>,
    pub(super) account: String,
    pub(super) rules: SmsRules,
    backfill_days: u16,
    /// Startup recovery (`sending → unknown`), before any other store work of this service.
    recovered: Once,
    /// Sends between their claim and their stored answer. Changed only with the store locked;
    /// [`SyncHandle::stopped`] waits for it to empty.
    pub(super) in_flight: watch::Sender<Vec<InFlight>>,
    pub(super) paused: AtomicBool,
    pub(super) closed: AtomicBool,
    events: EventSink,
    /// Daily level last emitted. Changed only with the store locked.
    pub(super) usage: Mutex<DailyUsage>,
}

impl Shared {
    /// Runs `f` on the blocking pool with the store locked. `None` when the runtime is shutting
    /// down and dropped the task before it ran.
    pub(super) async fn with_store<T: Send + 'static>(
        self: &Arc<Self>,
        f: impl FnOnce(&Self, &PhoneStore) -> T + Send + 'static,
    ) -> Option<T> {
        let shared = Arc::clone(self);
        let task = tokio::task::spawn_blocking(move || {
            let store = shared.store.lock().unwrap_or_else(PoisonError::into_inner);
            shared
                .recovered
                .call_once(|| match store.sending_to_unknown_on_start() {
                    Ok(0) => {}
                    Ok(n) => log::info!("phone sync: {n} interrupted sends are now unconfirmed"),
                    Err(e) => log::warn!("phone sync: startup recovery failed: {e}"),
                });
            f(&shared, &store)
        });
        match task.await {
            Ok(value) => Some(value),
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            Err(_) => None,
        }
    }

    /// Never waits (see [`EventSink`]).
    pub(super) fn emit(&self, event: SyncEvent) {
        self.events.send(event);
    }
}

/// Drives a running service. Cheap to clone; all clones drive the same service. Sending is
/// in [`super::send`].
#[derive(Clone)]
pub struct SyncHandle {
    pub(super) shared: Arc<Shared>,
    commands: mpsc::UnboundedSender<Command>,
}

impl SyncHandle {
    /// Polls now, unless a poll is running, a backoff is pending or polling needs attention.
    pub fn poll_now(&self) {
        self.command(Command::PollNow);
    }

    /// Focused: poll every [`POLL_FOCUSED`]; otherwise every [`POLL_BACKGROUND`].
    pub fn set_focused(&self, focused: bool) {
        self.command(Command::Focused(focused));
    }

    /// The user's Retry on the sync banner: polls now, also during a backoff or after
    /// `NotAllowedIp`. Bad credentials wait for [`Self::credentials_changed`].
    pub fn retry(&self) {
        self.command(Command::Retry);
    }

    /// The provider's credentials were replaced: polls with them now (after the running poll,
    /// if any).
    pub fn credentials_changed(&self) {
        self.command(Command::CredentialsChanged);
    }

    /// While paused nothing is sent: new sends, Retry and Send again are refused and queued
    /// messages wait.
    pub fn pause_sending(&self, paused: bool) {
        self.shared.paused.store(paused, Ordering::SeqCst);
    }

    /// Stops polling and refuses further sends. A send already handed to the provider still
    /// records its outcome.
    pub fn shutdown(&self) {
        self.shared.closed.store(true, Ordering::SeqCst);
        self.command(Command::Shutdown);
    }

    /// After [`Self::shutdown`]: resolves once every send already handed to the provider has its
    /// answer stored. While a store write keeps failing the answer is retried, and this waits.
    pub async fn stopped(&self) {
        // A claim that passed the shutdown check holds the store lock until it is in flight.
        let _ = self.shared.with_store(|_, _| ()).await;
        let _ = self
            .shared
            .in_flight
            .subscribe()
            .wait_for(Vec::is_empty)
            .await;
    }

    fn command(&self, command: Command) {
        // After shutdown nobody receives: there is nothing left to drive.
        let _ = self.commands.send(command);
    }
}

enum Command {
    PollNow,
    Focused(bool),
    Retry,
    CredentialsChanged,
    Shutdown,
}

/// The SMS sync service; see the module docs.
///
/// To restart it on the same store, for example with new credentials: call
/// [`SyncHandle::shutdown`], await [`SyncHandle::stopped`], then start the new service. Started
/// earlier, the new service's startup recovery would turn a send still waiting for the
/// provider's answer into `unknown`.
pub struct SyncService;

impl SyncService {
    /// Starts the service on the current tokio runtime and polls at once. Sends interrupted by
    /// the end of a previous run (`sending`) become `unknown` before this service touches any
    /// other message.
    pub fn start(
        provider: Arc<dyn SmsProvider>,
        store: Arc<Mutex<PhoneStore>>,
        cfg: SyncConfig,
    ) -> (
        SyncHandle,
        watch::Receiver<SyncState>,
        mpsc::Receiver<SyncEvent>,
    ) {
        let (events_tx, events) = mpsc::channel(EVENT_BUFFER);
        let (state_tx, state) = watch::channel(SyncState::Polling);
        let (commands, commands_rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            provider,
            store,
            account: cfg.account,
            rules: cfg.rules,
            backfill_days: cfg.backfill_days.clamp(1, MAX_BACKFILL_DAYS),
            recovered: Once::new(),
            in_flight: watch::Sender::new(Vec::new()),
            paused: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            events: EventSink::new(events_tx),
            usage: Mutex::new(DailyUsage::Ok),
        });
        let owner = Owner {
            shared: Arc::clone(&shared),
            commands: commands_rx,
            state: state_tx,
            focused: cfg.focused,
            failures: 0,
            attention: None,
            next: None,
            last_done: Instant::now(),
            poll: None,
            repoll: false,
            flush: None,
        };
        tokio::spawn(owner.run());
        (SyncHandle { shared, commands }, state, events)
    }
}

type PollFuture = Pin<Box<dyn Future<Output = Result<Polled, PollError>> + Send>>;

/// The one task that polls.
struct Owner {
    shared: Arc<Shared>,
    commands: mpsc::UnboundedReceiver<Command>,
    state: watch::Sender<SyncState>,
    focused: bool,
    /// Failed polls in a row.
    failures: u32,
    attention: Option<Attention>,
    /// When the next poll starts; `None` while one runs or while waiting for the user.
    next: Option<Instant>,
    last_done: Instant,
    poll: Option<PollFuture>,
    /// Poll again once the running poll ends (credentials changed meanwhile).
    repoll: bool,
    flush: Option<JoinHandle<()>>,
}

impl Owner {
    async fn run(mut self) {
        self.begin(true);
        loop {
            let due = self.next;
            let running = &mut self.poll;
            tokio::select! {
                biased;
                command = self.commands.recv() => match command {
                    None | Some(Command::Shutdown) => break,
                    Some(Command::PollNow) => {
                        if self.healthy() {
                            self.begin(true);
                        }
                    }
                    Some(Command::Focused(focused)) => self.set_focused(focused),
                    Some(Command::Retry) => {
                        if self.poll.is_none() && self.attention != Some(Attention::BadCredentials) {
                            self.begin(true);
                        }
                    }
                    Some(Command::CredentialsChanged) => {
                        if self.poll.is_some() {
                            self.repoll = true;
                        } else {
                            self.begin(true);
                        }
                    }
                },
                result = async {
                    match running {
                        Some(poll) => poll.await,
                        None => pending().await,
                    }
                } => {
                    self.poll = None;
                    self.finish(result);
                }
                () = async {
                    match due {
                        Some(at) => sleep_until(at).await,
                        None => pending().await,
                    }
                } => {
                    // A lasting needs-attention condition keeps its one banner while re-checked.
                    let show = self.attention.is_none();
                    self.begin(show);
                }
            }
        }
    }

    /// No poll running, no backoff, nothing waiting for the user.
    fn healthy(&self) -> bool {
        self.poll.is_none() && self.failures == 0 && self.attention.is_none()
    }

    fn interval(&self) -> Duration {
        if self.focused {
            POLL_FOCUSED
        } else {
            POLL_BACKGROUND
        }
    }

    fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
        // A running poll, a backoff or an attention pause keep their own schedule.
        if self.healthy() {
            self.next = Some(self.last_done + self.interval());
        }
    }

    fn begin(&mut self, show: bool) {
        if show {
            self.publish(SyncState::Polling);
        }
        self.next = None;
        self.poll = Some(Box::pin(poll_once(Arc::clone(&self.shared))));
    }

    fn finish(&mut self, result: Result<Polled, PollError>) {
        let now = Instant::now();
        self.last_done = now;
        match result {
            Ok(polled) => {
                self.failures = 0;
                self.attention = None;
                self.publish(SyncState::Idle);
                self.next = Some(now + self.interval());
                if polled.queued {
                    self.flush();
                }
            }
            Err(PollError::Provider(ProviderError::NotAllowedIp { seen_ip })) => self.pause(
                Attention::NotAllowedIp { seen_ip },
                Some(now + ALLOWLIST_RECHECK),
            ),
            Err(PollError::Provider(ProviderError::BadCredentials)) => {
                self.pause(Attention::BadCredentials, None);
            }
            Err(e) => {
                self.failures += 1;
                self.attention = None;
                let wait = doubling(self.interval() * 2, BACKOFF_MAX, self.failures);
                log::warn!(
                    "phone sync: poll failed ({e}); next try in {} s",
                    wait.as_secs()
                );
                self.publish(SyncState::Backoff { until: now + wait });
                self.next = Some(now + wait);
            }
        }
        if std::mem::take(&mut self.repoll) {
            self.begin(true);
        }
    }

    fn pause(&mut self, attention: Attention, recheck: Option<Instant>) {
        self.failures = 0;
        self.publish(SyncState::NeedsAttention(attention.clone()));
        self.attention = Some(attention);
        self.next = recheck;
    }

    /// Notifies watchers only when the state really changes.
    fn publish(&self, state: SyncState) {
        self.state.send_if_modified(|current| {
            if *current == state {
                false
            } else {
                *current = state;
                true
            }
        });
    }

    /// "Will send when online": queued messages go out after a successful poll.
    fn flush(&mut self) {
        if self.flush.as_ref().is_some_and(|f| !f.is_finished()) {
            return;
        }
        self.flush = Some(tokio::spawn(send::flush_queued(Arc::clone(&self.shared))));
    }
}

struct Polled {
    /// Messages wait in `queued`.
    queued: bool,
}

#[derive(Debug)]
enum PollError {
    Provider(ProviderError),
    Store(phone_store::Error),
    /// The runtime is shutting down.
    Stopped,
}

impl fmt::Display for PollError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Provider(e) => e.fmt(f),
            Self::Store(e) => e.fmt(f),
            Self::Stopped => f.write_str("the runtime is shutting down"),
        }
    }
}

impl From<ProviderError> for PollError {
    fn from(e: ProviderError) -> Self {
        Self::Provider(e)
    }
}

impl From<phone_store::Error> for PollError {
    fn from(e: phone_store::Error) -> Self {
        Self::Store(e)
    }
}

async fn poll_once(shared: Arc<Shared>) -> Result<Polled, PollError> {
    let last_seen = shared
        .with_store(|shared, store| store.last_seen(&shared.account))
        .await
        .ok_or(PollError::Stopped)??;
    let now = Utc::now();
    let query = FetchQuery {
        from: window_start(last_seen, now, shared.backfill_days),
        to: now,
        did: None,
    };
    let batch = shared.provider.fetch_sms(query).await?;
    let queued = shared
        .with_store(move |shared, store| store_batch(shared, store, &batch, now))
        .await
        .ok_or(PollError::Stopped)??;
    Ok(Polled { queued })
}

/// Start of a poll window: [`OVERLAP`] before `last_seen`, or `backfill_days` back on the
/// first sync, but never more than [`MAX_RANGE_DAYS`] UTC days back with today included.
fn window_start(
    last_seen: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    backfill_days: u16,
) -> DateTime<Utc> {
    let from = match last_seen {
        Some(seen) => seen.min(now) - OVERLAP,
        None => now - TimeDelta::days(backfill_days.into()),
    };
    let oldest = (now.date_naive() - Days::new(MAX_RANGE_DAYS - 1))
        .and_time(NaiveTime::MIN)
        .and_utc();
    from.max(oldest)
}

/// The store side of a poll, under one store lock: unconfirmed sends are reconciled first (so
/// their polled copies are duplicates below), the rest is stored except copies of sends still
/// waiting for the provider's answer, then `last_seen` moves to the end of the window. Returns
/// whether messages wait in `queued`.
fn store_batch(
    shared: &Shared,
    store: &PhoneStore,
    batch: &[ProviderSms],
    to: DateTime<Utc>,
) -> phone_store::Result<bool> {
    // Sends enter and leave the in-flight list only with the store locked, as it is here.
    let (waiting, ready): (Vec<&ProviderSms>, Vec<&ProviderSms>) = {
        let in_flight = shared.in_flight.borrow();
        batch
            .iter()
            .partition(|sms| send::is_in_flight_copy(&in_flight, sms))
    };
    let mut events: Vec<SyncEvent> = send::reconcile_unknown(store, &ready)?
        .into_iter()
        .map(SyncEvent::MessageChanged)
        .collect();
    let mut received: Vec<(&ProviderSms, u32)> = Vec::new();
    let mut copies: Vec<&ProviderSms> = Vec::new();
    for sms in ready {
        if store.upsert_provider_for(&shared.account, sms)? == Upsert::Duplicate {
            continue;
        }
        match sms.direction {
            Direction::Incoming => {
                match received
                    .iter_mut()
                    .find(|(first, _)| same_conversation(first, sms))
                {
                    Some((_, count)) => *count += 1,
                    None => received.push((sms, 1)),
                }
            }
            Direction::Outgoing => copies.push(sms),
        }
    }
    if !received.is_empty() || !copies.is_empty() {
        events.extend(change_events(store, &shared.account, &received, &copies)?);
    }
    // A copy left to its send comes back next time: the next window starts before it.
    let last_seen = waiting
        .iter()
        .map(|sms| sms.at + OVERLAP)
        .fold(to, std::cmp::min);
    // The rows are stored: tell about them even if a write below fails.
    for event in events {
        shared.emit(event);
    }
    shared.note_usage(store);
    store.set_last_seen(&shared.account, last_seen)?;
    Ok(!store.queued()?.is_empty())
}

fn same_conversation(a: &ProviderSms, b: &ProviderSms) -> bool {
    a.own.as_e164() == b.own.as_e164() && a.peer.key() == b.peer.key()
}

/// `Received` per conversation with new incoming messages, and `MessageChanged` for each new
/// outgoing row (sent elsewhere, such as the provider's portal).
fn change_events(
    store: &PhoneStore,
    account: &str,
    received: &[(&ProviderSms, u32)],
    copies: &[&ProviderSms],
) -> phone_store::Result<Vec<SyncEvent>> {
    let conversations = store.list_conversations(account)?;
    let conv_of = |sms: &ProviderSms| {
        conversations
            .iter()
            .find(|c| c.own.as_e164() == sms.own.as_e164() && c.peer.key() == sms.peer.key())
            .map(|c| c.id)
    };
    let mut events: Vec<SyncEvent> = received
        .iter()
        .filter_map(|&(sms, count)| {
            Some(SyncEvent::Received {
                conv: conv_of(sms)?,
                count,
            })
        })
        .collect();
    let mut convs: Vec<ConversationId> = copies.iter().filter_map(|sms| conv_of(sms)).collect();
    convs.sort_by_key(|c| c.0);
    convs.dedup();
    for conv in convs {
        events.extend(
            store
                .list_messages(conv)?
                .into_iter()
                .filter(|m| {
                    copies
                        .iter()
                        .any(|sms| m.provider_id.as_deref() == Some(sms.provider_id.as_str()))
                })
                .map(|m| SyncEvent::MessageChanged(m.id)),
        );
    }
    Ok(events)
}

/// Event delivery that never holds the service back (Ruling S29), after phone-sip's
/// `EventSink`: events go into an unbounded queue that a forwarding task drains into the
/// consumer's bounded channel. When the consumer stops reading, the forwarder merges its
/// backlog instead of dropping events, so it grows only per distinct item: one
/// `MessageChanged` per message, one `Received` per conversation (counts added up) and the
/// newest `DailyUsage`.
struct EventSink {
    tx: mpsc::UnboundedSender<SyncEvent>,
}

impl EventSink {
    fn new(out: mpsc::Sender<SyncEvent>) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(forward(rx, out));
        Self { tx }
    }

    fn send(&self, event: SyncEvent) {
        // The forwarder ends only once the consumer is gone, and then nobody wants the event.
        let _ = self.tx.send(event);
    }
}

async fn forward(mut events: mpsc::UnboundedReceiver<SyncEvent>, out: mpsc::Sender<SyncEvent>) {
    let mut backlog = Backlog::default();
    loop {
        tokio::select! {
            biased;
            event = events.recv() => match event {
                Some(event) => backlog.push(event),
                None => break,
            },
            permit = out.reserve(), if !backlog.is_empty() => {
                let Ok(permit) = permit else { return };
                if let Some(event) = backlog.pop() {
                    permit.send(event);
                }
            }
        }
    }
    // The service is gone: hand over what is left.
    while let Some(event) = backlog.pop() {
        if out.send(event).await.is_err() {
            return;
        }
    }
}

/// Events the consumer has not taken yet, merged per item, in order of first arrival.
#[derive(Default)]
struct Backlog {
    order: VecDeque<Pending>,
    received: HashMap<ConversationId, u32>,
    changed: HashSet<MessageId>,
    usage: Option<DailyUsage>,
}

enum Pending {
    Received(ConversationId),
    Changed(MessageId),
    Usage,
}

impl Backlog {
    fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    fn push(&mut self, event: SyncEvent) {
        match event {
            SyncEvent::Received { conv, count } => match self.received.entry(conv) {
                Entry::Occupied(mut pending) => {
                    let total = pending.get_mut();
                    *total = total.saturating_add(count);
                }
                Entry::Vacant(slot) => {
                    slot.insert(count);
                    self.order.push_back(Pending::Received(conv));
                }
            },
            SyncEvent::MessageChanged(id) => {
                if self.changed.insert(id) {
                    self.order.push_back(Pending::Changed(id));
                }
            }
            SyncEvent::DailyUsage(level) => {
                if self.usage.replace(level).is_none() {
                    self.order.push_back(Pending::Usage);
                }
            }
        }
    }

    fn pop(&mut self) -> Option<SyncEvent> {
        Some(match self.order.pop_front()? {
            Pending::Received(conv) => SyncEvent::Received {
                conv,
                count: self.received.remove(&conv)?,
            },
            Pending::Changed(id) => {
                self.changed.remove(&id);
                SyncEvent::MessageChanged(id)
            }
            Pending::Usage => SyncEvent::DailyUsage(self.usage.take()?),
        })
    }
}
