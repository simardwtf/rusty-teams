//! Netstring framing (`<len>:<payload>,`) carrying one JSON value per frame.

use serde_json::Value;

/// Largest accepted payload. Larger frames are rejected from the length prefix alone.
pub const NETSTRING_MAX_BYTES: usize = 65_536;

/// Digits in the longest legal length prefix (`65536`).
const MAX_LEN_DIGITS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum NetstringError {
    #[error("malformed netstring length")]
    BadLength,
    #[error("netstring larger than the {NETSTRING_MAX_BYTES} byte limit")]
    Oversize,
    #[error("netstring is not terminated by a comma")]
    MissingComma,
    #[error("netstring payload is not valid JSON")]
    Json,
}

enum State {
    /// Reading the decimal length; `len` is the value so far, `digits` how many were seen.
    Length { len: usize, digits: usize },
    /// Collecting `len` payload bytes plus the trailing comma.
    Body { len: usize },
    /// An error happened; the connection must be closed.
    Poisoned,
}

/// Incremental decoder. After the first error it is poisoned: every later `push` yields nothing
/// and the caller is expected to close the connection.
pub struct NetstringDecoder {
    state: State,
    body: Vec<u8>,
}

impl Default for NetstringDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl NetstringDecoder {
    pub fn new() -> Self {
        Self {
            state: State::Length { len: 0, digits: 0 },
            body: Vec::new(),
        }
    }

    pub fn is_poisoned(&self) -> bool {
        matches!(self.state, State::Poisoned)
    }

    /// Feeds bytes; returns every frame completed by them, ending with the error if one occurred.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<Result<Value, NetstringError>> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            match self.state {
                State::Poisoned => break,
                State::Length { len, digits } => {
                    let b = bytes[i];
                    i += 1;
                    match b {
                        b'0'..=b'9' => {
                            // A leading zero is only legal as the whole length ("0:,").
                            if digits == MAX_LEN_DIGITS || (digits == 1 && len == 0) {
                                out.push(Err(self.fail(NetstringError::BadLength)));
                                break;
                            }
                            self.state = State::Length {
                                len: len * 10 + usize::from(b - b'0'),
                                digits: digits + 1,
                            };
                        }
                        b':' if digits > 0 => {
                            if len > NETSTRING_MAX_BYTES {
                                out.push(Err(self.fail(NetstringError::Oversize)));
                                break;
                            }
                            self.body.clear();
                            self.body.reserve(len + 1);
                            self.state = State::Body { len };
                        }
                        _ => {
                            out.push(Err(self.fail(NetstringError::BadLength)));
                            break;
                        }
                    }
                }
                State::Body { len } => {
                    let need = len + 1 - self.body.len();
                    let take = need.min(bytes.len() - i);
                    self.body.extend_from_slice(&bytes[i..i + take]);
                    i += take;
                    if self.body.len() == len + 1 {
                        let result = self.finish(len);
                        let failed = result.is_err();
                        out.push(result);
                        if failed {
                            break;
                        }
                        self.state = State::Length { len: 0, digits: 0 };
                    }
                }
            }
        }
        out
    }

    fn finish(&mut self, len: usize) -> Result<Value, NetstringError> {
        let result = if self.body[len] != b',' {
            Err(NetstringError::MissingComma)
        } else {
            serde_json::from_slice(&self.body[..len]).map_err(|_| NetstringError::Json)
        };
        self.body.clear();
        match result {
            Ok(v) => Ok(v),
            Err(e) => Err(self.fail(e)),
        }
    }

    fn fail(&mut self, e: NetstringError) -> NetstringError {
        self.state = State::Poisoned;
        self.body = Vec::new();
        e
    }
}

/// Frames one JSON value.
pub fn encode(v: &Value) -> Vec<u8> {
    let payload = serde_json::to_vec(v).expect("a serde_json::Value always serialises");
    let mut out = Vec::with_capacity(payload.len() + 8);
    out.extend_from_slice(payload.len().to_string().as_bytes());
    out.push(b':');
    out.extend_from_slice(&payload);
    out.push(b',');
    out
}
