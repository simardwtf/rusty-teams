//! Wire formats: phone numbers, dates and response shapes (fictional, doc-only until probed).

use chrono::{DateTime, NaiveDateTime, Utc};
use phone_core::{
    CountryCode, Direction, NumberRoute, PhoneNumber, ProviderNumber, ProviderSms, SipAccount,
    SmsPeer,
};
use serde::{Deserialize, Deserializer};
use serde_json::Value;

use crate::SipServer;

/// Number as VoIP.ms expects it: `+1` numbers as 10 national digits (NANP, `dialmode` 1);
/// any other number as its digits without `+` (doc only, not confirmed by a probe).
pub(crate) fn to_wire(n: &PhoneNumber) -> String {
    match n.as_e164().strip_prefix("+1") {
        Some(national) if national.len() == 10 => national.to_owned(),
        _ => n.as_e164()[1..].to_owned(),
    }
}

/// Inverse of [`to_wire`]. A bare 10-digit number is NANP.
pub(crate) fn from_wire(s: &str) -> Option<PhoneNumber> {
    let s = s.trim();
    let digits = s.strip_prefix('+').unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let e164 = if digits.len() == 10 {
        format!("+1{digits}")
    } else {
        format!("+{digits}")
    };
    PhoneNumber::parse(&e164, CountryCode::NANP).ok()
}

/// String, number, bool or null as text. Unknown shapes become empty.
fn lenient<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::String(s) => s,
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => (b as u8).to_string(),
        _ => String::new(),
    })
}

fn truthy(s: &str) -> bool {
    matches!(s.trim(), "1" | "true" | "yes" | "on")
}

#[derive(Deserialize)]
struct SmsRow {
    #[serde(default, deserialize_with = "lenient")]
    id: String,
    #[serde(default, deserialize_with = "lenient")]
    date: String,
    #[serde(default, deserialize_with = "lenient", rename = "type")]
    kind: String,
    #[serde(default, deserialize_with = "lenient")]
    did: String,
    #[serde(default, deserialize_with = "lenient")]
    contact: String,
    #[serde(default, deserialize_with = "lenient")]
    message: String,
}

#[derive(Deserialize)]
struct DidRow {
    #[serde(default, deserialize_with = "lenient")]
    did: String,
    #[serde(default, deserialize_with = "lenient")]
    routing: String,
    #[serde(default, deserialize_with = "lenient")]
    sms_enabled: String,
    #[serde(default, deserialize_with = "lenient")]
    pop: String,
}

/// Only the fields kept: the `password` of a sub account is never deserialized.
#[derive(Deserialize)]
struct SubAccountRow {
    #[serde(default, deserialize_with = "lenient")]
    account: String,
    #[serde(default, deserialize_with = "lenient")]
    description: String,
    #[serde(default, deserialize_with = "lenient")]
    sip_traffic: String,
}

#[derive(Deserialize)]
struct ServerRow {
    #[serde(default, deserialize_with = "lenient")]
    server_pop: String,
    #[serde(default, deserialize_with = "lenient")]
    server_name: String,
    #[serde(default, deserialize_with = "lenient")]
    server_hostname: String,
    #[serde(default, deserialize_with = "lenient")]
    server_country: String,
}

fn array<'a>(body: &'a Value, key: &str) -> Option<&'a Vec<Value>> {
    body.get(key)?.as_array()
}

/// Parsed rows plus the raw row count (the limit check needs the latter). `None` when the
/// shape is wrong or any row is unusable. Non-number contacts (short codes, alphanumeric
/// senders) become `SmsPeer::Other`.
pub(crate) fn parse_sms(body: &Value) -> Option<(Vec<ProviderSms>, usize)> {
    let rows = array(body, "sms")?;
    let mut out = Vec::new();
    for v in rows {
        let r = SmsRow::deserialize(v).ok()?;
        if r.id.is_empty() {
            return None;
        }
        let direction = match r.kind.trim() {
            "1" => Direction::Incoming,
            "0" => Direction::Outgoing,
            _ => return None,
        };
        let at = NaiveDateTime::parse_from_str(r.date.trim(), "%Y-%m-%d %H:%M:%S").ok()?;
        let own = from_wire(&r.did)?;
        // A contact that is neither a number nor a usable sender fails the response: a
        // message must never be dropped silently.
        let peer = match from_wire(&r.contact) {
            Some(n) => SmsPeer::Number(n),
            None => SmsPeer::other(&r.contact)?,
        };
        out.push(ProviderSms {
            provider_id: r.id,
            direction,
            own,
            peer,
            body: r.message,
            // Requested with `timezone=0`, so the wall time is UTC.
            at: DateTime::<Utc>::from_naive_utc_and_offset(at, Utc),
        });
    }
    Some((out, rows.len()))
}

pub(crate) fn parse_dids(body: &Value) -> Option<Vec<ProviderNumber>> {
    let mut out = Vec::new();
    for v in array(body, "dids")? {
        let r = DidRow::deserialize(v).ok()?;
        out.push(ProviderNumber {
            e164: from_wire(&r.did)?,
            provider_ref: r.did.trim().to_owned(),
            sms_enabled: truthy(&r.sms_enabled),
            sip_username: sip_username(&r.routing),
        });
    }
    Some(out)
}

fn sip_username(routing: &str) -> Option<String> {
    routing
        .strip_prefix("account:")
        .filter(|u| !u.is_empty())
        .map(str::to_owned)
}

/// Readable rows of `rows`; unreadable ones are skipped. A non-empty list of which no row is
/// readable is not a provider answer: `None`.
fn readable<T>(rows: &[Value], read: impl Fn(&Value) -> Option<T>) -> Option<Vec<T>> {
    let out: Vec<T> = rows.iter().filter_map(read).collect();
    (rows.is_empty() || !out.is_empty()).then_some(out)
}

pub(crate) fn parse_routes(body: &Value) -> Option<Vec<NumberRoute>> {
    readable(array(body, "dids")?, |v| {
        let r = DidRow::deserialize(v).ok()?;
        Some(NumberRoute {
            e164: from_wire(&r.did)?,
            pop: r.pop.trim().to_owned(),
            sip_username: sip_username(&r.routing),
        })
    })
}

pub(crate) fn parse_sub_accounts(body: &Value) -> Option<Vec<SipAccount>> {
    readable(array(body, "accounts")?, |v| {
        let r = SubAccountRow::deserialize(v).ok()?;
        let username = r.account.trim();
        if username.is_empty() {
            return None;
        }
        let encrypted = match r.sip_traffic.trim() {
            "1" | "true" => Some(true),
            "0" | "false" => Some(false),
            _ => None,
        };
        Some(SipAccount {
            username: username.to_owned(),
            description: r.description,
            encrypted,
        })
    })
}

pub(crate) fn parse_servers(body: &Value) -> Option<Vec<SipServer>> {
    array(body, "servers")?
        .iter()
        .map(|v| {
            let r = ServerRow::deserialize(v).ok()?;
            Some(SipServer {
                pop: r.server_pop,
                name: r.server_name,
                hostname: r.server_hostname,
                country: r.server_country,
            })
        })
        .collect()
}

pub(crate) fn parse_ip(body: &Value) -> Option<String> {
    body.get("ip")?.as_str().map(str::to_owned)
}

pub(crate) fn parse_sent_id(body: &Value) -> Option<String> {
    match body.get("sms")? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}
