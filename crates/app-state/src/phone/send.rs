//! Send state machine for outgoing SMS (spec 7.2, 7.7).
//!
//! - `queued → sending` only through [`PhoneStore::claim_for_send`]; only the caller that won
//!   the claim hands the message to the provider, once.
//! - `sending → sent | rejected | unknown` from the provider's answer. An `Err` answer means
//!   the request never left: the message goes back to `queued` ("will send when online").
//! - `unknown → sent` only through reconciliation with a polled copy ([`reconcile_unknown`]);
//!   `unknown → queued` only by the user's Send again after confirming it may arrive twice.
//! - `rejected → queued` only by the user's Retry, which claims it again at once.
//! - `queued` messages go out by the user's Retry or, oldest first, after the next successful
//!   poll ([`flush_queued`]). Nothing sends an `unknown` message again by itself.
//! - On start `sending → unknown` (see [`super::sync::SyncService::start`]).
//!
//! Every claim checks shutdown, the pause switch and the rolling 24 h daily limit under the
//! same store lock as the claim itself.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, TimeDelta, Utc};
use phone_core::{
    DailyUsage, Direction, OutgoingSms, PhoneNumber, ProviderError, ProviderSms, SendOutcome,
    SmsPeer, SmsTextError,
};
use phone_store::{ConversationId, MessageId, MessageStatus, PhoneStore};

use super::sync::{Shared, SyncEvent, SyncHandle};

/// A polled outgoing copy confirms a local send when it is stamped at most this long before
/// the send's creation or latest claim...
pub const RECONCILE_BEFORE: TimeDelta = TimeDelta::minutes(2);
/// ...and at most this long after it.
pub const RECONCILE_AFTER: TimeDelta = TimeDelta::minutes(10);
/// Window of the daily limit.
const DAY: TimeDelta = TimeDelta::hours(24);

const RETRY_FROM: &[MessageStatus] = &[MessageStatus::Rejected, MessageStatus::Queued];
const AGAIN_FROM: &[MessageStatus] = &[MessageStatus::Unknown];
const QUEUED_FROM: &[MessageStatus] = &[MessageStatus::Queued];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendError {
    Text(SmsTextError),
    /// The rolling 24 h count reached the daily limit.
    DailyLimit,
    /// Sending is paused.
    Paused,
    /// No such conversation or message.
    NotFound,
    /// The peer is a short code or sender name, not a number that can be messaged.
    NotANumber,
    /// The action does not apply to a message in this state (Retry: `rejected` or `queued`;
    /// Send again: `unknown`).
    WrongState(MessageStatus),
    /// Send again may deliver the message twice and needs the user's confirmation.
    NeedsConfirmation,
    /// The sync service has shut down.
    Stopped,
    /// The phone database failed.
    Store(String),
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(e) => e.fmt(f),
            Self::DailyLimit => f.write_str("the daily SMS limit is reached"),
            Self::Paused => f.write_str("sending is paused"),
            Self::NotFound => f.write_str("no such conversation or message"),
            Self::NotANumber => f.write_str("this sender cannot receive messages"),
            Self::WrongState(status) => write!(f, "not possible for a message that is {status:?}"),
            Self::NeedsConfirmation => {
                f.write_str("sending again needs confirmation that the message may arrive twice")
            }
            Self::Stopped => f.write_str("the SMS service has stopped"),
            Self::Store(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for SendError {}

impl From<phone_store::Error> for SendError {
    fn from(e: phone_store::Error) -> Self {
        Self::Store(e.to_string())
    }
}

/// A send between its claim and its recorded outcome.
pub(super) struct InFlight {
    id: MessageId,
    sms: OutgoingSms,
    claimed_at: DateTime<Utc>,
}

/// Emits [`SyncEvent::DailyUsage`] once per change of level.
pub(super) struct UsageTracker {
    readings: AtomicU64,
    /// Number of the newest reading reported, and the level last emitted.
    last: tokio::sync::Mutex<(u64, DailyUsage)>,
}

impl Default for UsageTracker {
    fn default() -> Self {
        Self {
            readings: AtomicU64::new(0),
            last: tokio::sync::Mutex::new((0, DailyUsage::Ok)),
        }
    }
}

/// The daily level at one moment, numbered in store order.
#[derive(Debug, Clone, Copy)]
pub(super) struct UsageReading {
    number: u64,
    level: DailyUsage,
}

enum Claim {
    New {
        conv: ConversationId,
        body: String,
    },
    Existing {
        id: MessageId,
        from: &'static [MessageStatus],
    },
}

struct Claimed {
    id: MessageId,
    sms: OutgoingSms,
    usage: Option<UsageReading>,
}

impl SyncHandle {
    /// Stores the message and hands it to the provider once. Returns when the message is
    /// claimed for sending; its later states arrive as [`SyncEvent::MessageChanged`].
    pub async fn send(
        &self,
        conv: ConversationId,
        body: impl Into<String>,
    ) -> Result<MessageId, SendError> {
        let body = body.into();
        self.shared.rules.check(&body).map_err(SendError::Text)?;
        self.start(Claim::New { conv, body }).await
    }

    /// The user's Retry on a rejected (or still queued) message: claims it again and sends it
    /// once.
    pub async fn retry_send(&self, id: MessageId) -> Result<(), SendError> {
        self.start(Claim::Existing {
            id,
            from: RETRY_FROM,
        })
        .await
        .map(|_| ())
    }

    /// The user's Send again on a message whose send is unconfirmed. The first send may have
    /// arrived, so this is refused unless the user confirmed the message may arrive twice.
    pub async fn send_again(
        &self,
        id: MessageId,
        confirmed_may_duplicate: bool,
    ) -> Result<(), SendError> {
        if !confirmed_may_duplicate {
            return Err(SendError::NeedsConfirmation);
        }
        self.start(Claim::Existing {
            id,
            from: AGAIN_FROM,
        })
        .await
        .map(|_| ())
    }

    async fn start(&self, claim: Claim) -> Result<MessageId, SendError> {
        let claimed = self.shared.claim(claim).await?;
        let id = claimed.id;
        tokio::spawn(deliver(Arc::clone(&self.shared), claimed));
        Ok(id)
    }
}

impl Shared {
    async fn claim(self: &Arc<Self>, claim: Claim) -> Result<Claimed, SendError> {
        self.with_store(move |shared, store| shared.claim_locked(store, claim))
            .await
    }

    fn claim_locked(&self, store: &PhoneStore, claim: Claim) -> Result<Claimed, SendError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(SendError::Stopped);
        }
        if self.paused.load(Ordering::SeqCst) {
            return Err(SendError::Paused);
        }
        let (existing, conv, body) = match claim {
            Claim::New { conv, body } => (None, conv, body),
            Claim::Existing { id, from } => {
                let row = store.message(id)?.ok_or(SendError::NotFound)?;
                if !from.contains(&row.status) {
                    return Err(SendError::WrongState(row.status));
                }
                (Some((id, row.status)), row.conversation_id, row.body)
            }
        };
        let conversation = store.conversation(conv)?.ok_or(SendError::NotFound)?;
        let SmsPeer::Number(peer) = conversation.peer else {
            return Err(SendError::NotANumber);
        };
        if self.rules.usage(store.sent_since(Utc::now() - DAY)?) == DailyUsage::Exhausted {
            return Err(SendError::DailyLimit);
        }
        let id = match existing {
            None => store.insert_outgoing(conv, &body)?,
            Some((id, MessageStatus::Queued)) => id,
            Some((id, _)) => {
                store.requeue(id)?;
                id
            }
        };
        if !store.claim_for_send(id)? {
            // Another writer moved the row: without the claim nothing is sent.
            let now = store.message(id)?.ok_or(SendError::NotFound)?.status;
            return Err(SendError::WrongState(now));
        }
        let sms = OutgoingSms {
            own: conversation.own,
            peer,
            body,
        };
        self.in_flight().push(InFlight {
            id,
            sms: sms.clone(),
            claimed_at: Utc::now(),
        });
        Ok(Claimed {
            id,
            sms,
            usage: self.usage_now(store),
        })
    }

    /// Stores the provider's answer for a claimed message.
    fn record_locked(
        &self,
        store: &PhoneStore,
        id: MessageId,
        outcome: &Result<SendOutcome, ProviderError>,
    ) -> phone_store::Result<()> {
        self.in_flight().retain(|f| f.id != id);
        match outcome {
            Ok(SendOutcome::Sent { provider_id }) => {
                if !store.mark_sent(id, provider_id)? {
                    // A polled copy already holds this id as a message of its own: never send
                    // again; the row shows as unconfirmed.
                    log::warn!(
                        "phone sync: message {} was sent but its provider id is already stored",
                        id.0
                    );
                    store.mark_unknown(id)?;
                }
            }
            Ok(SendOutcome::Rejected { reason }) | Err(ProviderError::Rejected(reason)) => {
                store.mark_rejected(id, reason)?;
            }
            Ok(SendOutcome::Unknown) => {
                store.mark_unknown(id)?;
            }
            Err(_) => {
                store.unclaim(id)?;
            }
        }
        Ok(())
    }

    /// The daily level now; call with the store locked so readings are numbered in store
    /// order. `None` when it cannot be counted (a later reading reports it).
    pub(super) fn usage_now(&self, store: &PhoneStore) -> Option<UsageReading> {
        match store.sent_since(Utc::now() - DAY) {
            Ok(sent) => Some(UsageReading {
                number: self.usage.readings.fetch_add(1, Ordering::SeqCst) + 1,
                level: self.rules.usage(sent),
            }),
            Err(e) => {
                log::warn!("phone sync: cannot count today's sends: {e}");
                None
            }
        }
    }

    /// Emits the level when this is the newest reading so far and the level changed.
    pub(super) async fn report_usage(&self, reading: Option<UsageReading>) {
        let Some(reading) = reading else { return };
        let mut last = self.usage.last.lock().await;
        if reading.number <= last.0 {
            return;
        }
        last.0 = reading.number;
        if std::mem::replace(&mut last.1, reading.level) != reading.level {
            self.emit(SyncEvent::DailyUsage(reading.level)).await;
        }
    }
}

/// Hands a claimed message to the provider once and records the answer. False when the
/// provider could not be reached (the message waits in `queued` again).
async fn deliver(shared: Arc<Shared>, claimed: Claimed) -> bool {
    let Claimed { id, sms, usage } = claimed;
    shared.emit(SyncEvent::MessageChanged(id)).await;
    shared.report_usage(usage).await;
    let outcome = shared.provider.send_sms(&sms).await;
    let reached = matches!(outcome, Ok(_) | Err(ProviderError::Rejected(_)));
    if let Err(e) = &outcome {
        log::info!("phone sync: message {} not sent: {e}", id.0);
    }
    let recorded = shared
        .with_store(move |shared, store| {
            shared
                .record_locked(store, id, &outcome)
                .map(|()| shared.usage_now(store))
        })
        .await;
    match recorded {
        Ok(usage) => {
            shared.emit(SyncEvent::MessageChanged(id)).await;
            shared.report_usage(usage).await;
        }
        Err(e) => log::warn!(
            "phone sync: cannot store the send outcome of message {}: {e}",
            id.0
        ),
    }
    reached
}

/// "Will send when online": after a successful poll, queued messages (never sent) go out
/// oldest first, one at a time, until one cannot reach the provider or the pause switch, the
/// daily limit or shutdown stops the run.
pub(super) async fn flush_queued(shared: Arc<Shared>) {
    let queued = match shared.with_store(|_, store| store.queued()).await {
        Ok(rows) => rows,
        Err(e) => {
            log::warn!("phone sync: cannot read queued messages: {e}");
            return;
        }
    };
    for row in queued {
        let claim = Claim::Existing {
            id: row.id,
            from: QUEUED_FROM,
        };
        match shared.claim(claim).await {
            Ok(claimed) => {
                if !deliver(Arc::clone(&shared), claimed).await {
                    break;
                }
            }
            // Taken or changed meanwhile, or not sendable: the others may still go.
            Err(SendError::WrongState(_) | SendError::NotFound | SendError::NotANumber) => {}
            Err(_) => break,
        }
    }
}

/// Before a poll batch is stored: each `unknown` message, oldest first, takes the earliest
/// unused outgoing copy with the same own number, peer and exact text, stamped within
/// [`RECONCILE_BEFORE`] / [`RECONCILE_AFTER`] of the message's creation or of its latest
/// claim (a Retry or Send again claims later than the message was created). A copy whose
/// provider id another message already holds confirms nothing. Returns the messages now `sent`.
pub(super) fn reconcile_unknown(
    store: &PhoneStore,
    batch: &[&ProviderSms],
) -> phone_store::Result<Vec<MessageId>> {
    let rows = store.unknown_candidates()?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let mut copies: Vec<&ProviderSms> = batch
        .iter()
        .copied()
        .filter(|sms| sms.direction == Direction::Outgoing)
        .collect();
    copies.sort_by_key(|sms| sms.at);
    let mut taken = vec![false; copies.len()];
    let mut confirmed = Vec::new();
    for row in rows {
        let claimed = store.message(row.id)?.and_then(|m| m.sent_at);
        let near_row = |at| near(row.created_at, at) || claimed.is_some_and(|t| near(t, at));
        for (sms, taken) in copies.iter().zip(taken.iter_mut()) {
            if *taken
                || !same_message(sms, &row.own, row.peer.key(), &row.body)
                || !near_row(sms.at)
            {
                continue;
            }
            // Used now: by this message, or (when refused) by the one holding the id.
            *taken = true;
            if store.reconcile(row.id, &sms.provider_id)? {
                confirmed.push(row.id);
                break;
            }
        }
    }
    Ok(confirmed)
}

/// True for a polled outgoing copy of a send still waiting for the provider's answer: that
/// answer stores its provider id (or a later poll reconciles it), not a message of its own.
pub(super) fn is_in_flight_copy(in_flight: &[InFlight], sms: &ProviderSms) -> bool {
    in_flight.iter().any(|f| {
        same_message(sms, &f.sms.own, f.sms.peer.as_e164(), &f.sms.body)
            && near(f.claimed_at, sms.at)
    })
}

fn same_message(sms: &ProviderSms, own: &PhoneNumber, peer: &str, body: &str) -> bool {
    sms.direction == Direction::Outgoing
        && sms.own.as_e164() == own.as_e164()
        && sms.peer.key() == peer
        && sms.body == body
}

fn near(sent: DateTime<Utc>, at: DateTime<Utc>) -> bool {
    sent - RECONCILE_BEFORE <= at && at <= sent + RECONCILE_AFTER
}
