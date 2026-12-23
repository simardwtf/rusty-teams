//! Call state for the phone rail: a pure model driven by baresip events (spec 7.3).
//!
//! The model knows nothing about baresip or the store. [`CallModel::apply`] folds one event in
//! and returns the calls that ended, so the owner can write one history row per call.
//!
//! Events for calls the model never heard of are ignored, with one exception: while a `dial` is
//! in flight baresip may report the new call before the dial answer (which carries its id) has
//! been processed, so those few events are held back and replayed by
//! [`CallModel::begin_outgoing`].

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use phone_sip::{CallId, SipEvent};
use phone_store::{CallDirection, CallResult};

/// Finished calls kept in the list for display; older ones are dropped.
const KEEP_CLOSED: usize = 20;
/// Call events held while a dial answer is pending.
const ORPHAN_CAP: usize = 16;

/// Why calls ended without the user's doing; the view localizes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallNotice {
    EngineRestarted,
    EngineStopped,
}

impl CallNotice {
    /// Locale key for the view.
    pub fn key(self) -> &'static str {
        match self {
            Self::EngineRestarted => "phone.calls.engine_restarted",
            Self::EngineStopped => "phone.calls.engine_stopped",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallState {
    Dialing,
    Ringing,
    Incoming,
    Established { since: DateTime<Utc> },
    Held,
    Closed { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallRow {
    pub id: CallId,
    /// The user part of the peer's SIP URI (usually an E.164 number); empty when the caller
    /// sent none (anonymous).
    pub peer: String,
    pub direction: CallDirection,
    pub state: CallState,
    pub muted: bool,
}

/// A call that just ended, for the history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallEnd {
    pub call: CallId,
    pub peer: String,
    pub direction: CallDirection,
    pub started_at: DateTime<Utc>,
    pub duration_s: u32,
    pub result: CallResult,
    /// The server's words, or a [`CallNotice`] key when the engine ended the call.
    pub reason: String,
}

#[derive(Debug)]
struct Meta {
    started_at: DateTime<Utc>,
    established_at: Option<DateTime<Utc>>,
    accepted: bool,
    declined: bool,
}

#[derive(Debug, Default)]
pub struct CallModel {
    rows: Vec<CallRow>,
    meta: HashMap<CallId, Meta>,
    dials_in_flight: u32,
    orphans: Vec<SipEvent>,
    notice: Option<CallNotice>,
    /// The call baresip's id-less commands act on.
    current: Option<CallId>,
}

/// `sip:+14385550102@host;transport=tls`, `"Name" <sip:alice@host>` and bare numbers all give
/// their user part.
pub fn peer_user(uri: &str) -> String {
    let inner = match (uri.find('<'), uri.rfind('>')) {
        (Some(a), Some(b)) if a < b => &uri[a + 1..b],
        _ => uri,
    };
    let rest = ["sips:", "sip:", "tel:"]
        .iter()
        .find_map(|p| inner.strip_prefix(p))
        .unwrap_or(inner);
    match rest.split_once('@') {
        Some((user, _)) => user.to_owned(),
        _ => rest.split([';', '?']).next().unwrap_or(rest).to_owned(),
    }
}

impl CallModel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn calls(&self) -> &[CallRow] {
        &self.rows
    }

    /// A call that has not finished.
    pub fn any_active(&self) -> bool {
        self.rows
            .iter()
            .any(|r| !matches!(r.state, CallState::Closed { .. }))
    }

    pub fn call(&self, id: &CallId) -> Option<&CallRow> {
        self.rows.iter().find(|r| &r.id == id)
    }

    /// The call baresip's id-less commands (`mute`, `sndcode`) act on: the call last answered,
    /// dialled-and-established or resumed, when it is established. A held, ringing or finished
    /// call is never it.
    pub fn current(&self) -> Option<&CallRow> {
        let id = self.current.as_ref()?;
        self.call(id)
            .filter(|r| matches!(r.state, CallState::Established { .. }))
    }

    /// The last notice (for example "calls ended: the phone engine stopped"); cleared by
    /// [`take_notice`](Self::take_notice).
    pub fn notice(&self) -> Option<CallNotice> {
        self.notice
    }

    pub fn take_notice(&mut self) -> Option<CallNotice> {
        self.notice.take()
    }

    /// A `dial` command is about to be sent.
    pub fn dial_started(&mut self) {
        self.dials_in_flight += 1;
    }

    /// The dial finished without a call (refused or failed).
    pub fn dial_failed(&mut self) {
        self.dials_in_flight = self.dials_in_flight.saturating_sub(1);
        if self.dials_in_flight == 0 {
            self.orphans.clear();
        }
    }

    /// The dial answer named the call. Replays events that arrived before it.
    pub fn begin_outgoing(&mut self, id: CallId, peer: &str, now: DateTime<Utc>) -> Vec<CallEnd> {
        self.dials_in_flight = self.dials_in_flight.saturating_sub(1);
        self.push(CallRow {
            id: id.clone(),
            peer: peer_user(peer),
            direction: CallDirection::Outgoing,
            state: CallState::Dialing,
            muted: false,
        });
        self.meta.insert(
            id.clone(),
            Meta {
                started_at: now,
                established_at: None,
                accepted: false,
                declined: false,
            },
        );
        let held = std::mem::take(&mut self.orphans);
        let mut ends = Vec::new();
        for ev in held {
            if event_call(&ev) == Some(&id) {
                ends.extend(self.apply(&ev, now));
            } else if self.dials_in_flight > 0 {
                self.orphans.push(ev);
            }
        }
        ends
    }

    /// We asked baresip to answer this call.
    pub fn mark_accepted(&mut self, id: &CallId, accepted: bool) {
        if let Some(m) = self.meta.get_mut(id) {
            m.accepted = accepted;
            if accepted {
                self.current = Some(id.clone());
            }
        }
    }

    /// We asked baresip to reject this ringing call.
    pub fn mark_declined(&mut self, id: &CallId, declined: bool) {
        if let Some(m) = self.meta.get_mut(id) {
            m.declined = declined;
        }
    }

    pub fn set_muted(&mut self, id: &CallId, muted: bool) {
        if let Some(r) = self.rows.iter_mut().find(|r| &r.id == id) {
            r.muted = muted;
        }
    }

    /// Folds in one event; returns the call it ended, if any.
    pub fn apply(&mut self, ev: &SipEvent, now: DateTime<Utc>) -> Vec<CallEnd> {
        match ev {
            SipEvent::Incoming { call, peer } => {
                if self.meta.contains_key(call) {
                    return Vec::new();
                }
                self.push(CallRow {
                    id: call.clone(),
                    peer: peer_user(peer),
                    direction: CallDirection::Incoming,
                    state: CallState::Incoming,
                    muted: false,
                });
                self.meta.insert(
                    call.clone(),
                    Meta {
                        started_at: now,
                        established_at: None,
                        accepted: false,
                        declined: false,
                    },
                );
            }
            SipEvent::Ringing { call }
            | SipEvent::Established { call }
            | SipEvent::Held { call }
            | SipEvent::Resumed { call }
            | SipEvent::Closed { call, .. } => {
                if !self.meta.contains_key(call) {
                    if self.dials_in_flight > 0 && self.orphans.len() < ORPHAN_CAP {
                        self.orphans.push(ev.clone());
                    }
                    return Vec::new();
                }
                return self.call_event(ev, now);
            }
            SipEvent::Registered { .. }
            | SipEvent::RegistrationFailed { .. }
            | SipEvent::Dtmf { .. }
            | SipEvent::Response { .. } => {}
        }
        Vec::new()
    }

    fn call_event(&mut self, ev: &SipEvent, now: DateTime<Utc>) -> Vec<CallEnd> {
        let Some(id) = event_call(ev) else {
            return Vec::new();
        };
        let Some(idx) = self.rows.iter().position(|r| &r.id == id) else {
            return Vec::new();
        };
        if matches!(self.rows[idx].state, CallState::Closed { .. }) {
            return Vec::new();
        }
        let meta = self.meta.get_mut(id).expect("meta exists for every row");
        let row = &mut self.rows[idx];
        match ev {
            SipEvent::Ringing { .. } if row.state == CallState::Dialing => {
                row.state = CallState::Ringing;
            }
            SipEvent::Established { .. }
                if matches!(
                    row.state,
                    CallState::Dialing | CallState::Ringing | CallState::Incoming
                ) =>
            {
                meta.established_at = Some(now);
                row.state = CallState::Established { since: now };
                self.current = Some(id.clone());
            }
            SipEvent::Held { .. } if matches!(row.state, CallState::Established { .. }) => {
                row.state = CallState::Held;
            }
            // `Resumed` also fires for a new call's first answer; only a held call resumes.
            SipEvent::Resumed { .. } if row.state == CallState::Held => {
                let since = meta.established_at.unwrap_or(now);
                row.state = CallState::Established { since };
                self.current = Some(id.clone());
            }
            SipEvent::Closed { reason, .. } => {
                let result = if meta.established_at.is_some() {
                    CallResult::Answered
                } else if row.direction == CallDirection::Outgoing || meta.accepted {
                    CallResult::Failed
                } else if meta.declined {
                    CallResult::Declined
                } else {
                    CallResult::Missed
                };
                let duration_s = meta
                    .established_at
                    .map(|t| (now - t).num_seconds().clamp(0, i64::from(u32::MAX)) as u32)
                    .unwrap_or(0);
                let end = CallEnd {
                    call: row.id.clone(),
                    peer: row.peer.clone(),
                    direction: row.direction,
                    started_at: meta.started_at,
                    duration_s,
                    result,
                    reason: reason.clone(),
                };
                row.state = CallState::Closed {
                    reason: reason.clone(),
                };
                row.muted = false;
                let id = row.id.clone();
                if self.current.as_ref() == Some(&id) {
                    self.current = None;
                    let mut up = self
                        .rows
                        .iter()
                        .filter(|r| matches!(r.state, CallState::Established { .. }));
                    if let (Some(only), None) = (up.next(), up.next()) {
                        self.current = Some(only.id.clone());
                    }
                }
                return vec![end];
            }
            _ => {}
        }
        Vec::new()
    }

    /// baresip stopped or is restarting: every unfinished call ends, with a notice (the closed
    /// reason is the notice's locale key).
    pub fn engine_down(&mut self, notice: CallNotice, now: DateTime<Utc>) -> Vec<CallEnd> {
        let open: Vec<CallId> = self
            .rows
            .iter()
            .filter(|r| !matches!(r.state, CallState::Closed { .. }))
            .map(|r| r.id.clone())
            .collect();
        let mut ends = Vec::new();
        for id in open {
            ends.extend(self.call_event(
                &SipEvent::Closed {
                    call: id,
                    reason: notice.key().to_owned(),
                },
                now,
            ));
        }
        self.orphans.clear();
        if !ends.is_empty() {
            self.notice = Some(notice);
        }
        ends
    }

    fn push(&mut self, row: CallRow) {
        let closed = self
            .rows
            .iter()
            .filter(|r| matches!(r.state, CallState::Closed { .. }))
            .count();
        if closed >= KEEP_CLOSED
            && let Some(i) = self
                .rows
                .iter()
                .position(|r| matches!(r.state, CallState::Closed { .. }))
        {
            let old = self.rows.remove(i);
            self.meta.remove(&old.id);
        }
        self.rows.push(row);
    }
}

fn event_call(ev: &SipEvent) -> Option<&CallId> {
    match ev {
        SipEvent::Incoming { call, .. }
        | SipEvent::Ringing { call }
        | SipEvent::Established { call }
        | SipEvent::Held { call }
        | SipEvent::Resumed { call }
        | SipEvent::Closed { call, .. }
        | SipEvent::Dtmf { call, .. } => Some(call),
        _ => None,
    }
}
