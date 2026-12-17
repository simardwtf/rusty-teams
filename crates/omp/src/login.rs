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
/// How long stdout must stay quiet after a line ending in `": "` for it to
/// count as the prompt omp is blocked on (a banner can arrive in two writes).
const PROMPT_QUIET: Duration = Duration::from_millis(150);

/// An API key. No `Debug`, no `Display`, no `Clone`; [`expose`](Self::expose)
/// is the only way to read it, and the memory is zeroised on drop.
pub struct SecretString(String);

impl SecretString {
    /// Takes ownership of `value`, so the caller keeps no copy to forget.
    pub fn new(value: String) -> Self {
        Self(value)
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

/// Providers whose `omp login` asks for one API key and nothing else, as
/// seen on omp 19.7.1: the prompt of each is "Paste your ... API key", listed
/// in `tests/fixtures/login_prompts.tsv` (`litellm`, `tavily`, `vllm` and
/// `synthetic` were also logged in with a fake key). Providers missing here
/// are OAuth, device or multi-field logins. **The UI must use
/// [`accepts_key`] to choose between a key field ([`login_with_key`]) and
/// [`login_oauth`]**: `providers()` does not tell them apart.
pub const KEY_PROVIDERS: &[&str] = &[
    "google",
    "litellm",
    "tavily",
    "vllm",
    "deepseek",
    "synthetic",
    "inception",
    "liquid",
    "nace",
    "commandcode",
    "sakana",
    "cerebras",
    "baseten",
    "together",
    "fireworks",
    "novita",
    "venice",
    "nvidia",
    "deepinfra",
    "chutes",
    "zenmux",
    "xai",
    "moonshot",
    "huggingface",
    "exa",
    "kagi",
    "parallel",
    "qianfan",
];

/// Whether `provider_id` takes a single piped API key ([`KEY_PROVIDERS`]).
pub fn accepts_key(provider_id: &str) -> bool {
    KEY_PROVIDERS.contains(&provider_id)
}

/// Whether a prompt asks for an API key or token and nothing else: it names
/// one (`api key`, `access key`, `secret key`, `token`) and asks for none of
/// an account, URL, endpoint, code, region, project, username, e-mail or id.
/// [`login_with_key`] writes the key only to a prompt this accepts.
pub fn is_key_prompt(prompt: &str) -> bool {
    const KEYS: [&str; 6] = [
        "api key",
        "api-key",
        "apikey",
        "access key",
        "token",
        "secret key",
    ];
    const OTHERS: [&str; 8] = [
        "account", "url", "endpoint", "code", "region", "project", "username", "email",
    ];
    // "Command Code" is a provider's name, not a request for a code.
    let p = prompt
        .to_ascii_lowercase()
        .replace("command code", "command");
    let word_id = p
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|w| w == "id");
    KEYS.iter().any(|k| p.contains(k)) && !OTHERS.iter().any(|o| p.contains(o)) && !word_id
}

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

    let (activity_tx, mut activity) = watch::channel(0u64);
    let out_lines = Arc::new(Mutex::new(Lines::default()));
    let err_lines = Arc::new(Mutex::new(Lines::default()));
    let out_task = tokio::spawn(pump(stdout, Arc::clone(&out_lines), Some(activity_tx)));
    let err_task = tokio::spawn(pump(stderr, Arc::clone(&err_lines), None));

    enum Ended {
        /// The child exited; `prompts` is how many prompts it had shown when
        /// the key was written (or when it exited, without a key prompt).
        Exited(std::process::ExitStatus, u32),
        /// The prompt was not a key prompt: nothing was written.
        Refused,
    }
    let session = async {
        // The key line is only read once the prompt is up: a line written
        // earlier is lost, and end of input first cancels the login.
        let first = tokio::select! {
            prompt = await_prompt(&out_lines, &mut activity) => Some(prompt),
            status = child.wait() => {
                let status = status.map_err(LoginError::Spawn)?;
                return Ok(Ended::Exited(status, lock(&out_lines).prompts));
            }
        };
        let shown = lock(&out_lines).prompts;
        match first.flatten() {
            Some(text) if is_key_prompt(&text) => {
                // The key is copied only into this buffer, wiped after the write.
                let mut line = Zeroizing::new(Vec::with_capacity(secret.len() + 1));
                line.extend_from_slice(secret.as_bytes());
                line.push(b'\n');
                // A write error means the child is gone: its exit says why.
                let _ = stdin.write_all(&line).await;
                let _ = stdin.flush().await;
                drop(stdin);
                let status = child.wait().await.map_err(LoginError::Spawn)?;
                Ok(Ended::Exited(status, shown))
            }
            Some(_) => {
                // Not a key prompt (an account id, a pasted code, ...): the
                // key must not be consumed as that field.
                drop(stdin);
                let _ = child.start_kill();
                let _ = child.wait().await;
                Ok(Ended::Refused)
            }
            None => {
                drop(stdin);
                let status = child.wait().await.map_err(LoginError::Spawn)?;
                Ok(Ended::Exited(status, shown))
            }
        }
    };
    let outcome = tokio::time::timeout(opts.timeout, session).await;
    let ended = match outcome {
        Ok(ended) => ended?,
        Err(_) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            out_task.abort();
            err_task.abort();
            return Err(timed_out(opts.timeout));
        }
    };
    let (status, prompts_at_write) = match ended {
        Ended::Refused => {
            out_task.abort();
            err_task.abort();
            return Err(LoginError::UnsupportedKeyPrompt);
        }
        Ended::Exited(status, shown) => (status, shown),
    };
    // Readers end at EOF; a grandchild holding the pipes must not hold us.
    let mut readers = (out_task, err_task);
    let drained = tokio::time::timeout(DRAIN, async {
        let _ = (&mut readers.0).await;
        let _ = (&mut readers.1).await;
    })
    .await;
    if drained.is_err() {
        readers.0.abort();
        readers.1.abort();
    }
    if status.success() {
        return Ok(());
    }
    if lock(&out_lines).prompts > prompts_at_write {
        return Err(LoginError::UnsupportedKeyPrompt);
    }
    let line = lock(&err_lines)
        .last_line()
        .or_else(|| lock(&out_lines).last_line())
        .map(Zeroizing::new);
    let message = match line {
        Some(line) => scrub(&line, secret),
        None => match status.code() {
            Some(code) => format!("omp login exited with status {code}"),
            None => "omp login was terminated by a signal".to_owned(),
        },
    };
    Err(LoginError::Rejected(message))
}

/// Waits until the line in progress on stdout is a prompt that stays put for
/// [`PROMPT_QUIET`] (a banner written in several writes is not one), and
/// returns its text. `None` when stdout ends first.
async fn await_prompt(lines: &Mutex<Lines>, activity: &mut watch::Receiver<u64>) -> Option<String> {
    loop {
        // Statement-scoped: a held watch guard would block the reader.
        let _ = *activity.borrow_and_update();
        let prompt = {
            let lines = lock(lines);
            lines.at_prompt().then(|| lines.partial_text())
        };
        match prompt {
            Some(text) => {
                tokio::select! {
                    changed = activity.changed() => {
                        if changed.is_err() {
                            return None;
                        }
                    }
                    () = tokio::time::sleep(PROMPT_QUIET) => return Some(text),
                }
            }
            None => {
                if activity.changed().await.is_err() {
                    return None;
                }
            }
        }
    }
}

/// Completed lines of one output stream, and the line in progress.
#[derive(Default)]
struct Lines {
    last: String,
    partial: Vec<u8>,
    /// Prompts seen so far: lines in progress that ended in `": "`.
    prompts: u32,
    in_prompt: bool,
}

impl Drop for Lines {
    /// omp may echo the key into what it writes.
    fn drop(&mut self) {
        self.last.zeroize();
        self.partial.zeroize();
    }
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

    fn partial_text(&self) -> String {
        String::from_utf8_lossy(&self.partial).trim().to_owned()
    }

    fn push(&mut self, chunk: &[u8]) {
        let new_line = chunk.contains(&b'\n');
        self.push_bytes(chunk);
        // A new prompt: the line in progress became one, or a line ended and
        // another prompt followed within the same read.
        let at_prompt = self.at_prompt();
        if at_prompt && (!self.in_prompt || new_line) {
            self.prompts += 1;
        }
        self.in_prompt = at_prompt;
    }

    fn push_bytes(&mut self, chunk: &[u8]) {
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

/// Reads a stream to its end into `lines`; `activity` counts the reads.
async fn pump(
    mut stream: impl AsyncRead + Unpin,
    lines: Arc<Mutex<Lines>>,
    activity: Option<watch::Sender<u64>>,
) {
    let mut buf = [0u8; 4096];
    loop {
        let n = match stream.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        lock(&lines).push(&buf[..n]);
        if let Some(activity) = &activity {
            activity.send_modify(|n| *n += 1);
        }
    }
}

/// Removes the key from `text`: whole, and any run of four or more of its
/// leading or trailing bytes, because omp masks a key in its messages as
/// `****` plus the last four. Works on byte ranges of `key` and `text`, so no
/// copy of the key, or of a part of it, is made. Bounded to [`MAX_MESSAGE`]
/// characters. Not covered: transformed echoes (percent-encoded, escaped,
/// re-cased, base64) and interior fragments of the key.
fn scrub(text: &str, key: &str) -> String {
    let (text, key) = (text.as_bytes(), key.as_bytes());
    let min = MIN_SCRUB.min(key.len());
    let mut out: Vec<u8> = Vec::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        let rest = &text[i..];
        let longest = (min..=key.len().min(rest.len())).rev().find(|&l| {
            l > 0 && (rest.starts_with(&key[..l]) || rest.starts_with(&key[key.len() - l..]))
        });
        match longest {
            Some(l) => {
                out.extend_from_slice(b"[redacted]");
                i += l;
            }
            None => {
                out.push(text[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out)
        .chars()
        .take(MAX_MESSAGE)
        .collect()
}

// ---- OAuth over RPC ----------------------------------------------------

/// Logs in with omp's RPC `login` command in a short-lived `rpc-ui` child:
/// each `open_url` request goes to `open_url(url, launch_url)`, and the call
/// resolves when omp reports the login done. `url` is the provider's
/// authorization page; `launch_url` (omp's `launchUrl`, checked on 19.7.1 for
/// anthropic and google-ai-ultra) is a local shortcut on this machine that
/// redirects to it, when omp offers one. The callback only ever sees `http`
/// and `https` URLs: omp's other schemes are dropped before it is called. Gives up after [`OAUTH_LOGIN_TIMEOUT`].
///
/// Prompts for an API key (flagged secret, or titled like a key) end the
/// login with [`LoginError::UnsupportedKeyPrompt`]; any other input prompt
/// with [`LoginError::InputRequired`]. Either dialog is cancelled so omp does
/// not wait on it.
pub async fn login_oauth(
    binary: &OmpBinary,
    profile: &ProfileDir,
    provider_id: &str,
    open_url: impl Fn(&str, Option<&str>),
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
    open_url: impl Fn(&str, Option<&str>),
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
    open_url: &impl Fn(&str, Option<&str>),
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
    open_url: &impl Fn(&str, Option<&str>),
) -> Option<LoginError> {
    if request.method == "open_url" {
        let field = |name: &str| {
            request
                .raw
                .get(name)
                .and_then(Value::as_str)
                .filter(|u| is_web_url(u))
        };
        // Only `http(s)` reaches the callback; anything else is dropped and
        // the login goes on.
        if let Some(url) = field("url") {
            open_url(url, field("launchUrl"));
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

fn is_web_url(url: &str) -> bool {
    let lower = url.get(..8).unwrap_or(url).to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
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
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicPtr, AtomicU8, Ordering};

    /// Reports whether the allocation at `WATCH` was all zero when freed.
    struct Probe;
    static WATCH: AtomicPtr<u8> = AtomicPtr::new(std::ptr::null_mut());
    static FREED: AtomicU8 = AtomicU8::new(0); // 1: zeroed, 2: not

    // SAFETY: forwards to `System`; only reads the block being freed.
    unsafe impl GlobalAlloc for Probe {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            unsafe { System.alloc(layout) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            if !ptr.is_null()
                && WATCH
                    .compare_exchange(
                        ptr,
                        std::ptr::null_mut(),
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    )
                    .is_ok()
            {
                let bytes = unsafe { std::slice::from_raw_parts(ptr, layout.size()) };
                FREED.store(
                    if bytes.iter().all(|b| *b == 0) { 1 } else { 2 },
                    Ordering::SeqCst,
                );
            }
            unsafe { System.dealloc(ptr, layout) }
        }
    }
    #[global_allocator]
    static ALLOC: Probe = Probe;

    #[test]
    fn dropping_a_secret_string_zeroises_its_memory_before_it_is_freed() {
        let mut key = String::with_capacity(64);
        key.push_str("sk-test-hunter2");
        WATCH.store(key.as_mut_ptr(), Ordering::SeqCst);
        FREED.store(0, Ordering::SeqCst);
        drop(SecretString::new(key));
        assert_eq!(
            FREED.load(Ordering::SeqCst),
            1,
            "freed with the key still in it"
        );
    }

    // A type is `Debug` (etc.) exactly when this call becomes ambiguous.
    trait AmbiguousIfImpl<A> {
        fn check() {}
    }
    impl<T: ?Sized> AmbiguousIfImpl<()> for T {}
    struct Is<T: ?Sized>(std::marker::PhantomData<T>);
    macro_rules! assert_not_impl {
        ($ty:ty, $tr:path) => {{
            #[allow(dead_code)]
            struct Invalid;
            impl<T: ?Sized + $tr> AmbiguousIfImpl<Invalid> for Is<T> {}
            let _ = <Is<$ty> as AmbiguousIfImpl<_>>::check;
        }};
    }

    #[test]
    fn a_secret_string_is_not_debug_display_or_clone() {
        assert_not_impl!(SecretString, std::fmt::Debug);
        assert_not_impl!(SecretString, std::fmt::Display);
        assert_not_impl!(SecretString, Clone);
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
    fn scrub_handles_short_and_multibyte_keys() {
        assert_eq!(scrub("a abc b", "abc"), "a [redacted] b");
        assert_eq!(scrub("clé: sécret!", "sécret"), "clé: [redacted]!");
        // Cutting through a multibyte character never panics.
        let _ = scrub("x \u{e9} y", "é-é-é-é");
    }

    #[test]
    fn scrub_keeps_unrelated_text() {
        assert_eq!(
            scrub("Unknown provider 'x'", "sk-test-hunter2"),
            "Unknown provider 'x'"
        );
    }

    #[test]
    fn key_prompts_are_told_from_other_fields() {
        let table = include_str!("../tests/fixtures/login_prompts.tsv");
        let mut rows = 0;
        for line in table
            .lines()
            .filter(|l| !l.starts_with('#') && !l.is_empty())
        {
            let mut cols = line.splitn(3, '\t');
            let (id, accepted, prompt) = (
                cols.next().unwrap(),
                cols.next().unwrap(),
                cols.next().unwrap(),
            );
            assert_eq!(is_key_prompt(prompt), accepted == "yes", "{id}: {prompt}");
            rows += 1;
        }
        assert!(rows > 30);
        assert!(!is_key_prompt("Paste your Account ID: "));
        assert!(!is_key_prompt("Get your key at: "));
        assert!(is_key_prompt("PASTE YOUR GEMINI API KEY: "));
        assert!(is_key_prompt("Paste the bearer Token: "));
        assert!(!is_key_prompt(
            "Enter your Cloudflare API token and account id: "
        ));
    }

    #[test]
    fn every_key_provider_has_a_prompt_that_is_accepted() {
        let table = include_str!("../tests/fixtures/login_prompts.tsv");
        for id in KEY_PROVIDERS {
            let row = table
                .lines()
                .find(|l| l.split('\t').next() == Some(id))
                .unwrap_or_else(|| panic!("{id} has no recorded prompt"));
            assert_eq!(row.split('\t').nth(1), Some("yes"), "{id}");
        }
        assert!(accepts_key("google") && !accepts_key("anthropic"));
    }
}
