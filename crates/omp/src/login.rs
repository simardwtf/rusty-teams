//! Provider login.
//!
//! API keys go through `omp login <provider>`, the way omp's own terminal
//! login takes them (checked on omp 19.7.1 against `litellm`, `tavily`,
//! `vllm`): the child prints the key prompt, without a newline, to stdout and
//! reads **one line from stdin**. The key is written there once the prompt has
//! appeared (a line written earlier is lost, and end of input before the line
//! cancels the login), followed by `\n`, and stdin is closed. The key never
//! reaches argv or the environment, and omp stores it in the profile's
//! `agent.db` (encrypted when the OS keyring is usable, else in omp's plaintext
//! fallback).
//!
//! Over RPC, omp's `login` command refuses the API-key prompts of key
//! providers (`secret: true`, or, in 19.7.1, a plain `input` titled "Paste
//! your ... API key"), so [`login_oauth`] reports those as
//! [`LoginError::UnsupportedKeyPrompt`] and leaves keys to [`login_with_key`].
//!
//! Both flows run in their own short-lived omp child with the profile's
//! environment ([`ProfileDir::child_env`]) and an overall timeout, and kill it
//! when they end. The detached daemon an RPC child may start is shared with
//! the app's sessions and is stopped with them ([`crate::stop_daemon`]).

use std::ffi::OsString;
use std::io;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::watch;
use zeroize::{Zeroize, Zeroizing};

use crate::binary::OmpBinary;
use crate::client::{RpcClient, RpcError, SpawnConfig};
use crate::event::{Event, UiAnswer, UiRequest};
use crate::profile::ProfileDir;

/// Overall limit of [`login_with_key`].
pub const KEY_LOGIN_TIMEOUT: Duration = Duration::from_secs(30);
/// Overall limit of [`login_oauth`]: the user signs in in a browser.
pub const OAUTH_LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

/// How long the readers of a finished child get to deliver what it wrote.
const DRAIN: Duration = Duration::from_secs(2);
/// Longest line kept from omp's output.
const MAX_LINE: usize = 16 * 1024;
/// Longest message reported from omp's output.
const MAX_MESSAGE: usize = 400;
/// Shortest part of the key looked for when scrubbing: omp masks a key as
/// `****` plus its last four characters.
const MIN_SCRUB: usize = 4;

/// An API key. No `Debug`, no `Display`, no `Clone`; [`expose`](Self::expose)
/// is the only way to read it, and the memory is zeroised on drop.
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl From<String> for SecretString {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LoginError {
    /// omp refused or the login failed: omp's last line of output (with the
    /// key scrubbed out), or a description of what went wrong here.
    #[error("{0}")]
    Rejected(String),
    /// The provider asks for something besides a single API key (a secret
    /// over RPC, or a second prompt): not supported by this client.
    #[error("this provider asks for input that cannot be entered here")]
    UnsupportedKeyPrompt,
    /// The OAuth flow needs typed input (an account name, a pasted code) that
    /// is not secret; carries the prompt's title. The dialog was cancelled.
    #[error("the login asks for input: {0}")]
    InputRequired(String),
    #[error("could not run omp: {0}")]
    Spawn(io::Error),
}

/// Timeout and base environment of a login. `parent_env` is what
/// [`ProfileDir::child_env`] starts from, so a caller (or test) controls what
/// the child inherits.
#[derive(Debug, Clone)]
pub struct LoginOptions {
    pub timeout: Duration,
    pub parent_env: Vec<(OsString, OsString)>,
}

impl LoginOptions {
    /// [`KEY_LOGIN_TIMEOUT`], this process's environment.
    pub fn for_key() -> Self {
        Self {
            timeout: KEY_LOGIN_TIMEOUT,
            parent_env: std::env::vars_os().collect(),
        }
    }

    /// [`OAUTH_LOGIN_TIMEOUT`], this process's environment.
    pub fn for_oauth() -> Self {
        Self {
            timeout: OAUTH_LOGIN_TIMEOUT,
            parent_env: std::env::vars_os().collect(),
        }
    }
}

fn valid_provider(id: &str) -> Result<(), LoginError> {
    let ok = id.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if ok {
        Ok(())
    } else {
        Err(LoginError::Rejected("invalid provider id".to_owned()))
    }
}

fn timed_out(limit: Duration) -> LoginError {
    LoginError::Rejected(format!("login timed out after {}s", limit.as_secs().max(1)))
}

// ---- API key ----------------------------------------------------------

/// Logs in to an API-key provider with `omp login <provider>`, handing the key
/// to its stdin. See the module documentation. Gives up after
/// [`KEY_LOGIN_TIMEOUT`], killing the child.
pub async fn login_with_key(
    binary: &OmpBinary,
    profile: &ProfileDir,
    provider: &str,
    key: SecretString,
) -> Result<(), LoginError> {
    login_with_key_opts(binary, profile, provider, key, &LoginOptions::for_key()).await
}

/// [`login_with_key`] with explicit timeout and environment.
pub async fn login_with_key_opts(
    binary: &OmpBinary,
    profile: &ProfileDir,
    provider: &str,
    key: SecretString,
    opts: &LoginOptions,
) -> Result<(), LoginError> {
    valid_provider(provider)?;
    let secret = key.expose();
    if secret.is_empty() || secret.contains(['\n', '\r', '\0']) {
        return Err(LoginError::Rejected(
            "the key is empty or contains a line break".to_owned(),
        ));
    }
    profile.ensure().map_err(LoginError::Spawn)?;
    let mut command = Command::new(&binary.path);
    command
        .args(["login", provider])
        .env_clear()
        .envs(profile.child_env(opts.parent_env.iter().cloned()))
        .current_dir(profile.root())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let mut child = command.spawn().map_err(LoginError::Spawn)?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");

    let (prompts_tx, mut prompts) = watch::channel(0u32);
    let out_lines = Arc::new(Mutex::new(Lines::default()));
    let err_lines = Arc::new(Mutex::new(Lines::default()));
    let out_task = tokio::spawn(pump(stdout, Arc::clone(&out_lines), Some(prompts_tx)));
    let err_task = tokio::spawn(pump(stderr, Arc::clone(&err_lines), None));

    let session = async {
        // The key line is only read once the prompt is up.
        // `is_ok` ends the borrow: a held watch guard would block the reader.
        let first_prompt = async { prompts.wait_for(|n| *n >= 1).await.is_ok() };
        let status = tokio::select! {
            shown = first_prompt => {
                if shown {
                    // The only copy of the key made here, wiped after the write.
                    let mut line = Zeroizing::new(Vec::with_capacity(secret.len() + 1));
                    line.extend_from_slice(secret.as_bytes());
                    line.push(b'\n');
                    // A write error means the child is gone: its exit says why.
                    let _ = stdin.write_all(&line).await;
                    let _ = stdin.flush().await;
                }
                drop(stdin);
                child.wait().await
            }
            status = child.wait() => status,
        };
        status.map_err(LoginError::Spawn)
    };
    let outcome = tokio::time::timeout(opts.timeout, session).await;
    let status = match outcome {
        Ok(status) => status,
        Err(_) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            out_task.abort();
            err_task.abort();
            return Err(timed_out(opts.timeout));
        }
    };
    let status = status?;
    // Readers end at EOF; a grandchild holding the pipes must not hold us.
    let _ = tokio::time::timeout(DRAIN, async {
        let _ = out_task.await;
        let _ = err_task.await;
    })
    .await;
    if status.success() {
        return Ok(());
    }
    if *prompts.borrow() >= 2 {
        return Err(LoginError::UnsupportedKeyPrompt);
    }
    let line = lock(&err_lines)
        .last_line()
        .or_else(|| lock(&out_lines).last_line());
    let message = match line {
        Some(line) => scrub(&line, secret),
        None => match status.code() {
            Some(code) => format!("omp login exited with status {code}"),
            None => "omp login was terminated by a signal".to_owned(),
        },
    };
    Err(LoginError::Rejected(message))
}

/// Completed lines of one output stream, and the line in progress.
#[derive(Default)]
struct Lines {
    last: String,
    partial: Vec<u8>,
}

impl Lines {
    /// The last non-empty line, complete or not.
    fn last_line(&self) -> Option<String> {
        let partial = String::from_utf8_lossy(&self.partial);
        let partial = partial.trim();
        if !partial.is_empty() {
            return Some(partial.to_owned());
        }
        (!self.last.is_empty()).then(|| self.last.clone())
    }

    fn push(&mut self, chunk: &[u8]) {
        for part in chunk.split_inclusive(|b| *b == b'\n') {
            self.partial.extend_from_slice(part);
            if self.partial.len() > MAX_LINE {
                let excess = self.partial.len() - MAX_LINE;
                self.partial.drain(..excess);
            }
            if part.ends_with(b"\n") {
                let line = String::from_utf8_lossy(&self.partial);
                let line = line.trim();
                if !line.is_empty() {
                    self.last = line.to_owned();
                }
                self.partial.clear();
            }
        }
    }

    /// Whether the line in progress is a prompt: it ends in `": "`.
    fn at_prompt(&self) -> bool {
        self.partial.ends_with(b": ")
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Reads a stream to its end into `lines`; `prompts` counts the prompts seen.
async fn pump(
    mut stream: impl AsyncRead + Unpin,
    lines: Arc<Mutex<Lines>>,
    prompts: Option<watch::Sender<u32>>,
) {
    let mut buf = [0u8; 4096];
    let mut in_prompt = false;
    loop {
        let n = match stream.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        let at_prompt = {
            let mut lines = lock(&lines);
            lines.push(&buf[..n]);
            lines.at_prompt()
        };
        // A new prompt: the line in progress became one, or a line ended and
        // another prompt followed within the same read.
        let new_line = buf[..n].contains(&b'\n');
        if at_prompt
            && (!in_prompt || new_line)
            && let Some(prompts) = &prompts
        {
            prompts.send_modify(|n| *n += 1);
        }
        in_prompt = at_prompt;
    }
}

/// Removes the key from `text`: whole, and any run of four or more of its
/// leading or trailing characters, because omp masks a key in its messages as
/// `****` plus the last four. Bounded to [`MAX_MESSAGE`] characters.
fn scrub(text: &str, key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    let mut out = text.to_owned();
    if !chars.is_empty() {
        out = out.replace(key, "[redacted]");
        for len in (MIN_SCRUB.min(chars.len())..chars.len()).rev() {
            let tail: String = chars[chars.len() - len..].iter().collect();
            let head: String = chars[..len].iter().collect();
            out = out
                .replace(&tail, "[redacted]")
                .replace(&head, "[redacted]");
        }
    }
    out.chars().take(MAX_MESSAGE).collect()
}

// ---- OAuth over RPC ----------------------------------------------------

/// Logs in with omp's RPC `login` command in a short-lived `rpc-ui` child:
/// each `open_url` request goes to `open_url`, and the call resolves when omp
/// reports the login done. Gives up after [`OAUTH_LOGIN_TIMEOUT`].
///
/// Prompts for an API key (flagged secret, or titled like a key) end the
/// login with [`LoginError::UnsupportedKeyPrompt`]; any other input prompt
/// with [`LoginError::InputRequired`]. Either dialog is cancelled so omp does
/// not wait on it.
pub async fn login_oauth(
    binary: &OmpBinary,
    profile: &ProfileDir,
    provider_id: &str,
    open_url: impl Fn(&str),
) -> Result<(), LoginError> {
    login_oauth_opts(
        binary,
        profile,
        provider_id,
        open_url,
        &LoginOptions::for_oauth(),
    )
    .await
}

/// [`login_oauth`] with explicit timeout and environment.
pub async fn login_oauth_opts(
    binary: &OmpBinary,
    profile: &ProfileDir,
    provider_id: &str,
    open_url: impl Fn(&str),
    opts: &LoginOptions,
) -> Result<(), LoginError> {
    valid_provider(provider_id)?;
    profile.ensure().map_err(LoginError::Spawn)?;
    let started = Instant::now();
    let (client, mut events) = RpcClient::spawn(SpawnConfig {
        binary: binary.path.clone(),
        args: ["--mode", "rpc-ui", "--no-session"]
            .map(OsString::from)
            .to_vec(),
        env: profile.child_env(opts.parent_env.iter().cloned()),
        cwd: profile.root().to_path_buf(),
        startup_timeout: opts.timeout,
    })
    .await
    .map_err(|e| match e {
        RpcError::Spawn(e) => LoginError::Spawn(e),
        other => LoginError::Rejected(other.to_string()),
    })?;
    let remaining = opts.timeout.saturating_sub(started.elapsed());
    let result = tokio::time::timeout(
        remaining,
        drive_login(&client, &mut events, provider_id, &open_url),
    )
    .await
    .unwrap_or_else(|_| Err(timed_out(opts.timeout)));
    // Success or not, the child has done its job; do not leave it running.
    client.close(Duration::ZERO).await;
    result
}

async fn drive_login(
    client: &RpcClient,
    events: &mut tokio::sync::mpsc::Receiver<Event>,
    provider_id: &str,
    open_url: &impl Fn(&str),
) -> Result<(), LoginError> {
    let mut blocked: Option<LoginError> = None;
    let login = client.request("login", json!({ "providerId": provider_id }));
    tokio::pin!(login);
    let serve = async |event: Event, blocked: &mut Option<LoginError>| {
        if let Event::UiRequest(request) = event
            && let Some(refusal) = handle_request(client, &request, open_url).await
        {
            blocked.get_or_insert(refusal);
        }
    };
    let result = loop {
        tokio::select! {
            result = &mut login => break result,
            Some(event) = events.recv() => serve(event, &mut blocked).await,
        }
    };
    // The reader queues a frame's event before it settles the response, so
    // what omp sent ahead of the answer is in the channel now, whichever of
    // the two `select!` happened to see first.
    while let Ok(event) = events.try_recv() {
        serve(event, &mut blocked).await;
    }
    match result {
        Ok(_) => Ok(()),
        Err(err) => Err(blocked.unwrap_or_else(|| match err {
            RpcError::Command { message, .. } if message.contains("requires secret input") => {
                LoginError::UnsupportedKeyPrompt
            }
            RpcError::Command { message, .. } => LoginError::Rejected(message),
            RpcError::Spawn(e) => LoginError::Spawn(e),
            other => LoginError::Rejected(other.to_string()),
        })),
    }
}

/// Serves one UI request of the login. `Some` when it ends the login.
async fn handle_request(
    client: &RpcClient,
    request: &UiRequest,
    open_url: &impl Fn(&str),
) -> Option<LoginError> {
    if request.method == "open_url" {
        if let Some(url) = request.raw.get("url").and_then(Value::as_str) {
            open_url(url);
        }
        return None;
    }
    if !request.expects_answer() {
        return None;
    }
    let title = request.title.clone().unwrap_or_default();
    let flagged = request.raw.get("secret").and_then(Value::as_bool) == Some(true);
    let refusal = if request.method == "input" && (flagged || looks_like_a_key(&title)) {
        LoginError::UnsupportedKeyPrompt
    } else {
        LoginError::InputRequired(title)
    };
    // Cancel it so omp is not left waiting; the login then fails with the
    // refusal already recorded.
    let _ = client.answer_ui(&request.id, UiAnswer::Cancelled).await;
    Some(refusal)
}

fn looks_like_a_key(title: &str) -> bool {
    let title = title.to_ascii_lowercase();
    [
        "api key", "api-key", "apikey", "token", "secret", "password", " key",
    ]
    .iter()
    .any(|needle| title.contains(needle))
}

// ---- Providers and logout ------------------------------------------------

/// A provider `omp login` can sign in to.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ProviderInfo {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub available: bool,
    #[serde(default)]
    pub authenticated: bool,
}

/// A stored credential `logout` can remove.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct LogoutAccount {
    #[serde(rename = "credentialId")]
    pub credential_id: i64,
    pub provider: String,
    pub label: String,
    #[serde(default)]
    pub detail: String,
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub active: bool,
}

fn bad_response(command: &str, e: &serde_json::Error) -> RpcError {
    RpcError::Command {
        code: Some("bad_response".to_owned()),
        message: format!("unexpected {command} answer: {:?}", e.classify()),
    }
}

fn list<T: for<'de> Deserialize<'de>>(
    command: &str,
    mut data: Value,
    field: &str,
) -> Result<Vec<T>, RpcError> {
    let items = data.get_mut(field).map(Value::take).unwrap_or(Value::Null);
    serde_json::from_value(items).map_err(|e| bad_response(command, &e))
}

/// `get_login_providers`: every provider with whether it is signed in.
pub async fn providers(client: &RpcClient) -> Result<Vec<ProviderInfo>, RpcError> {
    let data = client.request("get_login_providers", Value::Null).await?;
    list("get_login_providers", data, "providers")
}

/// `get_logout_accounts`: the credentials stored for `provider_id`, active
/// first.
pub async fn logout_accounts(
    client: &RpcClient,
    provider_id: &str,
) -> Result<Vec<LogoutAccount>, RpcError> {
    let data = client
        .request("get_logout_accounts", json!({ "providerId": provider_id }))
        .await?;
    list("get_logout_accounts", data, "accounts")
}

/// `logout`: removes one stored credential of `provider_id`.
pub async fn logout(
    client: &RpcClient,
    provider_id: &str,
    credential_id: i64,
) -> Result<(), RpcError> {
    client
        .request(
            "logout",
            json!({ "providerId": provider_id, "credentialId": credential_id }),
        )
        .await
        .map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drop_zeroises_the_whole_allocation() {
        let mut s = SecretString::new(String::with_capacity(64) + "sk-test-hunter2");
        let (ptr, cap) = (s.0.as_ptr(), s.0.capacity());
        s.0.zeroize();
        // SAFETY: `s` still owns the allocation of `cap` bytes at `ptr`.
        let bytes = unsafe { std::slice::from_raw_parts(ptr, cap) };
        assert!(bytes.iter().all(|b| *b == 0));
    }

    #[test]
    fn scrub_removes_the_key_and_its_masked_forms() {
        let key = "sk-test-hunter2";
        let text = "bad: sk-test-hunter2 ****ter2 sk-t... ok";
        let out = scrub(text, key);
        assert!(!out.contains("hunter2") && !out.contains("ter2") && !out.contains("sk-t"));
        assert!(out.contains("bad:") && out.contains("ok"));
    }

    #[test]
    fn scrub_keeps_unrelated_text() {
        assert_eq!(
            scrub("Unknown provider 'x'", "sk-test-hunter2"),
            "Unknown provider 'x'"
        );
    }
}
