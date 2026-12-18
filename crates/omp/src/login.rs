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
//! omp starts no RPC child while the profile has no model it can use
//! ([`ExitInfo::no_model`](crate::ExitInfo::no_model)): a new profile on a
//! computer without a local model server and without a provider key in the
//! environment. Nothing may be asked of omp then, so [`known_providers`]
//! lists the providers from a recorded table, keys go through `omp login`
//! as always (it needs no model), and [`login_browser`] runs the browser
//! sign-in through `omp login` too. No child is started with a stand-in
//! credential or model to get past omp's check.
//!
//! Every flow runs in its own short-lived omp child with the profile's
//! environment ([`ProfileDir::child_env`]) and an overall timeout, and kill it
//! when they end. The detached daemon an RPC child may start is shared with
//! the app's sessions and is stopped with them ([`crate::stop_daemon`]). None
//! of them sends a prompt to a model.

use std::ffi::OsString;
use std::io;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, watch};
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
/// The line `omp login` prints ahead of the page to sign in on.
const PAGE_HEADING: &str = "Open this URL in your browser:";
/// What `omp login` puts before its shortcut to that page.
const SHORTCUT_LABEL: &str = "Local shortcut (this machine only):";
/// How the prompt starts that `omp login` leaves open while it waits for the
/// browser: pasting the redirect address is its alternative to the callback.
const PASTE_PROMPT: &str = "Paste the address from your browser";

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
    /// omp has no model it can use, so its RPC mode does not start
    /// ([`ExitInfo::no_model`](crate::ExitInfo::no_model)); [`login_browser`]
    /// signs in through `omp login` then.
    #[error("omp has no model yet")]
    NoModel,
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
    let mut child = login_child(binary, profile, provider, &opts.parent_env)?;
    let mut group = LoginGroup::of(&child);
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");

    let (activity_tx, mut activity) = watch::channel(0u64);
    let out_lines = Arc::new(Mutex::new(Lines::default()));
    let err_lines = Arc::new(Mutex::new(Lines::default()));
    let mut pumps = Pumps(
        tokio::spawn(pump(stdout, Arc::clone(&out_lines), Some(activity_tx))),
        tokio::spawn(pump(stderr, Arc::clone(&err_lines), None)),
    );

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
            return Err(timed_out(opts.timeout));
        }
    };
    let (status, prompts_at_write) = match ended {
        Ended::Refused => return Err(LoginError::UnsupportedKeyPrompt),
        Ended::Exited(status, shown) => (status, shown),
    };
    drain(&mut pumps).await;
    if status.success() {
        group.disarm();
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
        None => exit_text(status),
    };
    Err(LoginError::Rejected(message))
}

/// Starts `omp login <provider>` with the profile's environment and piped
/// stdio; the child is killed when its handle is dropped.
fn login_child(
    binary: &OmpBinary,
    profile: &ProfileDir,
    provider: &str,
    parent_env: &[(OsString, OsString)],
) -> Result<Child, LoginError> {
    let mut command = Command::new(&binary.path);
    command
        .args(["login", provider])
        .env_clear()
        .envs(profile.child_env(parent_env.iter().cloned()))
        .current_dir(profile.root())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    command.spawn().map_err(LoginError::Spawn)
}

/// Ends the login child's process group. omp's `xdg-open` can leave the
/// user's browser in that group (measured: a stand-in opener survived
/// SIGKILL of `omp login`). A forced stop therefore kills the group, which
/// can close a browser omp just opened. A finished login disarms this.
struct LoginGroup(Option<u32>);

impl LoginGroup {
    fn of(child: &Child) -> Self {
        Self(child.id())
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for LoginGroup {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.0.and_then(|pid| i32::try_from(pid).ok())
            && pid > 1
        {
            unsafe {
                libc::killpg(pid, libc::SIGKILL);
            }
        }
    }
}

/// The two reader tasks of a login child, stdout and stderr. They end at
/// EOF, but a browser that inherited the pipes keeps them open: dropping
/// this, however the login ends, stops them.
struct Pumps(tokio::task::JoinHandle<()>, tokio::task::JoinHandle<()>);

impl Drop for Pumps {
    fn drop(&mut self) {
        self.0.abort();
        self.1.abort();
    }
}

/// Lets the readers of an exited child finish. They end at EOF; a grandchild
/// holding the pipes must not hold us: after [`DRAIN`] they are stopped.
async fn drain(pumps: &mut Pumps) {
    let drained = tokio::time::timeout(DRAIN, async {
        let _ = (&mut pumps.0).await;
        let _ = (&mut pumps.1).await;
    })
    .await;
    if drained.is_err() {
        pumps.0.abort();
        pumps.1.abort();
    }
}

fn exit_text(status: std::process::ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("omp login exited with status {code}"),
        None => "omp login was terminated by a signal".to_owned(),
    }
}

/// `text` without ANSI escape sequences (colours, mostly): `ESC [`, any
/// parameters, one final byte `@` to `~`; a lone `ESC` goes too. omp colours
/// what it writes to a terminal or when `FORCE_COLOR` is set, and the child
/// inherits the user's environment. Measured on omp 19.8.1: its failure
/// message on stderr is wrapped in colour codes under `FORCE_COLOR=1`, the
/// sign-in page on stdout is not.
fn strip_ansi(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains('\u{1b}') {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        if chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        }
    }
    std::borrow::Cow::Owned(out)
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

/// Told each completed line of a stream.
type LineHook = Box<dyn FnMut(&str) + Send>;

/// Completed lines of one output stream, and the line in progress.
#[derive(Default)]
struct Lines {
    last: String,
    partial: Vec<u8>,
    /// Prompts seen so far: lines in progress that ended in `": "`.
    prompts: u32,
    in_prompt: bool,
    /// Told every completed line, trimmed (blank ones too).
    on_line: Option<LineHook>,
}

impl Drop for Lines {
    /// omp may echo the key into what it writes.
    fn drop(&mut self) {
        self.last.zeroize();
        self.partial.zeroize();
    }
}

impl Lines {
    /// The last non-empty line, complete or not, without colour codes.
    fn last_line(&self) -> Option<String> {
        let partial = String::from_utf8_lossy(&self.partial);
        let partial = strip_ansi(&partial);
        let partial = partial.trim();
        if !partial.is_empty() {
            return Some(partial.to_owned());
        }
        (!self.last.is_empty()).then(|| self.last.clone())
    }

    fn partial_text(&self) -> String {
        strip_ansi(&String::from_utf8_lossy(&self.partial))
            .trim()
            .to_owned()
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
                let line = strip_ansi(&line);
                let line = line.trim();
                if !line.is_empty() {
                    self.last = line.to_owned();
                }
                if let Some(on_line) = &mut self.on_line {
                    on_line(line);
                }
                self.partial.clear();
            }
        }
    }

    /// Whether the line in progress is a prompt: it ends in `": "`, perhaps
    /// followed by a colour reset.
    fn at_prompt(&self) -> bool {
        strip_ansi(&String::from_utf8_lossy(&self.partial)).ends_with(": ")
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
        other if other.no_model() => LoginError::NoModel,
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

// ---- Browser sign-in, with or without a model ----------------------------

/// A sign-in page a browser login reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignInPage<'a> {
    /// The provider's authorization page (`http` or `https`).
    pub url: &'a str,
    /// omp's shortcut on this machine that redirects to `url`, when it
    /// offers one.
    pub launch_url: Option<&'a str>,
    /// omp opened `url` in the system's browser itself: show the page, do
    /// not open it a second time. `false` leaves opening to the caller.
    pub opened: bool,
}

/// Signs in through the browser, whether or not the profile has a model.
///
/// With a model this is [`login_oauth`]: `on_page` gets each page with
/// `opened: false` and opens it. Without one omp's RPC mode does not start
/// ([`LoginError::NoModel`]), and the login runs as `omp login <provider>`,
/// the terminal counterpart of the RPC command, in a short-lived child with
/// the profile's environment. Checked on omp 19.8.1 (anthropic, openai-codex,
/// openrouter, google-ai-ultra): that command prints the page (and a local
/// shortcut to it), opens the page in the system's browser itself
/// (`xdg-open`, `open`, or PowerShell's `Start-Process`; there is no switch
/// for that), listens on a loopback port for the browser's redirect and
/// exits with status 0 once signed in; end of input cancels it. Nothing is
/// ever written to its stdin, which is only held open. `on_page` then gets
/// the page with `opened: true`.
///
/// A question `omp login` asks before it names a page, or any after it
/// other than its offer to paste the redirect address, ends the login as it
/// does over RPC: [`LoginError::UnsupportedKeyPrompt`] for a key,
/// [`LoginError::InputRequired`] otherwise. Gives up after
/// [`OAUTH_LOGIN_TIMEOUT`], both attempts together.
pub async fn login_browser(
    binary: &OmpBinary,
    profile: &ProfileDir,
    provider_id: &str,
    on_page: impl Fn(SignInPage<'_>),
) -> Result<(), LoginError> {
    login_browser_opts(
        binary,
        profile,
        provider_id,
        on_page,
        &LoginOptions::for_oauth(),
    )
    .await
}

/// [`login_browser`] with explicit timeout and environment.
pub async fn login_browser_opts(
    binary: &OmpBinary,
    profile: &ProfileDir,
    provider_id: &str,
    on_page: impl Fn(SignInPage<'_>),
    opts: &LoginOptions,
) -> Result<(), LoginError> {
    let started = Instant::now();
    let page = |opened| {
        let on_page = &on_page;
        move |url: &str, launch_url: Option<&str>| {
            on_page(SignInPage {
                url,
                launch_url,
                opened,
            })
        }
    };
    let over_rpc = login_oauth_opts(binary, profile, provider_id, page(false), opts).await;
    let Err(LoginError::NoModel) = over_rpc else {
        return over_rpc;
    };
    let left = opts.timeout.saturating_sub(started.elapsed());
    login_in_terminal(binary, profile, provider_id, page(true), opts, left).await
}

/// The browser sign-in of `omp login <provider>`; see [`login_browser`].
/// `left` is what remains of `opts.timeout`.
async fn login_in_terminal(
    binary: &OmpBinary,
    profile: &ProfileDir,
    provider_id: &str,
    on_url: impl Fn(&str, Option<&str>),
    opts: &LoginOptions,
    left: Duration,
) -> Result<(), LoginError> {
    let mut child = login_child(binary, profile, provider_id, &opts.parent_env)?;
    let mut group = LoginGroup::of(&child);
    // Held open and never written: end of input cancels omp's login.
    let _stdin = child.stdin.take();
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");

    let (found, mut pages) = mpsc::unbounded_channel::<(String, Option<String>)>();
    let mut scan = PageScan::default();
    let mut lines = Lines::default();
    lines.on_line = Some(Box::new(move |line| {
        if let Some(page) = scan.line(line) {
            let _ = found.send(page);
        }
    }));
    let (activity_tx, mut activity) = watch::channel(0u64);
    let out_lines = Arc::new(Mutex::new(lines));
    let err_lines = Arc::new(Mutex::new(Lines::default()));
    let mut pumps = Pumps(
        tokio::spawn(pump(stdout, Arc::clone(&out_lines), Some(activity_tx))),
        tokio::spawn(pump(stderr, Arc::clone(&err_lines), None)),
    );

    enum Ended {
        Exited(std::process::ExitStatus),
        /// omp asks for input this client does not give: the prompt.
        Asked(String),
    }
    let session = async {
        let mut announced = false;
        let mut watching = true;
        loop {
            tokio::select! {
                Some((url, launch)) = pages.recv() => {
                    announced = true;
                    on_url(&url, launch.as_deref());
                }
                prompt = await_prompt(&out_lines, &mut activity), if watching => {
                    // The page omp printed ahead of the prompt comes first.
                    while let Ok((url, launch)) = pages.try_recv() {
                        announced = true;
                        on_url(&url, launch.as_deref());
                    }
                    match prompt {
                        Some(text) if !(announced && text.starts_with(PASTE_PROMPT)) => {
                            return Ok(Ended::Asked(text));
                        }
                        // omp waits for the browser, or stdout ended: its
                        // exit is what is left to wait for.
                        _ => watching = false,
                    }
                }
                status = child.wait() => {
                    return status.map(Ended::Exited).map_err(LoginError::Spawn);
                }
            }
        }
    };
    let stop = async |child: &mut Child| {
        let _ = child.start_kill();
        let _ = child.wait().await;
    };
    let status = match tokio::time::timeout(left, session).await {
        Ok(Ok(Ended::Exited(status))) => status,
        Ok(Ok(Ended::Asked(prompt))) => {
            stop(&mut child).await;
            return Err(if is_key_prompt(&prompt) || looks_like_a_key(&prompt) {
                LoginError::UnsupportedKeyPrompt
            } else {
                LoginError::InputRequired(
                    prompt
                        .trim_end_matches(':')
                        .trim_end()
                        .chars()
                        .take(MAX_MESSAGE)
                        .collect(),
                )
            });
        }
        Ok(Err(error)) => return Err(error),
        Err(_) => {
            stop(&mut child).await;
            return Err(timed_out(opts.timeout));
        }
    };
    drain(&mut pumps).await;
    // A page printed just before the exit.
    while let Ok((url, launch)) = pages.try_recv() {
        on_url(&url, launch.as_deref());
    }
    if status.success() {
        group.disarm();
        return Ok(());
    }
    let line = lock(&err_lines)
        .last_line()
        .or_else(|| lock(&out_lines).last_line());
    Err(LoginError::Rejected(match line {
        Some(line) => line.chars().take(MAX_MESSAGE).collect(),
        None => exit_text(status),
    }))
}

/// Reads the sign-in page out of what `omp login` prints (checked on omp
/// 19.8.1): the line [`PAGE_HEADING`], the URL on the next line and, when omp
/// offers a shortcut, [`SHORTCUT_LABEL`] and its URL on the line after. Only
/// `http` and `https` URLs count.
#[derive(Default)]
enum PageScan {
    #[default]
    Idle,
    /// The heading was the last line.
    Heading,
    /// The page; the next line may hold its shortcut.
    Page(String),
}

impl PageScan {
    /// Takes one printed line, trimmed. Returns the page it completes, with
    /// its shortcut if it has one.
    fn line(&mut self, line: &str) -> Option<(String, Option<String>)> {
        let line = strip_ansi(line);
        let line = line.trim();
        match std::mem::take(self) {
            PageScan::Page(url) => {
                let launch = line
                    .strip_prefix(SHORTCUT_LABEL)
                    .map(str::trim)
                    .filter(|shortcut| is_web_url(shortcut))
                    .map(str::to_owned);
                return Some((url, launch));
            }
            PageScan::Heading if is_web_url(line) => *self = PageScan::Page(line.to_owned()),
            _ if line == PAGE_HEADING => *self = PageScan::Heading,
            _ => {}
        }
        None
    }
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

/// The providers `omp login` knows, for a profile omp cannot be asked about:
/// [`providers`] needs an RPC child, and omp starts none without a model
/// ([`ExitInfo::no_model`](crate::ExitInfo::no_model)). The ids and names are
/// the `get_login_providers` answer of omp 19.8.1, kept in
/// `login_providers.tsv`. None is marked signed in: only omp can tell, and
/// the list is replaced by omp's own as soon as the profile has a model.
pub fn known_providers() -> Vec<ProviderInfo> {
    include_str!("login_providers.tsv")
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| {
            let (id, name) = line.split_once('\t')?;
            Some(ProviderInfo {
                id: id.to_owned(),
                name: name.to_owned(),
                available: true,
                authenticated: false,
            })
        })
        .collect()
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

    /// The pages in `printed`, fed line by line as `Lines` hands them over.
    fn pages(printed: &str) -> Vec<(String, Option<String>)> {
        let mut scan = PageScan::default();
        printed
            .lines()
            .filter_map(|line| scan.line(line.trim()))
            .collect()
    }

    #[test]
    fn the_sign_in_page_is_read_from_what_omp_login_prints() {
        // As omp 19.8.1 prints a browser login, the URL shortened.
        let printed = "\nOpen this URL in your browser:\n\
            https://auth.example/authorize?client_id=x&state=y\n\
            Local shortcut (this machine only): http://localhost:54545/launch\n\
            Complete login in your browser.\n\n\
            Waiting for you to finish in the browser\u{2026}\n";
        assert_eq!(
            pages(printed),
            [(
                "https://auth.example/authorize?client_id=x&state=y".to_owned(),
                Some("http://localhost:54545/launch".to_owned())
            )]
        );
        // Without a shortcut the page is complete at the next line.
        assert_eq!(
            pages("Open this URL in your browser:\nhttps://auth.example/a\n\n"),
            [("https://auth.example/a".to_owned(), None)]
        );
        // Only web URLs count, and only on the line after the heading.
        assert!(pages("Open this URL in your browser:\nfile:///etc/passwd\n\n").is_empty());
        assert!(
            pages("See https://example.invalid/docs\nhttps://example.invalid/x\n\n").is_empty()
        );
        assert_eq!(
            pages(
                "Open this URL in your browser:\nhttps://auth.example/a\n\
                 Local shortcut (this machine only): ms-settings:x\n"
            ),
            [("https://auth.example/a".to_owned(), None)]
        );
    }

    #[test]
    fn colour_codes_are_stripped_from_what_omp_prints() {
        assert_eq!(strip_ansi("plain"), "plain");
        assert_eq!(strip_ansi("\u{1b}[31mred\u{1b}[39m"), "red");
        assert_eq!(strip_ansi("a\u{1b}[1;38;5;12mb\u{1b}[0m: "), "ab: ");
        // A lone ESC and a sequence cut short do not swallow the text.
        assert_eq!(strip_ansi("a\u{1b}b"), "ab");
        assert_eq!(strip_ansi("é\u{1b}[31mé"), "éé");
        // The page is found in styled lines, and the prompt in a styled prompt.
        let printed = "\u{1b}[1mOpen this URL in your browser:\u{1b}[22m\n\
            \u{1b}[4mhttps://auth.example/a\u{1b}[24m\n\
            \u{1b}[2mLocal shortcut (this machine only): http://localhost:1/launch\u{1b}[22m\n";
        assert_eq!(
            pages(printed),
            [(
                "https://auth.example/a".to_owned(),
                Some("http://localhost:1/launch".to_owned())
            )]
        );
        let mut lines = Lines::default();
        lines.push(b"\x1b[36mPaste the address from your browser: \x1b[39m");
        assert!(lines.at_prompt());
        assert_eq!(lines.partial_text(), "Paste the address from your browser:");
    }

    #[tokio::test]
    async fn dropping_the_reader_guard_stops_readers_a_browser_holds_open() {
        let (keep_open, _never) = tokio::sync::oneshot::channel::<()>();
        let held = tokio::spawn(async move {
            // Stands for a reader whose pipe a browser keeps open.
            let _keep = keep_open;
            std::future::pending::<()>().await;
        });
        let watch = held.abort_handle();
        let pumps = Pumps(held, tokio::spawn(async {}));
        assert!(!watch.is_finished());
        drop(pumps);
        for _ in 0..100 {
            if watch.is_finished() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the reader outlived its guard");
    }
}
