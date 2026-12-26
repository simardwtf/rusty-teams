//! Client for MailCraft's local control channel (JSON lines on `127.0.0.1`).
//!
//! The key file is the only secret. The key leaves this process only in the
//! `auth` request, and only after the listener has proved it holds the same
//! key. It is never logged, never part of an error, and `ControlKey` has no
//! `Debug` or `Display`.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use hmac::{Hmac, Mac};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadHalf,
    WriteHalf,
};
use tokio::net::TcpStream;
use tokio::time::timeout;

/// Every method this client may send. Anything else is refused before any
/// byte is written, so no code path here can send, delete or click. `app.quit` is for moving
/// MailCraft into the Teams window, when the user asks for that.
pub(crate) const ALLOWED_METHODS: &[&str] = &[
    "auth.challenge",
    "auth",
    "app.status",
    "engine.commands",
    "folder.list",
    "mail.new",
    "compose.attach",
    "compose.popOut",
    "ui.focus",
    "app.quit",
];

/// MailCraft refuses a request line over this size.
const MAX_REQUEST_BYTES: usize = 1 << 20;
/// `engine.commands` is about 255 KB on 0.18.0 and grows; MailCraft sets no
/// cap on replies, so this one sits far above it.
const MAX_REPLY_BYTES: usize = 8 << 20;
const MAX_KEY_FILE_BYTES: u64 = 1024;
const KEY_LEN: usize = 64;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
const STATUS_POLL: Duration = Duration::from_millis(500);
const KEY_POLL: Duration = Duration::from_millis(250);
const STILL_OPENING: &str = "the mailbox is still opening";

#[derive(Debug, thiserror::Error)]
pub enum ControlError {
    /// No key file, or nothing listens on the port.
    #[error("MailCraft is not running with a control channel")]
    NotRunning,
    /// Something else answers on the port; the key was not sent.
    #[error("the control port is used by another program")]
    Impostor,
    /// The key file is not ready, or MailCraft refused the key.
    #[error("MailCraft did not accept the control key")]
    Unauthorized,
    #[error("MailCraft is still opening")]
    StillOpening,
    #[error("a control line was too long")]
    LineTooLong,
    /// MailCraft's own error text.
    #[error("{0}")]
    Refused(String),
    /// The draft exists and stays open in MailCraft.
    #[error("{message}")]
    AttachFailed { compose_id: u64, message: String },
    #[error("MailCraft did not answer in time")]
    Timeout,
    #[error("control channel I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("unexpected reply from MailCraft: {0}")]
    Protocol(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppStatus {
    Open,
    Opening,
}

/// What this MailCraft can do, from the ids in `engine.commands`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capabilities {
    pub compose: bool,
    pub attach_path: bool,
    pub pop_out: bool,
    pub unread: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposeOutcome {
    pub compose_id: u64,
    pub attached: Vec<String>,
    pub popped_out: bool,
}

/// The text of a key file. No `Debug`, `Display` or `Clone`.
struct ControlKey(String);

impl ControlKey {
    /// Missing file is `NotRunning`. MailCraft creates the file and then
    /// writes it, so an empty or short file is `Unauthorized` (not ready).
    fn read(path: &Path) -> Result<ControlKey, ControlError> {
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(ControlError::NotRunning),
            Err(e) => return Err(e.into()),
        };
        let mut bytes = Vec::new();
        file.take(MAX_KEY_FILE_BYTES).read_to_end(&mut bytes)?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| ControlError::Unauthorized)?
            .trim();
        if text.len() == KEY_LEN && text.bytes().all(|b| b.is_ascii_hexdigit()) {
            Ok(ControlKey(text.to_owned()))
        } else {
            Err(ControlError::Unauthorized)
        }
    }

    fn proof(&self, nonce: &str) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(self.0.as_bytes())
            .expect("HMAC takes a key of any length");
        mac.update(b"mailcraft-control-v1 ");
        mac.update(nonce.as_bytes());
        hex(&mac.finalize().into_bytes())
    }

    /// A digest of the key, so a later key can be told apart without keeping this one.
    fn digest(&self) -> [u8; 32] {
        Sha256::digest(self.0.as_bytes()).into()
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// One connection: lines out, capped lines in.
struct Conn<S> {
    reader: BufReader<ReadHalf<S>>,
    writer: WriteHalf<S>,
    next_id: u64,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Conn<S> {
    fn new(stream: S) -> Self {
        let (read, writer) = tokio::io::split(stream);
        Conn {
            reader: BufReader::new(read),
            writer,
            next_id: 0,
        }
    }

    /// Sends one allowlisted request and returns the parsed reply line.
    /// `fields` are merged into the request next to `id` and `method`.
    async fn exchange(
        &mut self,
        method: &str,
        fields: Map<String, Value>,
    ) -> Result<(u64, Value), ControlError> {
        if !ALLOWED_METHODS.contains(&method) {
            return Err(ControlError::Refused(format!(
                "{method} is not an allowed control method"
            )));
        }
        let id = self.next_id;
        self.next_id += 1;
        let mut request = fields;
        request.insert("id".into(), json!(id));
        request.insert("method".into(), json!(method));
        let mut line =
            serde_json::to_vec(&Value::Object(request)).expect("a JSON value always serialises");
        line.push(b'\n');
        if line.len() > MAX_REQUEST_BYTES {
            return Err(ControlError::LineTooLong);
        }
        let reply = timeout(REPLY_TIMEOUT, async {
            self.writer.write_all(&line).await?;
            self.writer.flush().await?;
            self.read_line().await
        })
        .await
        .map_err(|_| ControlError::Timeout)??;
        let value = serde_json::from_slice(&reply)
            .map_err(|_| ControlError::Protocol("a reply was not JSON".into()))?;
        Ok((id, value))
    }

    async fn read_line(&mut self) -> Result<Vec<u8>, ControlError> {
        let mut line = Vec::new();
        (&mut self.reader)
            .take(MAX_REPLY_BYTES as u64 + 1)
            .read_until(b'\n', &mut line)
            .await?;
        if line.last() != Some(&b'\n') {
            return Err(if line.len() > MAX_REPLY_BYTES {
                ControlError::LineTooLong
            } else {
                io::Error::from(io::ErrorKind::UnexpectedEof).into()
            });
        }
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        Ok(line)
    }

    /// A request after `auth`; returns the `result` of an `ok` reply.
    async fn call(&mut self, method: &str, params: Value) -> Result<Value, ControlError> {
        let mut fields = Map::new();
        fields.insert("params".into(), params);
        let (id, mut reply) = self.exchange(method, fields).await?;
        match reply["ok"].as_bool() {
            Some(true) if reply["id"] == id => Ok(reply["result"].take()),
            Some(true) => Err(ControlError::Protocol("a reply had the wrong id".into())),
            Some(false) => Err(refusal(&reply)),
            None => Err(ControlError::Protocol("a reply had no ok".into())),
        }
    }

    /// The challenge, then `auth`. The key is sent only when the proof matches.
    async fn authenticate(&mut self, key: &ControlKey) -> Result<(), ControlError> {
        let nonce = hex(&rand::random::<[u8; 16]>());
        let mut params = Map::new();
        params.insert("params".into(), json!({ "nonce": nonce }));
        // A genuine MailCraft answers the challenge at once, even while its mailbox opens:
        // whatever stays silent is not MailCraft.
        let (_, reply) = match self.exchange("auth.challenge", params).await {
            Ok(reply) => reply,
            Err(ControlError::Protocol(_) | ControlError::LineTooLong | ControlError::Timeout) => {
                return Err(ControlError::Impostor);
            }
            Err(e) => return Err(e),
        };
        let theirs = match (reply["ok"].as_bool(), reply["result"]["proof"].as_str()) {
            (Some(true), Some(proof)) => proof.to_ascii_lowercase(),
            _ => return Err(ControlError::Impostor),
        };
        let ours = key.proof(&nonce);
        if !bool::from(theirs.as_bytes().ct_eq(ours.as_bytes())) {
            return Err(ControlError::Impostor);
        }
        let mut fields = Map::new();
        fields.insert("key".into(), json!(key.0));
        let (id, reply) = self.exchange("auth", fields).await?;
        match reply["ok"].as_bool() {
            Some(true) if reply["id"] == id => Ok(()),
            Some(false) => Err(refusal(&reply)),
            _ => Err(ControlError::Protocol("auth was not answered".into())),
        }
    }
}

/// Maps an `ok: false` reply. These replies may have no `id`.
fn refusal(reply: &Value) -> ControlError {
    match reply["error"].as_str().unwrap_or("") {
        "unauthorized" => ControlError::Unauthorized,
        STILL_OPENING => ControlError::StillOpening,
        "line too long" => ControlError::LineTooLong,
        text => ControlError::Refused(text.to_owned()),
    }
}

/// What the key file held at one moment, without the key: a start with the control channel
/// writes a new key, so a key that is still the same was not written by that start.
/// No `Debug`, `Display` or `Clone`.
pub struct KeyMark(Option<[u8; 32]>);

#[derive(Clone, Debug)]
pub struct ControlClient {
    port: u16,
    key_file: PathBuf,
}

impl ControlClient {
    pub fn new(port: u16, settings: &Path) -> Self {
        ControlClient {
            port,
            key_file: crate::key_path(settings, port),
        }
    }

    /// Whether the key file exists. Nothing is read and nothing connects.
    pub fn key_present(&self) -> bool {
        self.key_file.exists()
    }

    /// The key file as it is now; taken before a start for `wait_key`. Never connects.
    pub fn key_mark(&self) -> KeyMark {
        KeyMark(
            ControlKey::read(&self.key_file)
                .ok()
                .map(|key| key.digest()),
        )
    }

    /// Waits until the key file holds a complete key other than the one `since` saw. Never
    /// connects.
    pub async fn wait_key(&self, since: &KeyMark, deadline: Duration) -> bool {
        timeout(deadline, async {
            loop {
                match ControlKey::read(&self.key_file) {
                    Ok(key) if since.0 != Some(key.digest()) => break,
                    _ => tokio::time::sleep(KEY_POLL).await,
                }
            }
        })
        .await
        .is_ok()
    }

    pub async fn status(&self) -> Result<AppStatus, ControlError> {
        let result = self.session().await?.call("app.status", json!({})).await?;
        match result["mailbox"].as_str() {
            Some("open") => Ok(AppStatus::Open),
            Some("opening") => Ok(AppStatus::Opening),
            _ => Err(ControlError::Protocol("app.status has no mailbox".into())),
        }
    }

    /// Polls `status` every 500 ms until the mailbox is open. A listener that
    /// is not up yet or a key that is not written yet counts as not open yet.
    pub async fn wait_open(&self, deadline: Duration) -> Result<(), ControlError> {
        timeout(deadline, async {
            loop {
                match self.status().await {
                    Ok(AppStatus::Open) => return Ok(()),
                    Ok(AppStatus::Opening)
                    | Err(
                        ControlError::NotRunning
                        | ControlError::Unauthorized
                        | ControlError::StillOpening,
                    ) => tokio::time::sleep(STATUS_POLL).await,
                    Err(e) => return Err(e),
                }
            }
        })
        .await
        .map_err(|_| ControlError::Timeout)?
    }

    pub async fn capabilities(&self) -> Result<Capabilities, ControlError> {
        let result = self
            .session()
            .await?
            .call("engine.commands", json!({}))
            .await?;
        let commands = result
            .as_array()
            .ok_or_else(|| ControlError::Protocol("engine.commands is not a list".into()))?;
        let find = |id: &str| commands.iter().find(|c| c["id"] == id);
        Ok(Capabilities {
            compose: find("mail.new").is_some(),
            attach_path: find("compose.attach")
                .and_then(|c| c["params"].as_str())
                .is_some_and(|params| params.contains("path")),
            pop_out: find("compose.popOut").is_some(),
            unread: find("folder.list").is_some(),
        })
    }

    /// A new draft with `files` attached, popped out and brought forward.
    /// Failures after `mail.new` leave the draft open in MailCraft.
    pub async fn compose_with_files(
        &self,
        subject: &str,
        files: &[PathBuf],
    ) -> Result<ComposeOutcome, ControlError> {
        let paths = files
            .iter()
            .map(|path| {
                path.to_str()
                    .ok_or_else(|| ControlError::Refused("a file path is not valid UTF-8".into()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        compose_flow(&mut self.session().await?, subject, files, &paths).await
    }

    /// Asks MailCraft to quit, as from its own menu: it saves first, and may ask the user about an
    /// appointment. `Ok` once the request is out, also when MailCraft went without an answer: a
    /// request it may have taken must not be sent again.
    pub async fn quit(&self) -> Result<(), ControlError> {
        match self.session().await?.call("app.quit", json!({})).await {
            Ok(_) => Ok(()),
            Err(
                error @ (ControlError::Refused(_)
                | ControlError::StillOpening
                | ControlError::Unauthorized),
            ) => Err(error),
            Err(error) => {
                log::debug!("MailCraft did not answer the request to quit: {error}");
                Ok(())
            }
        }
    }

    /// Unread messages in the Inbox folders of the user's own accounts.
    /// The account-level count also holds Junk, so it is not used.
    pub async fn inbox_unread(&self) -> Result<u32, ControlError> {
        let result = self.session().await?.call("folder.list", json!({})).await?;
        let accounts = result["accounts"]
            .as_array()
            .ok_or_else(|| ControlError::Protocol("folder.list has no accounts".into()))?;
        let mut total = 0u64;
        for account in accounts.iter().filter(|a| a["sharedOf"].is_null()) {
            total += inbox_unread_in(&account["folders"])?;
        }
        Ok(u32::try_from(total).unwrap_or(u32::MAX))
    }

    /// Opens a connection and authenticates. One `unauthorized` is followed
    /// by one retry: MailCraft rewrites the key on every start.
    async fn session(&self) -> Result<Conn<TcpStream>, ControlError> {
        match self.session_once().await {
            Err(ControlError::Unauthorized) => self.session_once().await,
            other => other,
        }
    }

    async fn session_once(&self) -> Result<Conn<TcpStream>, ControlError> {
        let key = ControlKey::read(&self.key_file)?;
        let stream = match timeout(
            CONNECT_TIMEOUT,
            TcpStream::connect(("127.0.0.1", self.port)),
        )
        .await
        {
            Err(_) => return Err(ControlError::Timeout),
            Ok(Err(e)) if e.kind() == io::ErrorKind::ConnectionRefused => {
                return Err(ControlError::NotRunning);
            }
            Ok(Err(e)) => return Err(e.into()),
            Ok(Ok(stream)) => stream,
        };
        let mut conn = Conn::new(stream);
        conn.authenticate(&key).await?;
        Ok(conn)
    }
}

/// `mail.new`, the attaches, the pop-out and the focus on one connection.
/// Once the draft exists, every attach error carries its id (the draft stays
/// open in MailCraft); a pop-out or focus error leaves the file attached.
async fn compose_flow<S: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut Conn<S>,
    subject: &str,
    files: &[PathBuf],
    paths: &[&str],
) -> Result<ComposeOutcome, ControlError> {
    let new = conn.call("mail.new", json!({ "subject": subject })).await?;
    let compose_id = new["compose"]
        .as_u64()
        .ok_or_else(|| ControlError::Protocol("mail.new gave no compose id".into()))?;
    let mut attached = Vec::new();
    for (path, file) in paths.iter().zip(files) {
        let params = json!({ "compose": compose_id, "path": path });
        match conn.call("compose.attach", params).await {
            Ok(reply) => attached.push(match reply["name"].as_str() {
                Some(name) => name.to_owned(),
                None => file
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            }),
            Err(ControlError::Refused(message)) => {
                return Err(ControlError::AttachFailed {
                    compose_id,
                    message,
                });
            }
            Err(e) => {
                return Err(ControlError::AttachFailed {
                    compose_id,
                    message: e.to_string(),
                });
            }
        }
    }
    let popped_out = conn
        .call("compose.popOut", json!({ "compose": compose_id }))
        .await
        .is_ok();
    // Bringing the window forward is a courtesy; the window manager decides.
    let _ = conn.call("ui.focus", json!({})).await;
    Ok(ComposeOutcome {
        compose_id,
        attached,
        popped_out,
    })
}

fn inbox_unread_in(folders: &Value) -> Result<u64, ControlError> {
    let mut total = 0;
    for folder in folders.as_array().into_iter().flatten() {
        if folder["kind"] == "inbox" {
            total += folder["unread"]
                .as_u64()
                .ok_or_else(|| ControlError::Protocol("an Inbox row has no unread".into()))?;
        }
        total += inbox_unread_in(&folder["folders"])?;
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn call_rejects_methods_outside_allowlist() {
        for method in ["compose.send", "mail.delete", "ui.click", "ui.minimize"] {
            let (client, mut server) = tokio::io::duplex(1024);
            let mut conn = Conn::new(client);
            let err = conn.call(method, json!({})).await.unwrap_err();
            assert!(matches!(err, ControlError::Refused(_)), "{method}: {err:?}");
            drop(conn);
            let mut written = Vec::new();
            server.read_to_end(&mut written).await.unwrap();
            assert!(written.is_empty(), "{method} wrote bytes");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reply_deadline_is_10s() {
        let (client, _silent_server) = tokio::io::duplex(1024);
        let mut conn = Conn::new(client);
        let started = tokio::time::Instant::now();
        let err = conn.call("app.status", json!({})).await.unwrap_err();
        assert!(matches!(err, ControlError::Timeout), "{err:?}");
        assert_eq!(started.elapsed(), Duration::from_secs(10));
    }

    /// MailCraft takes `mail.new`, then says nothing to `compose.attach`.
    #[tokio::test(start_paused = true)]
    async fn attach_timeout_carries_the_compose_id() {
        let (client, server) = tokio::io::duplex(4096);
        let mut server = BufReader::new(server);
        let script = tokio::spawn(async move {
            let mut line = String::new();
            server.read_line(&mut line).await.unwrap();
            server
                .write_all(b"{\"id\":0,\"ok\":true,\"result\":{\"compose\":7}}\n")
                .await
                .unwrap();
            line.clear();
            server.read_line(&mut line).await.unwrap();
            assert!(line.contains("compose.attach"));
            server // kept open and silent
        });
        let mut conn = Conn::new(client);
        let files = [PathBuf::from("/staging/a.txt")];
        let err = compose_flow(&mut conn, "a.txt", &files, &["/staging/a.txt"])
            .await
            .unwrap_err();
        match err {
            ControlError::AttachFailed {
                compose_id,
                message,
            } => {
                assert_eq!(compose_id, 7);
                assert!(!message.is_empty());
            }
            other => panic!("{other:?}"),
        }
        drop(script.await.unwrap());
    }

    /// A genuine MailCraft answers the challenge even while its mailbox opens: a listener that
    /// says nothing is not MailCraft, and never gets the key.
    #[tokio::test(start_paused = true)]
    async fn a_silent_challenge_is_an_impostor_and_gets_no_key() {
        let (client, mut server) = tokio::io::duplex(4096);
        let mut conn = Conn::new(client);
        let key = ControlKey("a".repeat(64));
        let err = conn.authenticate(&key).await.unwrap_err();
        assert!(matches!(err, ControlError::Impostor), "{err:?}");
        drop(conn);
        let mut written = String::new();
        server.read_to_string(&mut written).await.unwrap();
        let methods: Vec<Value> = written
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap()["method"].clone())
            .collect();
        assert_eq!(methods, [json!("auth.challenge")]);
        assert!(!written.contains(&key.0));
    }

    #[test]
    fn proof_matches_the_recorded_construction() {
        // Computed independently with `openssl dgst -sha256 -hmac`.
        let key = ControlKey("0".repeat(64));
        assert_eq!(
            key.proof("00112233445566778899aabbccddeeff"),
            "8c7ad8ac498583c72c6ca3e44887aa3929b1274ad69260b91c0f96c95227036a"
        );
    }
}
