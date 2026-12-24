//! baresip `ctrl_tcp` command and event vocabulary (baresip 1.1.0, measured in the Task 3 spike).

use std::fmt;

use phone_core::{Dialable, Secret, is_emergency};
use serde_json::{Value, json};

use crate::profile::{AccountError, AccountLine};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProtocolError {
    #[error("not a valid call id")]
    CallId,
    #[error("DTMF digits must be 1-32 characters from 0-9, *, #, A-D")]
    Dtmf,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EncodeError {
    #[error("emergency numbers cannot be dialled from this app")]
    Emergency,
    #[error(transparent)]
    Account(#[from] AccountError),
}

/// baresip call id: 16 hex digits for a call the app dials, the provider's SIP Call-ID for an
/// incoming one (for example `<32 hex>@192.0.2.10:5061`). It travels as the `params` of a
/// command, so only printable ASCII without spaces is accepted.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CallId(String);

impl CallId {
    pub fn new(s: &str) -> Result<Self, ProtocolError> {
        if s.is_empty() || s.len() > 512 || !s.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(ProtocolError::CallId);
        }
        Ok(Self(s.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CallId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DtmfDigits(String);

impl DtmfDigits {
    pub fn new(s: &str) -> Result<Self, ProtocolError> {
        if s.is_empty()
            || s.len() > 32
            || !s
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'*' | b'#' | b'A'..=b'D'))
        {
            return Err(ProtocolError::Dtmf);
        }
        Ok(Self(s.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A request to baresip. `accept`, `hangup`, `hold` and `resume` send the bare call id as
/// the first parameter. baresip 1.1.0 compares that string to `call->id` (`static_menu.c`
/// `cmd_answer`/`cmd_hangup`, `dynamic_menu.c` `cmd_call_hold`/`cmd_call_resume`). A URI
/// does not match, so the command must not send one. An unknown id answers `ok:false`,
/// `call <id> not found`, and does not fall back to the current call.
#[derive(Debug, Clone)]
pub enum Command {
    Dial(Dialable),
    Accept {
        call: CallId,
    },
    Hangup {
        call: CallId,
    },
    Hold {
        call: CallId,
    },
    Resume {
        call: CallId,
    },
    /// Toggles mute on baresip's current call (`mute` takes no call id; the bool is the state
    /// the caller wants, which the caller must track).
    Mute(bool),
    /// Sends `sndcode` on baresip's current call; `call` is for app-side checks only.
    Dtmf {
        call: CallId,
        digits: DtmfDigits,
    },
    UaNew(AccountLine),
}

fn request(command: &str, params: Option<String>, token: u64) -> Value {
    let mut v = json!({ "command": command, "token": token.to_string() });
    if let Some(p) = params {
        v["params"] = Value::String(p);
    }
    v
}

/// The digits VoIP.ms routes: `1` and ten digits for Canada and the US, `011`, country code and
/// number everywhere else. It takes no `+`.
fn dial_string(e164: &str) -> String {
    match e164.strip_prefix('+') {
        Some(rest) if rest.starts_with('1') => rest.to_owned(),
        Some(rest) => format!("011{rest}"),
        None => e164.to_owned(),
    }
}

/// Encodes a `dial` for `number`, refusing emergency numbers in any spelling. This is the last
/// gate before baresip; `Command::Dial` goes through it.
#[doc(hidden)]
pub fn encode_dial(number: &str, token: u64) -> Result<Vec<u8>, EncodeError> {
    if is_emergency(number) {
        return Err(EncodeError::Emergency);
    }
    Ok(crate::netstring::encode(&request(
        "dial",
        Some(number.to_owned()),
        token,
    )))
}

/// Encodes a command as a netstring. Dial is re-checked against the emergency list here, in
/// addition to `Dialable::new`.
///
/// `Mute` is baresip's toggle: `Mute(true|false)` both send `mute`; the caller tracks state.
/// `Dtmf` is `sndcode` (baresip has no `dtmf` command); its call id is not sent because
/// `sndcode`'s parameter is the digit string.
pub fn encode_command(
    cmd: &Command,
    token: u64,
    secret: Option<&Secret>,
) -> Result<Vec<u8>, EncodeError> {
    let v = match cmd {
        Command::Dial(d) => {
            return encode_dial(&dial_string(d.number().as_e164()), token);
        }
        Command::Accept { call } => request("accept", Some(call.as_str().to_owned()), token),
        Command::Hangup { call } => request("hangup", Some(call.as_str().to_owned()), token),
        Command::Hold { call } => request("hold", Some(call.as_str().to_owned()), token),
        Command::Resume { call } => request("resume", Some(call.as_str().to_owned()), token),
        Command::Mute(_) => request("mute", None, token),
        Command::Dtmf { digits, .. } => request("sndcode", Some(digits.as_str().to_owned()), token),
        Command::UaNew(line) => request("uanew", Some(line.render(secret)?), token),
    };
    Ok(crate::netstring::encode(&v))
}

#[derive(Clone, PartialEq, Eq)]
pub enum SipEvent {
    Registered {
        aor: String,
    },
    RegistrationFailed {
        aor: String,
        reason: String,
    },
    Incoming {
        call: CallId,
        peer: String,
    },
    Ringing {
        call: CallId,
    },
    Established {
        call: CallId,
    },
    Held {
        call: CallId,
    },
    /// `CALL_REMOTE_SDP` with `sendrecv`. Also fires for the initial answer of a new call, so
    /// consumers only act on it for a call they know to be held.
    Resumed {
        call: CallId,
    },
    /// `reason` is baresip's free text (`486 Busy Here`, `Connection reset by peer`, ...).
    Closed {
        call: CallId,
        reason: String,
    },
    Dtmf {
        call: CallId,
        digit: char,
    },
    /// `data` is human text and may echo secrets (`uanew` echoes `auth_pass`): never log it.
    Response {
        token: u64,
        ok: bool,
        data: String,
    },
}

impl fmt::Debug for SipEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Response { token, ok, data } => f
                .debug_struct("Response")
                .field("token", token)
                .field("ok", ok)
                .field("data_len", &data.len())
                .finish(),
            Self::Registered { aor } => f.debug_struct("Registered").field("aor", aor).finish(),
            Self::RegistrationFailed { aor, reason } => f
                .debug_struct("RegistrationFailed")
                .field("aor", aor)
                .field("reason", reason)
                .finish(),
            Self::Incoming { call, peer } => f
                .debug_struct("Incoming")
                .field("call", call)
                .field("peer", peer)
                .finish(),
            Self::Ringing { call } => f.debug_struct("Ringing").field("call", call).finish(),
            Self::Established { call } => {
                f.debug_struct("Established").field("call", call).finish()
            }
            Self::Held { call } => f.debug_struct("Held").field("call", call).finish(),
            Self::Resumed { call } => f.debug_struct("Resumed").field("call", call).finish(),
            Self::Closed { call, reason } => f
                .debug_struct("Closed")
                .field("call", call)
                .field("reason", reason)
                .finish(),
            Self::Dtmf { call, digit } => f
                .debug_struct("Dtmf")
                .field("call", call)
                .field("digit", digit)
                .finish(),
        }
    }
}

fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key)?.as_str().map(str::to_owned)
}

/// A refused id is logged by event type only: the id itself identifies a call and stays out of logs.
fn call_id(v: &Value) -> Option<CallId> {
    match CallId::new(v.get("id")?.as_str()?) {
        Ok(id) => Some(id),
        Err(_) => {
            log::warn!(
                "baresip event {} has an unusable call id",
                v.get("type").and_then(Value::as_str).unwrap_or("?")
            );
            None
        }
    }
}

/// Maps one decoded frame to an event; anything not listed (`CALL_RTCP`, `CALL_LOCAL_SDP`,
/// `REGISTERING`, ...) and anything malformed is `None`.
pub fn decode_event(v: &Value) -> Option<SipEvent> {
    if v.get("response").and_then(Value::as_bool) == Some(true) {
        let token = v.get("token")?.as_str()?.parse::<u64>().ok()?;
        return Some(SipEvent::Response {
            token,
            ok: v.get("ok")?.as_bool()?,
            data: text(v, "data").unwrap_or_default(),
        });
    }
    if v.get("event").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let param = || text(v, "param").unwrap_or_default();
    match v.get("type")?.as_str()? {
        "REGISTER_OK" => Some(SipEvent::Registered {
            aor: text(v, "accountaor")?,
        }),
        "REGISTER_FAIL" => Some(SipEvent::RegistrationFailed {
            aor: text(v, "accountaor")?,
            reason: param(),
        }),
        "CALL_INCOMING" => Some(SipEvent::Incoming {
            call: call_id(v)?,
            peer: text(v, "peeruri")?,
        }),
        "CALL_RINGING" => Some(SipEvent::Ringing { call: call_id(v)? }),
        "CALL_ESTABLISHED" => Some(SipEvent::Established { call: call_id(v)? }),
        "CALL_CLOSED" => Some(SipEvent::Closed {
            call: call_id(v)?,
            reason: param(),
        }),
        "CALL_DTMF_START" => Some(SipEvent::Dtmf {
            call: call_id(v)?,
            digit: param()
                .chars()
                .next()
                .filter(|c| matches!(c, '0'..='9' | '*' | '#' | 'A'..='D'))?,
        }),
        "CALL_REMOTE_SDP" => {
            let call = call_id(v)?;
            match v.get("remoteaudiodir")?.as_str()? {
                "sendrecv" => Some(SipEvent::Resumed { call }),
                _ => Some(SipEvent::Held { call }),
            }
        }
        _ => None,
    }
}
