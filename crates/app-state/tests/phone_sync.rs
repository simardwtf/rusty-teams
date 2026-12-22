//! SMS sync service: polling cadence, backoff, attention states, dedup, reconciliation and the
//! send state machine, against an in-process scripted provider on paused tokio time.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use chrono::{DateTime, NaiveTime, SecondsFormat, SubsecRound, TimeDelta, Utc};
use phone_core::{
    AccessReport, CountryCode, DailyUsage, Direction, FetchQuery, OutgoingSms, PhoneNumber,
    ProviderError, ProviderFuture, ProviderNumber, ProviderSms, SendOutcome, SmsPeer, SmsProvider,
    SmsRules, SmsTextError,
};
use phone_store::{
    ConversationId, DEFAULT_ACCOUNT, MessageId, MessageRow, MessageStatus, PhoneStore,
};
use state::phone::send::SendError;
use state::phone::sync::{Attention, SyncConfig, SyncEvent, SyncHandle, SyncService, SyncState};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

fn num(s: &str) -> PhoneNumber {
    PhoneNumber::parse(s, CountryCode::NANP).unwrap()
}

fn own() -> PhoneNumber {
    num("+1 438 555 0101")
}

fn peer() -> PhoneNumber {
    num("+1 438 555 0102")
}

fn polled(id: &str, direction: Direction, body: &str, at: DateTime<Utc>) -> ProviderSms {
    ProviderSms {
        provider_id: id.into(),
        direction,
        own: own(),
        peer: SmsPeer::Number(peer()),
        body: body.into(),
        at,
    }
}

fn sent_copy(id: &str, body: &str, at: DateTime<Utc>) -> ProviderSms {
    polled(id, Direction::Outgoing, body, at)
}

fn incoming(id: &str, body: &str, at: DateTime<Utc>) -> ProviderSms {
    polled(id, Direction::Incoming, body, at)
}

type Reply<T> = Result<T, ProviderError>;

struct Step<T> {
    gate: Option<oneshot::Receiver<()>>,
    reply: Reply<T>,
}

#[derive(Debug, Clone)]
enum Call {
    Fetch(FetchQuery, Instant),
    Send(OutgoingSms),
}

/// Scripted provider: replies are taken in order (a gated reply waits for its release);
/// with the script empty a fetch finds nothing and a send succeeds with a fresh id.
struct Stub {
    fetches: Mutex<VecDeque<Step<Vec<ProviderSms>>>>,
    sends: Mutex<VecDeque<Step<SendOutcome>>>,
    log: watch::Sender<Vec<Call>>,
    next_id: AtomicU32,
}

impl Stub {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            fetches: Mutex::default(),
            sends: Mutex::default(),
            log: watch::Sender::new(Vec::new()),
            next_id: AtomicU32::new(1),
        })
    }

    fn on_fetch(&self, reply: Reply<Vec<ProviderSms>>) {
        self.fetches
            .lock()
            .unwrap()
            .push_back(Step { gate: None, reply });
    }

    fn on_fetch_held(&self, reply: Reply<Vec<ProviderSms>>) -> oneshot::Sender<()> {
        let (release, gate) = oneshot::channel();
        self.fetches.lock().unwrap().push_back(Step {
            gate: Some(gate),
            reply,
        });
        release
    }

    fn on_send(&self, reply: Reply<SendOutcome>) {
        self.sends
            .lock()
            .unwrap()
            .push_back(Step { gate: None, reply });
    }

    fn on_send_held(&self, reply: Reply<SendOutcome>) -> oneshot::Sender<()> {
        let (release, gate) = oneshot::channel();
        self.sends.lock().unwrap().push_back(Step {
            gate: Some(gate),
            reply,
        });
        release
    }

    fn queries(&self) -> Vec<FetchQuery> {
        self.log
            .borrow()
            .iter()
            .filter_map(|c| match c {
                Call::Fetch(q, _) => Some(q.clone()),
                Call::Send(_) => None,
            })
            .collect()
    }

    fn fetch_times(&self) -> Vec<Instant> {
        self.log
            .borrow()
            .iter()
            .filter_map(|c| match c {
                Call::Fetch(_, at) => Some(*at),
                Call::Send(_) => None,
            })
            .collect()
    }

    fn sent(&self) -> Vec<OutgoingSms> {
        self.log
            .borrow()
            .iter()
            .filter_map(|c| match c {
                Call::Send(s) => Some(s.clone()),
                Call::Fetch(..) => None,
            })
            .collect()
    }

    fn sent_bodies(&self) -> Vec<String> {
        self.sent().into_iter().map(|s| s.body).collect()
    }

    async fn wait_fetches(&self, n: usize) {
        self.log
            .subscribe()
            .wait_for(|l| l.iter().filter(|c| matches!(c, Call::Fetch(..))).count() >= n)
            .await
            .unwrap();
    }

    async fn wait_sends(&self, n: usize) {
        self.log
            .subscribe()
            .wait_for(|l| l.iter().filter(|c| matches!(c, Call::Send(_))).count() >= n)
            .await
            .unwrap();
    }
}

async fn next_reply<T>(script: &Mutex<VecDeque<Step<T>>>) -> Option<Reply<T>> {
    let step = script.lock().unwrap().pop_front()?;
    if let Some(gate) = step.gate {
        let _ = gate.await;
    }
    Some(step.reply)
}

impl SmsProvider for Stub {
    fn check_access(&self) -> ProviderFuture<'_, AccessReport> {
        Box::pin(async { Ok(AccessReport { seen_ip: None }) })
    }

    fn list_numbers(&self) -> ProviderFuture<'_, Vec<ProviderNumber>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn send_sms<'a>(&'a self, sms: &'a OutgoingSms) -> ProviderFuture<'a, SendOutcome> {
        Box::pin(async move {
            self.log.send_modify(|l| l.push(Call::Send(sms.clone())));
            match next_reply(&self.sends).await {
                Some(reply) => reply,
                None => Ok(SendOutcome::Sent {
                    provider_id: format!("auto-{}", self.next_id.fetch_add(1, Ordering::SeqCst)),
                }),
            }
        })
    }

    fn fetch_sms(&self, query: FetchQuery) -> ProviderFuture<'_, Vec<ProviderSms>> {
        Box::pin(async move {
            self.log
                .send_modify(|l| l.push(Call::Fetch(query, Instant::now())));
            next_reply(&self.fetches).await.unwrap_or(Ok(Vec::new()))
        })
    }
}

struct Fixture {
    store: Arc<Mutex<PhoneStore>>,
    conv: ConversationId,
    sync: SyncHandle,
    state: watch::Receiver<SyncState>,
    events: mpsc::Receiver<SyncEvent>,
    seen: Vec<SyncEvent>,
}

fn new_store() -> (Arc<Mutex<PhoneStore>>, ConversationId) {
    let store = PhoneStore::open_in_memory().unwrap();
    let conv = store
        .ensure_conversation(DEFAULT_ACCOUNT, &own(), &peer())
        .unwrap();
    (Arc::new(Mutex::new(store)), conv)
}

fn background() -> SyncConfig {
    SyncConfig {
        focused: false,
        ..SyncConfig::default()
    }
}

fn focused() -> SyncConfig {
    SyncConfig {
        focused: true,
        ..SyncConfig::default()
    }
}

/// Lets every task run until only timers are left (time is paused; blocking store work holds
/// the clock).
async fn settle() {
    tokio::time::sleep(Duration::from_millis(1)).await;
}

fn gaps(at: &[Instant]) -> Vec<u64> {
    at.windows(2).map(|w| (w[1] - w[0]).as_secs()).collect()
}

fn stamp(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

impl Fixture {
    async fn start(stub: &Arc<Stub>, cfg: SyncConfig) -> Self {
        let (store, conv) = new_store();
        Self::start_on(stub, store, conv, cfg).await
    }

    /// Starts the service and returns once its first poll reached the provider.
    async fn start_on(
        stub: &Arc<Stub>,
        store: Arc<Mutex<PhoneStore>>,
        conv: ConversationId,
        cfg: SyncConfig,
    ) -> Self {
        let provider: Arc<dyn SmsProvider> = stub.clone();
        let (sync, state, events) = SyncService::start(provider, store.clone(), cfg);
        stub.wait_fetches(1).await;
        settle().await;
        Self {
            store,
            conv,
            sync,
            state,
            events,
            seen: Vec::new(),
        }
    }

    fn store(&self) -> MutexGuard<'_, PhoneStore> {
        self.store.lock().unwrap()
    }

    fn row(&self, id: MessageId) -> MessageRow {
        self.store().message(id).unwrap().unwrap()
    }

    fn rows(&self) -> Vec<MessageRow> {
        self.store().list_messages(self.conv).unwrap()
    }

    fn bodies(&self) -> Vec<String> {
        self.rows().into_iter().map(|m| m.body).collect()
    }

    /// Takes events until message `id` has `status`.
    async fn wait_status(&mut self, id: MessageId, status: MessageStatus) {
        while self.row(id).status != status {
            let event = tokio::time::timeout(Duration::from_secs(3600), self.events.recv())
                .await
                .unwrap_or_else(|_| panic!("message {id:?} never became {status:?}"))
                .expect("sync service stopped");
            self.seen.push(event);
        }
    }

    /// Every event emitted so far, in order (reads until nothing more arrives).
    async fn drain(&mut self) -> Vec<SyncEvent> {
        loop {
            settle().await;
            let before = self.seen.len();
            while let Ok(event) = self.events.try_recv() {
                self.seen.push(event);
            }
            if self.seen.len() == before {
                return std::mem::take(&mut self.seen);
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn one_send_call_per_message() {
    let stub = Stub::new();
    let release = stub.on_send_held(Ok(SendOutcome::Sent {
        provider_id: "p-1".into(),
    }));
    let mut f = Fixture::start(&stub, background()).await;
    let id = f.sync.send(f.conv, "hello").await.unwrap();
    stub.wait_sends(1).await;
    for _ in 0..3 {
        f.sync.poll_now();
        settle().await;
    }
    assert_eq!(
        f.sync.retry_send(id).await,
        Err(SendError::WrongState(MessageStatus::Sending))
    );
    assert_eq!(
        f.sync.send_again(id, true).await,
        Err(SendError::WrongState(MessageStatus::Sending))
    );
    release.send(()).unwrap();
    f.wait_status(id, MessageStatus::Sent).await;
    assert_eq!(
        f.sync.retry_send(id).await,
        Err(SendError::WrongState(MessageStatus::Sent))
    );
    settle().await;
    assert_eq!(
        stub.sent(),
        [OutgoingSms {
            own: own(),
            peer: peer(),
            body: "hello".into()
        }]
    );
    assert_eq!(f.row(id).provider_id.as_deref(), Some("p-1"));
}

#[tokio::test(start_paused = true)]
async fn timeout_after_request_left_becomes_unknown_and_is_never_resent() {
    let stub = Stub::new();
    stub.on_send(Ok(SendOutcome::Unknown));
    let mut f = Fixture::start(&stub, background()).await;
    let id = f.sync.send(f.conv, "are you there?").await.unwrap();
    f.wait_status(id, MessageStatus::Unknown).await;
    tokio::time::sleep(Duration::from_secs(3600)).await;
    for _ in 0..5 {
        f.sync.poll_now();
        f.sync.retry();
        settle().await;
    }
    assert_eq!(
        f.sync.retry_send(id).await,
        Err(SendError::WrongState(MessageStatus::Unknown))
    );
    assert!(stub.fetch_times().len() >= 30, "it kept polling");
    assert_eq!(stub.sent().len(), 1);
    assert_eq!(f.row(id).status, MessageStatus::Unknown);
}

#[tokio::test(start_paused = true)]
async fn unknown_is_reconciled_by_matching_sent_sms() {
    let stub = Stub::new();
    stub.on_send(Ok(SendOutcome::Unknown));
    stub.on_send(Ok(SendOutcome::Unknown));
    let mut f = Fixture::start(&stub, background()).await;
    let a = f.sync.send(f.conv, "first").await.unwrap();
    f.wait_status(a, MessageStatus::Unknown).await;
    let b = f.sync.send(f.conv, "second").await.unwrap();
    f.wait_status(b, MessageStatus::Unknown).await;
    // Both ends of the window are included.
    stub.on_fetch(Ok(vec![
        sent_copy("p-a", "first", f.row(a).created_at - TimeDelta::minutes(2)),
        sent_copy(
            "p-b",
            "second",
            f.row(b).created_at + TimeDelta::minutes(10),
        ),
    ]));
    f.sync.poll_now();
    f.wait_status(a, MessageStatus::Sent).await;
    f.wait_status(b, MessageStatus::Sent).await;
    assert_eq!(f.row(a).provider_id.as_deref(), Some("p-a"));
    assert_eq!(f.row(b).provider_id.as_deref(), Some("p-b"));
    assert_eq!(
        f.bodies(),
        ["first", "second"],
        "the copies are not stored again"
    );
    assert!(f.drain().await.contains(&SyncEvent::MessageChanged(a)));
    assert_eq!(stub.sent().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn reconcile_ignores_decoys() {
    let stub = Stub::new();
    stub.on_send(Ok(SendOutcome::Unknown));
    let mut f = Fixture::start(&stub, background()).await;
    let id = f.sync.send(f.conv, "hello").await.unwrap();
    f.wait_status(id, MessageStatus::Unknown).await;
    let row = f.row(id);
    let (created, claimed) = (row.created_at, row.sent_at.unwrap());
    let soon = created + TimeDelta::minutes(1);
    // An exact copy whose provider id another row already holds cannot confirm this one.
    f.store()
        .upsert_provider(&incoming("p-taken", "earlier", soon))
        .unwrap();
    stub.on_fetch(Ok(vec![
        sent_copy("d-body", "hello!", soon),
        sent_copy("d-case", "Hello", soon),
        ProviderSms {
            peer: SmsPeer::Number(num("+1 438 555 0103")),
            ..sent_copy("d-peer", "hello", soon)
        },
        ProviderSms {
            own: num("+1 438 555 0104"),
            ..sent_copy("d-own", "hello", soon)
        },
        incoming("d-incoming", "hello", soon),
        sent_copy(
            "d-early",
            "hello",
            created - TimeDelta::minutes(2) - TimeDelta::seconds(1),
        ),
        sent_copy(
            "d-late",
            "hello",
            claimed + TimeDelta::minutes(10) + TimeDelta::seconds(1),
        ),
        sent_copy("p-taken", "hello", soon),
    ]));
    f.sync.poll_now();
    stub.wait_fetches(2).await;
    settle().await;
    let row = f.row(id);
    assert_eq!(
        (row.status, row.provider_id),
        (MessageStatus::Unknown, None)
    );
    let stored = |pid: &str| {
        let convs = f.store().list_conversations(DEFAULT_ACCOUNT).unwrap();
        convs
            .iter()
            .flat_map(|c| f.store().list_messages(c.id).unwrap())
            .filter(|m| m.provider_id.as_deref() == Some(pid))
            .count()
    };
    for decoy in [
        "d-body",
        "d-case",
        "d-peer",
        "d-own",
        "d-incoming",
        "d-early",
        "d-late",
        "p-taken",
    ] {
        assert_eq!(stored(decoy), 1, "{decoy} is kept as its own message");
    }
}

#[tokio::test(start_paused = true)]
async fn two_identical_unknowns_take_two_distinct_provider_ids() {
    let stub = Stub::new();
    stub.on_send(Ok(SendOutcome::Unknown));
    stub.on_send(Ok(SendOutcome::Unknown));
    let mut f = Fixture::start(&stub, background()).await;
    let a = f.sync.send(f.conv, "same").await.unwrap();
    f.wait_status(a, MessageStatus::Unknown).await;
    let b = f.sync.send(f.conv, "same").await.unwrap();
    f.wait_status(b, MessageStatus::Unknown).await;
    let t = f.row(a).created_at;
    // One copy so far: it confirms only the older row.
    stub.on_fetch(Ok(vec![sent_copy(
        "p-1",
        "same",
        t + TimeDelta::minutes(1),
    )]));
    f.sync.poll_now();
    f.wait_status(a, MessageStatus::Sent).await;
    assert_eq!(f.row(b).status, MessageStatus::Unknown);
    stub.on_fetch(Ok(vec![
        sent_copy("p-1", "same", t + TimeDelta::minutes(1)),
        sent_copy("p-2", "same", t + TimeDelta::minutes(2)),
    ]));
    f.sync.poll_now();
    f.wait_status(b, MessageStatus::Sent).await;
    assert_eq!(f.row(a).provider_id.as_deref(), Some("p-1"));
    assert_eq!(f.row(b).provider_id.as_deref(), Some("p-2"));
    assert_eq!(f.rows().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn two_identical_unknowns_in_one_batch_take_two_distinct_provider_ids() {
    let stub = Stub::new();
    stub.on_send(Ok(SendOutcome::Unknown));
    stub.on_send(Ok(SendOutcome::Unknown));
    let mut f = Fixture::start(&stub, background()).await;
    let a = f.sync.send(f.conv, "same").await.unwrap();
    f.wait_status(a, MessageStatus::Unknown).await;
    let b = f.sync.send(f.conv, "same").await.unwrap();
    f.wait_status(b, MessageStatus::Unknown).await;
    let t = f.row(a).created_at;
    stub.on_fetch(Ok(vec![
        sent_copy("p-2", "same", t + TimeDelta::minutes(2)),
        sent_copy("p-1", "same", t + TimeDelta::minutes(1)),
    ]));
    f.sync.poll_now();
    f.wait_status(a, MessageStatus::Sent).await;
    f.wait_status(b, MessageStatus::Sent).await;
    let mut ids = [f.row(a).provider_id.unwrap(), f.row(b).provider_id.unwrap()];
    ids.sort();
    assert_eq!(ids, ["p-1", "p-2"]);
    assert_eq!(f.rows().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn retried_unknown_is_reconciled_near_its_latest_claim() {
    let stub = Stub::new();
    stub.on_send(Ok(SendOutcome::Rejected {
        reason: "busy".into(),
    }));
    stub.on_send(Ok(SendOutcome::Unknown));
    let mut f = Fixture::start(&stub, background()).await;
    let id = f.sync.send(f.conv, "later").await.unwrap();
    f.wait_status(id, MessageStatus::Rejected).await;
    let day_ago = stamp(Utc::now() - TimeDelta::days(1));
    f.store()
        .with_connection(|c| {
            c.execute(
                "UPDATE phone_messages SET created_at = ?1 WHERE id = ?2",
                (day_ago.as_str(), id.0),
            )
        })
        .unwrap();
    f.sync.retry_send(id).await.unwrap();
    f.wait_status(id, MessageStatus::Unknown).await;
    let claimed = f.row(id).sent_at.unwrap();
    stub.on_fetch(Ok(vec![sent_copy(
        "p-late",
        "later",
        claimed + TimeDelta::minutes(1),
    )]));
    f.sync.poll_now();
    f.wait_status(id, MessageStatus::Sent).await;
    assert_eq!(f.row(id).provider_id.as_deref(), Some("p-late"));
    assert_eq!(f.rows().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn rejected_shows_reason_and_retry_sends_once_more() {
    let stub = Stub::new();
    stub.on_send(Ok(SendOutcome::Rejected {
        reason: "invalid destination".into(),
    }));
    stub.on_send(Ok(SendOutcome::Sent {
        provider_id: "p-2".into(),
    }));
    let mut f = Fixture::start(&stub, background()).await;
    let id = f.sync.send(f.conv, "see you").await.unwrap();
    f.wait_status(id, MessageStatus::Rejected).await;
    assert_eq!(
        f.row(id).reject_reason.as_deref(),
        Some("invalid destination")
    );
    // A double click on Retry claims once.
    let (first, second) = tokio::join!(f.sync.retry_send(id), f.sync.retry_send(id));
    let refused = if first.is_ok() { second } else { first };
    assert!(
        matches!(
            refused,
            Err(SendError::WrongState(
                MessageStatus::Sending | MessageStatus::Sent
            ))
        ),
        "{refused:?}"
    );
    f.wait_status(id, MessageStatus::Sent).await;
    let row = f.row(id);
    assert_eq!(row.provider_id.as_deref(), Some("p-2"));
    assert_eq!(row.reject_reason, None);
    settle().await;
    assert_eq!(stub.sent_bodies(), ["see you", "see you"]);
}

#[tokio::test(start_paused = true)]
async fn crash_while_sending_restarts_as_unknown() {
    let stub = Stub::new();
    let (store, conv) = new_store();
    let id = {
        let s = store.lock().unwrap();
        let id = s.insert_outgoing(conv, "mid-send").unwrap();
        assert!(s.claim_for_send(id).unwrap());
        id
    }; // the previous run died here, the request may have left
    let mut f = Fixture::start_on(&stub, store, conv, background()).await;
    assert_eq!(f.row(id).status, MessageStatus::Unknown);
    tokio::time::sleep(Duration::from_secs(3600)).await;
    f.sync.retry();
    f.sync.poll_now();
    settle().await;
    assert_eq!(stub.sent().len(), 0);
    assert_eq!(f.row(id).status, MessageStatus::Unknown);
    let created = f.row(id).created_at;
    stub.on_fetch(Ok(vec![sent_copy(
        "p-crash",
        "mid-send",
        created + TimeDelta::seconds(30),
    )]));
    f.sync.poll_now();
    f.wait_status(id, MessageStatus::Sent).await;
    assert_eq!(f.row(id).provider_id.as_deref(), Some("p-crash"));
    assert_eq!(stub.sent().len(), 0);
}

#[tokio::test(start_paused = true)]
async fn daily_limit_refuses_and_warns_at_80_percent() {
    let stub = Stub::new();
    let (store, conv) = new_store();
    {
        // A full day's worth, 25 h ago: outside the rolling window.
        let s = store.lock().unwrap();
        for i in 0..5 {
            let id = s.insert_outgoing(conv, &format!("old {i}")).unwrap();
            assert!(s.claim_for_send(id).unwrap());
            assert!(s.mark_sent(id, &format!("old-{i}")).unwrap());
        }
        let then = stamp(Utc::now() - TimeDelta::hours(25));
        s.with_connection(|c| {
            c.execute(
                "UPDATE phone_messages SET sent_at = ?1, created_at = ?1",
                [then.as_str()],
            )
        })
        .unwrap();
    }
    stub.on_send(Ok(SendOutcome::Sent {
        provider_id: "p-1".into(),
    }));
    stub.on_send(Ok(SendOutcome::Unknown));
    stub.on_send(Ok(SendOutcome::Rejected {
        reason: "no route".into(),
    }));
    let cfg = SyncConfig {
        rules: SmsRules {
            daily_limit: 5,
            ..SmsRules::default()
        },
        ..background()
    };
    let mut f = Fixture::start_on(&stub, store, conv, cfg).await;
    // Counted: sending, sent and unknown; a rejected message is not.
    let outcomes = [
        MessageStatus::Sent,
        MessageStatus::Unknown,
        MessageStatus::Rejected,
        MessageStatus::Sent,
        MessageStatus::Sent,
        MessageStatus::Sent,
    ];
    for (i, status) in outcomes.into_iter().enumerate() {
        let id = f.sync.send(f.conv, format!("m{i}")).await.unwrap();
        f.wait_status(id, status).await;
    }
    let stored = f.rows().len();
    assert_eq!(
        f.sync.send(f.conv, "one too many").await,
        Err(SendError::DailyLimit)
    );
    assert_eq!(f.rows().len(), stored, "a refused message is not stored");
    assert_eq!(stub.sent().len(), 6);
    let usage: Vec<DailyUsage> = f
        .drain()
        .await
        .into_iter()
        .filter_map(|e| match e {
            SyncEvent::DailyUsage(u) => Some(u),
            _ => None,
        })
        .collect();
    assert_eq!(usage, [DailyUsage::Warn, DailyUsage::Exhausted]);
}

#[tokio::test(start_paused = true)]
async fn pause_sending_refuses_new_sends() {
    let stub = Stub::new();
    stub.on_send(Ok(SendOutcome::Rejected {
        reason: "busy".into(),
    }));
    let mut f = Fixture::start(&stub, background()).await;
    let id = f.sync.send(f.conv, "first").await.unwrap();
    f.wait_status(id, MessageStatus::Rejected).await;
    f.sync.pause_sending(true);
    assert_eq!(f.sync.send(f.conv, "second").await, Err(SendError::Paused));
    assert_eq!(f.sync.retry_send(id).await, Err(SendError::Paused));
    assert_eq!(f.rows().len(), 1);
    f.sync.pause_sending(false);
    let second = f.sync.send(f.conv, "second").await.unwrap();
    f.wait_status(second, MessageStatus::Sent).await;
    assert_eq!(stub.sent_bodies(), ["first", "second"]);
}

#[tokio::test(start_paused = true)]
async fn invalid_text_and_non_number_peers_are_refused() {
    let stub = Stub::new();
    stub.on_fetch(Ok(vec![ProviderSms {
        peer: SmsPeer::other("BELLALERTS").unwrap(),
        ..incoming("p-alert", "your bill is ready", Utc::now())
    }]));
    let f = Fixture::start(&stub, background()).await;
    assert_eq!(
        f.sync.send(f.conv, "  ").await,
        Err(SendError::Text(SmsTextError::Empty))
    );
    assert_eq!(
        f.sync.send(f.conv, "x".repeat(161)).await,
        Err(SendError::Text(SmsTextError::TooLong {
            len: 161,
            max: 160
        }))
    );
    let alerts = f
        .store()
        .list_conversations(DEFAULT_ACCOUNT)
        .unwrap()
        .into_iter()
        .find(|c| c.peer == SmsPeer::Other("BELLALERTS".into()))
        .unwrap();
    assert_eq!(
        f.sync.send(alerts.id, "stop").await,
        Err(SendError::NotANumber)
    );
    assert_eq!(
        f.sync.send(ConversationId(999), "hi").await,
        Err(SendError::NotFound)
    );
    assert_eq!(f.rows().len(), 0);
    assert_eq!(f.store().list_messages(alerts.id).unwrap().len(), 1);
    assert!(stub.sent().is_empty());
}

#[tokio::test(start_paused = true)]
async fn send_again_needs_the_may_arrive_twice_confirmation() {
    let stub = Stub::new();
    stub.on_send(Ok(SendOutcome::Unknown));
    let mut f = Fixture::start(&stub, background()).await;
    let id = f.sync.send(f.conv, "running late").await.unwrap();
    f.wait_status(id, MessageStatus::Unknown).await;
    assert_eq!(
        f.sync.send_again(id, false).await,
        Err(SendError::NeedsConfirmation)
    );
    settle().await;
    assert_eq!(stub.sent().len(), 1);
    assert_eq!(f.row(id).status, MessageStatus::Unknown);
    f.sync.send_again(id, true).await.unwrap();
    f.wait_status(id, MessageStatus::Sent).await;
    assert_eq!(
        f.sync.send_again(id, true).await,
        Err(SendError::WrongState(MessageStatus::Sent))
    );
    assert_eq!(stub.sent_bodies(), ["running late", "running late"]);
}

#[tokio::test(start_paused = true)]
async fn not_sent_error_waits_for_the_next_successful_poll_and_unknown_is_never_flushed() {
    let stub = Stub::new();
    stub.on_send(Err(ProviderError::Unavailable)); // the request never left
    stub.on_send(Ok(SendOutcome::Unknown)); // it may have gone out
    let mut f = Fixture::start(&stub, background()).await;
    let a = f.sync.send(f.conv, "a").await.unwrap();
    f.wait_status(a, MessageStatus::Queued).await;
    let b = f.sync.send(f.conv, "b").await.unwrap();
    f.wait_status(b, MessageStatus::Unknown).await;
    // Paused: a successful poll sends nothing.
    f.sync.pause_sending(true);
    f.sync.poll_now();
    stub.wait_fetches(2).await;
    settle().await;
    assert_eq!(f.row(a).status, MessageStatus::Queued);
    f.sync.pause_sending(false);
    // Still offline: nothing is sent.
    stub.on_fetch(Err(ProviderError::Unavailable));
    f.sync.poll_now();
    stub.wait_fetches(3).await;
    settle().await;
    assert_eq!(stub.sent().len(), 2);
    // Online again: `a` goes out once, `b` stays unconfirmed.
    f.wait_status(a, MessageStatus::Sent).await;
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert_eq!(stub.sent_bodies(), ["a", "b", "a"]);
    assert_eq!(f.row(b).status, MessageStatus::Unknown);
}

#[tokio::test(start_paused = true)]
async fn poll_interval_30s_focused_120s_background() {
    let stub = Stub::new();
    let f = Fixture::start(&stub, focused()).await;
    stub.wait_fetches(2).await;
    f.sync.set_focused(false);
    stub.wait_fetches(3).await;
    tokio::time::sleep(Duration::from_secs(10)).await;
    f.sync.set_focused(true); // due 30 s after the last poll, 20 s from now
    stub.wait_fetches(4).await;
    f.sync.set_focused(false);
    tokio::time::sleep(Duration::from_secs(60)).await;
    f.sync.set_focused(true); // 30 s after the last poll already passed: poll at once
    stub.wait_fetches(5).await;
    assert_eq!(gaps(&stub.fetch_times()), [30, 120, 30, 60]);
}

#[tokio::test(start_paused = true)]
async fn backoff_doubles_to_15_min_on_unavailable_and_resets_on_success() {
    let stub = Stub::new();
    for e in [
        ProviderError::Unavailable,
        ProviderError::RateLimited,
        ProviderError::Malformed,
        ProviderError::Unavailable,
        ProviderError::Unavailable,
        ProviderError::Unavailable,
    ] {
        stub.on_fetch(Err(e));
    }
    let mut f = Fixture::start(&stub, focused()).await;
    let first = stub.fetch_times()[0];
    assert_eq!(
        *f.state.borrow_and_update(),
        SyncState::Backoff {
            until: first + Duration::from_secs(60)
        }
    );
    stub.wait_fetches(8).await;
    assert_eq!(gaps(&stub.fetch_times()), [60, 120, 240, 480, 900, 900, 30]);
    f.state.wait_for(|s| *s == SyncState::Idle).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn not_allowed_ip_pauses_with_seen_ip_and_resumes_on_retry_or_after_15_min() {
    let stub = Stub::new();
    let blocked = || {
        Err(ProviderError::NotAllowedIp {
            seen_ip: Some("192.0.2.10".into()),
        })
    };
    stub.on_fetch(blocked()); // first poll
    stub.on_fetch(blocked()); // the check 15 min later
    stub.on_fetch(Ok(Vec::new())); // Retry
    stub.on_fetch(blocked()); // the regular poll after that
    let mut f = Fixture::start(&stub, focused()).await;
    let attention = SyncState::NeedsAttention(Attention::NotAllowedIp {
        seen_ip: Some("192.0.2.10".into()),
    });
    assert_eq!(*f.state.borrow_and_update(), attention);
    f.sync.poll_now();
    tokio::time::sleep(Duration::from_secs(15 * 60 - 1)).await;
    assert_eq!(stub.fetch_times().len(), 1, "no polling meanwhile");
    stub.wait_fetches(2).await;
    settle().await;
    assert!(
        !f.state.has_changed().unwrap(),
        "a lasting condition keeps its one banner"
    );
    f.sync.retry();
    stub.wait_fetches(3).await;
    f.state.wait_for(|s| *s == SyncState::Idle).await.unwrap();
    stub.wait_fetches(4).await;
    f.state.wait_for(|s| *s == attention).await.unwrap();
    // The check 15 min later succeeds by itself.
    stub.wait_fetches(5).await;
    f.state.wait_for(|s| *s == SyncState::Idle).await.unwrap();
    assert_eq!(gaps(&stub.fetch_times()), [900, 0, 30, 900]);
}

#[tokio::test(start_paused = true)]
async fn bad_credentials_stops_until_credentials_changed() {
    let stub = Stub::new();
    stub.on_fetch(Err(ProviderError::BadCredentials));
    let mut f = Fixture::start(&stub, focused()).await;
    assert_eq!(
        *f.state.borrow_and_update(),
        SyncState::NeedsAttention(Attention::BadCredentials)
    );
    f.sync.poll_now();
    f.sync.retry();
    tokio::time::sleep(Duration::from_secs(2 * 3600)).await;
    assert_eq!(stub.fetch_times().len(), 1);
    assert!(!f.state.has_changed().unwrap());
    f.sync.credentials_changed();
    stub.wait_fetches(2).await;
    f.state.wait_for(|s| *s == SyncState::Idle).await.unwrap();
    stub.wait_fetches(3).await;
    assert_eq!(gaps(&stub.fetch_times())[1], 30);
}

#[tokio::test(start_paused = true)]
async fn window_is_last_seen_minus_1h_to_now_capped_at_92_days() {
    let stub = Stub::new();
    let (store, conv) = new_store();
    let seen = (Utc::now() - TimeDelta::hours(3)).trunc_subsecs(3); // the store keeps milliseconds
    store
        .lock()
        .unwrap()
        .set_last_seen(DEFAULT_ACCOUNT, seen)
        .unwrap();
    let before = Utc::now();
    let f = Fixture::start_on(&stub, store, conv, background()).await;
    let after = Utc::now();
    let q = stub.queries()[0].clone();
    assert_eq!(q.from, seen - TimeDelta::hours(1));
    assert!(before <= q.to && q.to <= after, "{q:?}");
    assert_eq!(q.did, None);
    // last_seen moves to the end of the window.
    assert_eq!(
        f.store().last_seen(DEFAULT_ACCOUNT).unwrap(),
        Some(q.to.trunc_subsecs(3))
    );
    // The next window overlaps the last one by an hour.
    f.sync.poll_now();
    stub.wait_fetches(2).await;
    settle().await;
    let q2 = stub.queries()[1].clone();
    assert_eq!(q2.from, q.to.trunc_subsecs(3) - TimeDelta::hours(1));
    // A failed poll leaves last_seen alone.
    stub.on_fetch(Err(ProviderError::Unavailable));
    f.sync.poll_now();
    stub.wait_fetches(3).await;
    settle().await;
    assert_eq!(
        f.store().last_seen(DEFAULT_ACCOUNT).unwrap(),
        Some(q2.to.trunc_subsecs(3))
    );
    // At most 92 UTC days, both ends included.
    f.store()
        .set_last_seen(DEFAULT_ACCOUNT, Utc::now() - TimeDelta::days(200))
        .unwrap();
    f.sync.retry();
    stub.wait_fetches(4).await;
    let q4 = stub.queries()[3].clone();
    assert_eq!(q4.from.time(), NaiveTime::MIN);
    assert_eq!((q4.to.date_naive() - q4.from.date_naive()).num_days(), 91);
}

#[tokio::test(start_paused = true)]
async fn first_sync_backfills_30_days() {
    let stub = Stub::new();
    let _f = Fixture::start(&stub, background()).await;
    let q = stub.queries()[0].clone();
    assert_eq!(q.to - q.from, TimeDelta::days(30));
    // The setting goes up to 90 days.
    let stub = Stub::new();
    let cfg = SyncConfig {
        backfill_days: 200,
        ..background()
    };
    let _g = Fixture::start(&stub, cfg).await;
    let q = stub.queries()[0].clone();
    assert_eq!(q.to - q.from, TimeDelta::days(90));
}

#[tokio::test(start_paused = true)]
async fn duplicate_sms_across_overlapping_polls_inserted_once() {
    let stub = Stub::new();
    let t = Utc::now() - TimeDelta::minutes(30);
    let code = ProviderSms {
        peer: SmsPeer::other("12345").unwrap(),
        ..incoming("p3", "code 123456", t)
    };
    stub.on_fetch(Ok(vec![incoming("p1", "one", t)]));
    stub.on_fetch(Ok(vec![
        incoming("p1", "one", t),
        incoming("p2", "two", t + TimeDelta::minutes(1)),
        code,
    ]));
    let mut f = Fixture::start(&stub, background()).await;
    f.sync.poll_now();
    stub.wait_fetches(2).await;
    let events = f.drain().await;
    assert_eq!(f.bodies(), ["one", "two"]);
    assert_eq!(f.store().conversation(f.conv).unwrap().unwrap().unread, 2);
    let code_conv = f
        .store()
        .list_conversations(DEFAULT_ACCOUNT)
        .unwrap()
        .into_iter()
        .find(|c| c.peer == SmsPeer::Other("12345".into()))
        .unwrap();
    assert_eq!(f.store().list_messages(code_conv.id).unwrap().len(), 1);
    let received: Vec<SyncEvent> = events
        .into_iter()
        .filter(|e| matches!(e, SyncEvent::Received { .. }))
        .collect();
    assert_eq!(
        received,
        [
            SyncEvent::Received {
                conv: f.conv,
                count: 1
            },
            SyncEvent::Received {
                conv: f.conv,
                count: 1
            },
            SyncEvent::Received {
                conv: code_conv.id,
                count: 1
            },
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn outgoing_sms_from_portal_is_inserted_as_sent() {
    let stub = Stub::new();
    stub.on_fetch(Ok(vec![sent_copy(
        "p9",
        "from the portal",
        Utc::now() - TimeDelta::minutes(5),
    )]));
    let mut f = Fixture::start(&stub, background()).await;
    let rows = f.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (
            rows[0].direction,
            rows[0].status,
            rows[0].provider_id.as_deref()
        ),
        (Direction::Outgoing, MessageStatus::Sent, Some("p9"))
    );
    assert_eq!(f.store().conversation(f.conv).unwrap().unwrap().unread, 0);
    assert_eq!(
        f.drain().await,
        [SyncEvent::MessageChanged(rows[0].id)],
        "no Received event: there is nothing to notify about"
    );
}

#[tokio::test(start_paused = true)]
async fn poll_now_while_polling_does_not_start_a_second_request() {
    let stub = Stub::new();
    let release = stub.on_fetch_held(Ok(Vec::new()));
    let mut f = Fixture::start(&stub, focused()).await;
    assert_eq!(*f.state.borrow(), SyncState::Polling);
    for _ in 0..5 {
        f.sync.poll_now();
        f.sync.retry();
        f.sync.set_focused(true);
        settle().await;
    }
    assert_eq!(stub.fetch_times().len(), 1);
    release.send(()).unwrap();
    f.state.wait_for(|s| *s == SyncState::Idle).await.unwrap();
    let done = Instant::now();
    settle().await;
    assert_eq!(stub.fetch_times().len(), 1, "covered by the running poll");
    stub.wait_fetches(2).await;
    assert_eq!(stub.fetch_times()[1] - done, Duration::from_secs(30));
}

#[tokio::test(start_paused = true)]
async fn send_while_polling_both_complete() {
    let stub = Stub::new();
    let t = Utc::now() - TimeDelta::minutes(1);
    let release = stub.on_fetch_held(Ok(vec![incoming("p1", "ping", t)]));
    let mut f = Fixture::start(&stub, background()).await;
    let id = f.sync.send(f.conv, "pong").await.unwrap();
    f.wait_status(id, MessageStatus::Sent).await;
    assert_eq!(
        *f.state.borrow(),
        SyncState::Polling,
        "the send did not wait"
    );
    release.send(()).unwrap();
    f.state.wait_for(|s| *s == SyncState::Idle).await.unwrap();
    assert_eq!(f.bodies(), ["ping", "pong"]);
    assert_eq!(stub.sent().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn poll_during_send_does_not_store_the_outgoing_copy_twice() {
    let stub = Stub::new();
    let release = stub.on_send_held(Ok(SendOutcome::Sent {
        provider_id: "p-out".into(),
    }));
    let mut f = Fixture::start(&stub, background()).await;
    let id = f.sync.send(f.conv, "on my way").await.unwrap();
    stub.wait_sends(1).await;
    let copy = sent_copy(
        "p-out",
        "on my way",
        f.row(id).created_at + TimeDelta::seconds(1),
    );
    stub.on_fetch(Ok(vec![copy.clone()]));
    f.sync.poll_now();
    stub.wait_fetches(2).await;
    settle().await;
    assert_eq!(f.rows().len(), 1, "the copy waits for the send's answer");
    release.send(()).unwrap();
    f.wait_status(id, MessageStatus::Sent).await;
    stub.on_fetch(Ok(vec![copy]));
    f.sync.poll_now();
    stub.wait_fetches(3).await;
    settle().await;
    let rows = f.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].provider_id.as_deref(), Some("p-out"));
}

#[tokio::test(start_paused = true)]
async fn shutdown_stops_polling_and_sending() {
    let stub = Stub::new();
    let f = Fixture::start(&stub, focused()).await;
    f.sync.shutdown();
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert_eq!(stub.fetch_times().len(), 1);
    assert_eq!(f.sync.send(f.conv, "hi").await, Err(SendError::Stopped));
    assert!(f.state.has_changed().is_err(), "the state channel closed");
    assert!(stub.sent().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_consumer_that_never_reads_holds_back_neither_sends_nor_polls() {
    let stub = Stub::new();
    let at = Utc::now() - TimeDelta::minutes(5);
    // News in more conversations than the event channel holds.
    let flood: Vec<ProviderSms> = (0..300)
        .map(|i| ProviderSms {
            peer: SmsPeer::other(&format!("SENDER{i}")).unwrap(),
            ..incoming(&format!("f{i}"), "hi", at)
        })
        .collect();
    stub.on_fetch(Ok(flood));
    // More news for one conversation in the next two polls, still unread.
    stub.on_fetch(Ok(vec![
        incoming("n1", "one", at),
        incoming("n2", "two", at),
    ]));
    stub.on_fetch(Ok(vec![incoming("n3", "three", at)]));
    stub.on_send(Ok(SendOutcome::Rejected {
        reason: "busy".into(),
    }));
    let mut f = Fixture::start(&stub, focused()).await;
    let id = f.sync.send(f.conv, "still goes out").await.unwrap();
    tokio::time::timeout(Duration::from_secs(60), stub.wait_sends(1))
        .await
        .expect("the send reached the provider");
    settle().await;
    assert_eq!(f.row(id).status, MessageStatus::Rejected);
    f.sync.retry_send(id).await.unwrap();
    tokio::time::timeout(Duration::from_secs(60), stub.wait_sends(2))
        .await
        .expect("the retry reached the provider");
    settle().await;
    assert_eq!(f.row(id).status, MessageStatus::Sent);
    tokio::time::timeout(Duration::from_secs(600), stub.wait_fetches(4))
        .await
        .expect("polling went on");
    // Nothing was lost; what piled up was merged per message and per conversation.
    let events = f.drain().await;
    let senders = events
        .iter()
        .filter(|e| matches!(e, SyncEvent::Received { conv, count: 1 } if *conv != f.conv))
        .count();
    assert_eq!(senders, 300);
    let mine: Vec<&SyncEvent> = events
        .iter()
        .filter(|e| matches!(e, SyncEvent::Received { conv, .. } if *conv == f.conv))
        .collect();
    assert_eq!(
        mine,
        [&SyncEvent::Received {
            conv: f.conv,
            count: 3
        }]
    );
    let changed = events
        .iter()
        .filter(|e| **e == SyncEvent::MessageChanged(id))
        .count();
    assert_eq!(changed, 1);
}

#[tokio::test(start_paused = true)]
async fn rejection_answered_as_an_error_is_recorded_as_rejected() {
    let stub = Stub::new();
    stub.on_send(Err(ProviderError::Rejected("invalid_dst".into())));
    let mut f = Fixture::start(&stub, background()).await;
    let id = f.sync.send(f.conv, "hello").await.unwrap();
    f.wait_status(id, MessageStatus::Rejected).await;
    assert_eq!(f.row(id).reject_reason.as_deref(), Some("invalid_dst"));
    // Not "will send when online": a successful poll sends nothing.
    f.sync.poll_now();
    stub.wait_fetches(2).await;
    settle().await;
    assert_eq!(stub.sent().len(), 1);
    assert_eq!(f.row(id).status, MessageStatus::Rejected);
}

#[tokio::test(start_paused = true)]
async fn sent_with_a_provider_id_already_stored_is_unconfirmed_and_never_resent() {
    let stub = Stub::new();
    stub.on_send(Ok(SendOutcome::Sent {
        provider_id: "p-held".into(),
    }));
    let mut f = Fixture::start(&stub, background()).await;
    f.store()
        .upsert_provider(&incoming("p-held", "earlier", Utc::now()))
        .unwrap();
    let id = f.sync.send(f.conv, "hello").await.unwrap();
    f.wait_status(id, MessageStatus::Unknown).await;
    assert_eq!(f.row(id).provider_id, None);
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert_eq!(stub.sent().len(), 1);
    assert_eq!(f.row(id).status, MessageStatus::Unknown);
}

#[tokio::test(start_paused = true)]
async fn an_answer_that_cannot_be_stored_is_retried_and_its_copy_waits() {
    let stub = Stub::new();
    stub.on_send(Ok(SendOutcome::Sent {
        provider_id: "p-late".into(),
    }));
    let mut f = Fixture::start(&stub, background()).await;
    // The store refuses to mark anything sent for now.
    f.store()
        .with_connection(|c| {
            c.execute_batch(
                "CREATE TRIGGER no_sent BEFORE UPDATE OF status ON phone_messages
                 WHEN NEW.status = 'sent' BEGIN SELECT RAISE(ABORT, 'disk I/O error'); END;",
            )
        })
        .unwrap();
    let id = f.sync.send(f.conv, "hello").await.unwrap();
    stub.wait_sends(1).await;
    settle().await;
    assert_eq!(f.row(id).status, MessageStatus::Sending);
    // A copy polled meanwhile still waits for the stored answer.
    stub.on_fetch(Ok(vec![sent_copy("p-late", "hello", f.row(id).created_at)]));
    f.sync.poll_now();
    stub.wait_fetches(2).await;
    settle().await;
    assert_eq!(f.rows().len(), 1);
    f.store()
        .with_connection(|c| c.execute_batch("DROP TRIGGER no_sent"))
        .unwrap();
    f.wait_status(id, MessageStatus::Sent).await;
    assert_eq!(f.row(id).provider_id.as_deref(), Some("p-late"));
    assert_eq!(f.rows().len(), 1);
    assert_eq!(stub.sent().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn stopped_waits_for_the_answer_of_a_send_in_flight() {
    let stub = Stub::new();
    let release = stub.on_send_held(Ok(SendOutcome::Sent {
        provider_id: "p-1".into(),
    }));
    let f = Fixture::start(&stub, background()).await;
    let id = f.sync.send(f.conv, "bye").await.unwrap();
    stub.wait_sends(1).await;
    f.sync.shutdown();
    assert!(
        tokio::time::timeout(Duration::from_secs(60), f.sync.stopped())
            .await
            .is_err(),
        "the provider has not answered yet"
    );
    release.send(()).unwrap();
    f.sync.stopped().await;
    assert_eq!(f.row(id).status, MessageStatus::Sent);
}
