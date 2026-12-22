//! `ctrl_tcp` connection: framed reads, bounded writes, and the pending-command table.

use std::collections::HashMap;
use std::io;
use std::time::Duration;

use phone_core::Scrubber;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::oneshot;
use tokio::time::Instant;
use zeroize::Zeroize;

use crate::netstring::NetstringDecoder;
use crate::protocol::{SipEvent, decode_event};

/// Why a command did not produce a [`Response`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ControlError {
    /// baresip is not running or not connected (starting, restarting, failed, shut down).
    #[error("baresip is not running")]
    NotRunning,
    /// baresip or the connection went away before it answered.
    #[error("baresip closed the connection before answering")]
    Closed,
    /// No answer within the command timeout.
    #[error("baresip did not answer in time")]
    Timeout,
    /// The command could not be encoded (for example an invalid account field).
    #[error("command rejected: {0}")]
    Rejected(String),
    /// A dial to an emergency number; nothing was written.
    #[error("emergency numbers cannot be dialled from this app")]
    Emergency,
}

/// baresip's answer to a command. `ok: false` is returned as a value, not an error: `resume`
/// answers `ok:false` although it worked (spike notes), so the caller decides.
///
/// `data` is baresip's human text with every registered secret scrubbed. For `uanew`, whose
/// answer echoes `auth_pass`, it is always empty.
#[derive(Clone, PartialEq, Eq)]
pub struct Response {
    pub ok: bool,
    pub data: String,
}

impl std::fmt::Debug for Response {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Response")
            .field("ok", &self.ok)
            .field("data_len", &self.data.len())
            .finish()
    }
}

/// What a pending command was, so its answer is interpreted correctly.
pub(crate) enum Kind {
    Dial,
    /// `uanew`; the answer echoes the password and is discarded. `aor` names the account for
    /// the failure event of the supervisor's own registrations.
    UaNew {
        aor: Option<String>,
    },
    Other,
}

struct Entry {
    reply: Option<oneshot::Sender<Result<Response, ControlError>>>,
    deadline: Instant,
    kind: Kind,
}

/// A resolved pending command, for the caller's bookkeeping.
pub(crate) struct Resolved {
    pub kind: Kind,
    pub ok: bool,
    /// Only for `Dial`: the call id parsed from `call id: <id>`.
    pub dialed_call: Option<String>,
}

#[derive(Default)]
pub(crate) struct Pending {
    map: HashMap<u64, Entry>,
}

impl Pending {
    pub fn insert(
        &mut self,
        token: u64,
        kind: Kind,
        reply: Option<oneshot::Sender<Result<Response, ControlError>>>,
        deadline: Instant,
    ) {
        self.map.insert(
            token,
            Entry {
                reply,
                deadline,
                kind,
            },
        );
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.map.values().map(|e| e.deadline).min()
    }

    /// Answers the command with `token`; unknown tokens (late answers after a timeout) are ignored.
    pub fn resolve(
        &mut self,
        token: u64,
        ok: bool,
        mut data: String,
        scrubber: &Scrubber,
    ) -> Option<Resolved> {
        let entry = self.map.remove(&token)?;
        let mut dialed_call = None;
        let out = match entry.kind {
            Kind::UaNew { .. } => {
                data.zeroize();
                String::new()
            }
            Kind::Dial => {
                dialed_call = data
                    .lines()
                    .find_map(|l| l.strip_prefix("call id: "))
                    .map(|s| s.trim().to_owned());
                scrubber.scrub(&data)
            }
            Kind::Other => scrubber.scrub(&data),
        };
        if let Some(reply) = entry.reply {
            let _ = reply.send(Ok(Response { ok, data: out }));
        }
        Some(Resolved {
            kind: entry.kind,
            ok,
            dialed_call,
        })
    }

    /// Times out every command past its deadline; returns the accounts whose own `uanew` expired.
    pub fn expire(&mut self, now: Instant) -> Vec<String> {
        let mut expired_accounts = Vec::new();
        let due: Vec<u64> = self
            .map
            .iter()
            .filter(|(_, e)| e.deadline <= now)
            .map(|(t, _)| *t)
            .collect();
        for t in due {
            let Some(e) = self.map.remove(&t) else {
                continue;
            };
            if let Kind::UaNew { aor: Some(aor) } = e.kind {
                expired_accounts.push(aor);
            }
            if let Some(reply) = e.reply {
                let _ = reply.send(Err(ControlError::Timeout));
            }
        }
        expired_accounts
    }

    pub fn fail_all(&mut self, err: &ControlError) {
        for (_, e) in self.map.drain() {
            if let Some(reply) = e.reply {
                let _ = reply.send(Err(err.clone()));
            }
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.map.len()
    }
}

/// Events decoded from one read; `broken` means the connection must be dropped after them
/// (EOF, I/O error, or an oversize, garbage or unterminated frame).
pub(crate) struct Read {
    pub events: Vec<SipEvent>,
    pub broken: bool,
}

pub(crate) struct Channel {
    reader: OwnedReadHalf,
    writer: OwnedWriteHalf,
    decoder: NetstringDecoder,
}

impl Channel {
    pub fn new(stream: TcpStream) -> Self {
        let _ = stream.set_nodelay(true);
        let (reader, writer) = stream.into_split();
        Self {
            reader,
            writer,
            decoder: NetstringDecoder::new(),
        }
    }

    /// One read. Cancel-safe: the only await is the socket read, decoder state persists.
    pub async fn read(&mut self) -> Read {
        let mut buf = [0u8; 4096];
        let n = match self.reader.read(&mut buf).await {
            Ok(0) | Err(_) => {
                return Read {
                    events: Vec::new(),
                    broken: true,
                };
            }
            Ok(n) => n,
        };
        let mut events = Vec::new();
        let mut broken = false;
        for frame in self.decoder.push(&buf[..n]) {
            match frame {
                Ok(v) => events.extend(decode_event(&v)),
                Err(_) => {
                    broken = true;
                    break;
                }
            }
        }
        buf.zeroize();
        Read { events, broken }
    }

    /// Writes the whole frame and zeroizes it afterwards (it may carry a password).
    pub async fn write(&mut self, mut bytes: Vec<u8>, timeout: Duration) -> io::Result<()> {
        let r = tokio::time::timeout(timeout, self.writer.write_all(&bytes)).await;
        bytes.zeroize();
        match r {
            Ok(r) => r,
            Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "write timed out")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn uanew_answer_is_dropped_and_other_data_is_scrubbed() {
        let mut s = Scrubber::default();
        s.add(&phone_core::Secret::new("hunter2-secret".into()));
        let mut p = Pending::default();
        let (t1, r1) = oneshot::channel();
        let (t2, r2) = oneshot::channel();
        let far = Instant::now() + Duration::from_secs(10);
        p.insert(1, Kind::UaNew { aor: None }, Some(t1), far);
        p.insert(2, Kind::Other, Some(t2), far);
        p.resolve(1, true, "Creating UA ;auth_pass=hunter2-secret".into(), &s);
        p.resolve(2, true, "echo hunter2-secret".into(), &s);
        assert_eq!(r1.await.unwrap().unwrap().data, "");
        assert_eq!(r2.await.unwrap().unwrap().data, "echo ***");
        assert_eq!(p.len(), 0);
    }
}
