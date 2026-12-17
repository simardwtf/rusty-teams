//! Integration tests against a real omp binary. Every test is skipped unless
//! `OMP_BIN` names the binary; the isolation test also needs `OMP_ISOLATION=1`
//! and `strace` on `PATH`. Run with
//! `OMP_BIN=$(which omp) cargo test -p omp --features fake-omp --test real_omp`.

#[path = "support/stub_provider.rs"]
mod stub_provider;

use omp::{Event, ProfileDir, RpcClient, SAFE_APPROVAL_MODE, SpawnConfig, UiAnswer};
use serde_json::Value;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use stub_provider::StubProvider;
use tokio::sync::mpsc::Receiver;

fn omp_bin() -> Option<PathBuf> {
    std::env::var_os("OMP_BIN").map(PathBuf::from)
}

macro_rules! require_omp {
    () => {
        match omp_bin() {
            Some(bin) => bin,
            None => {
                eprintln!("skipped: OMP_BIN is not set");
                return;
            }
        }
    };
}

/// A throwaway profile plus HOME and XDG_* directories, all under one temp dir.
struct Sandbox {
    dir: tempfile::TempDir,
    profile: ProfileDir,
}

impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for sub in [
            "home",
            "work",
            "xdg/config",
            "xdg/data",
            "xdg/cache",
            "xdg/state",
        ] {
            std::fs::create_dir_all(dir.path().join(sub)).unwrap();
        }
        let profile = ProfileDir::new(dir.path().join("profile"));
        profile.ensure().unwrap();
        Self { dir, profile }
    }

    fn work(&self) -> PathBuf {
        self.dir.path().join("work")
    }

    /// The child's whole environment: nothing of the parent's but `PATH`.
    fn env(&self) -> Vec<(OsString, OsString)> {
        let p = self.dir.path();
        let parent = [
            ("PATH", OsString::from("/usr/bin:/bin")),
            ("HOME", p.join("home").into()),
            ("XDG_CONFIG_HOME", p.join("xdg/config").into()),
            ("XDG_DATA_HOME", p.join("xdg/data").into()),
            ("XDG_CACHE_HOME", p.join("xdg/cache").into()),
            ("XDG_STATE_HOME", p.join("xdg/state").into()),
            ("STUB_API_KEY", "stub-key".into()),
        ];
        self.profile
            .child_env(parent.into_iter().map(|(k, v)| (k.into(), v)))
    }

    fn config(&self, bin: &Path, extra_args: &[&str]) -> SpawnConfig {
        let mut args: Vec<OsString> = vec!["--mode".into(), "rpc-ui".into()];
        args.extend(extra_args.iter().map(OsString::from));
        SpawnConfig {
            binary: bin.to_path_buf(),
            args,
            env: self.env(),
            cwd: self.work(),
            ..SpawnConfig::default()
        }
    }

    /// Declares provider `stub` (model `stub-model`) at `base_url`.
    fn write_stub_models(&self, base_url: &str) {
        let yml = format!(
            "providers:\n  stub:\n    baseUrl: {base_url}\n    apiKey: STUB_API_KEY\n    api: openai-completions\n    models:\n      - id: stub-model\n        name: Stub\n        reasoning: false\n        input: [text]\n        contextWindow: 32000\n        maxTokens: 4096\n"
        );
        std::fs::write(self.profile.agent_dir().join("models.yml"), yml).unwrap();
    }

    fn omp(&self, bin: &Path, args: &[&str]) -> std::process::Output {
        let mut cmd = Command::new(bin);
        cmd.args(args)
            .env_clear()
            .envs(self.env())
            .current_dir(self.work());
        cmd.output().unwrap()
    }
}

async fn next_event(events: &mut Receiver<Event>, within: Duration) -> Event {
    tokio::time::timeout(within, events.recv())
        .await
        .expect("timed out waiting for an event")
        .expect("event stream ended")
}

#[tokio::test]
async fn real_ready_state_and_providers() {
    let bin = require_omp!();
    let sb = Sandbox::new();
    let (client, _events) = RpcClient::spawn(sb.config(&bin, &[])).await.unwrap();
    let state = client.request("get_state", Value::Null).await.unwrap();
    assert!(state.get("sessionId").is_some(), "get_state: {state}");
    let providers = client
        .request("get_login_providers", Value::Null)
        .await
        .unwrap();
    assert!(!providers.is_null(), "get_login_providers returned nothing");
    client.close(Duration::from_secs(2)).await;
}

#[test]
fn real_config_round_trip() {
    let bin = require_omp!();
    let sb = Sandbox::new();
    let out = sb.omp(&bin, &["config", "list", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let keys: Value = serde_json::from_slice(&out.stdout).unwrap();
    let count = keys.as_object().expect("config list is an object").len();
    assert!(count > 600, "only {count} config keys");
    let out = sb.omp(&bin, &["config", "get", "tools.approvalMode"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        SAFE_APPROVAL_MODE
    );
}

/// Waits for the approval request of the scripted `bash` call. Returns its
/// id and options; answers nothing.
async fn approval_request(events: &mut Receiver<Event>) -> omp::UiRequest {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match next_event(events, left).await {
            Event::UiRequest(req) if req.approval => return req,
            Event::PromptResult { status, error, .. } => {
                panic!("prompt ended ({status:?}, {error:?}) before any approval request")
            }
            Event::Exited(info) => panic!("omp exited: {info:?}"),
            _ => {}
        }
    }
}

async fn wait_prompt_done(events: &mut Receiver<Event>) {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match next_event(events, left).await {
            Event::PromptResult { .. } => return,
            Event::Exited(info) => panic!("omp exited: {info:?}"),
            _ => {}
        }
    }
}

/// Runs one prompt whose scripted `bash` call touches a marker file, answers
/// the approval request with `answer`, and returns whether the marker exists.
async fn run_bash_prompt(bin: &Path, allow: bool) -> bool {
    let sb = Sandbox::new();
    let marker = sb.work().join("marker");
    let stub = StubProvider::start(&format!("touch '{}'", marker.display()));
    sb.write_stub_models(&stub.base_url());
    let (client, mut events) = RpcClient::spawn(sb.config(bin, &["--model", "stub/stub-model"]))
        .await
        .unwrap();
    client.prompt("create the marker", None).await.unwrap();

    let req = approval_request(&mut events).await;
    assert!(req.expects_answer());
    assert!(
        !marker.exists(),
        "the command ran before the approval was answered"
    );
    // Give a command that ignored the dialog time to run.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        !marker.exists(),
        "the command ran while approval was pending"
    );

    let choice = req
        .options
        .iter()
        .find(|o| {
            let o = o.to_lowercase();
            if allow {
                o.starts_with("allow") || o.starts_with("approve") || o.starts_with("yes")
            } else {
                o.starts_with("deny") || o.starts_with("reject") || o.starts_with("no")
            }
        })
        .unwrap_or_else(|| panic!("no matching option in {:?}", req.options))
        .clone();
    client
        .answer_ui(&req.id, UiAnswer::Value(choice))
        .await
        .unwrap();
    wait_prompt_done(&mut events).await;
    let exists = marker.exists();
    assert!(
        stub.requests()
            .iter()
            .any(|r| r.contains("chat/completions")),
        "omp never called the stub: {:?}",
        stub.requests()
    );
    client.close(Duration::from_secs(2)).await;
    exists
}

#[tokio::test]
async fn approval_blocks_bash_until_answered() {
    let bin = require_omp!();
    assert!(
        run_bash_prompt(&bin, true).await,
        "allow did not run the command"
    );
    assert!(!run_bash_prompt(&bin, false).await, "deny ran the command");
}

/// Strace lines whose first quoted path is `home` or below it, minus lines
/// naming exactly one of the `allowed` paths.
fn real_home_accesses<'a>(trace: &'a [String], home: &str, allowed: &[&str]) -> Vec<&'a str> {
    let below = format!("{home}/");
    trace
        .iter()
        .filter_map(|l| {
            let start = l.find('"')? + 1;
            let end = start + l[start..].find('"')?;
            let path = &l[start..end];
            ((path == home || path.starts_with(&below)) && !allowed.contains(&path))
                .then_some(l.as_str())
        })
        .collect()
}

fn strace_available() -> bool {
    Command::new("strace").arg("-V").output().is_ok()
}

fn isolation_enabled() -> bool {
    if std::env::var_os("OMP_ISOLATION").is_none_or(|v| v != "1") {
        eprintln!("skipped: OMP_ISOLATION=1 is not set");
        return false;
    }
    if !strace_available() {
        eprintln!("skipped: strace is not on PATH");
        return false;
    }
    true
}

const STRACE_SYSCALLS: &str = "trace=openat,open,stat,statx,access,connect";

/// Negative control: a command that opens a file under the real home must be
/// reported by the same filter the isolation test uses.
#[test]
fn isolation_checker_catches_a_real_home_open() {
    if !isolation_enabled() {
        return;
    }
    let home = std::env::var("HOME").expect("HOME");
    let target = format!("{home}/.profile");
    if !Path::new(&target).exists() {
        eprintln!("skipped: {target} does not exist");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("strace.txt");
    let status = Command::new("strace")
        .args(["-f", "-qq", "-s", "300", "-e", STRACE_SYSCALLS, "-o"])
        .arg(&out)
        .args(["head", "-c1", &target])
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
    let trace: Vec<String> = std::fs::read_to_string(&out)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    let hits = real_home_accesses(&trace, &home, &[]);
    assert!(
        hits.iter().any(|l| l.contains(&target)),
        "the checker did not report {target}: {hits:?}"
    );
}

#[test]
fn isolation_reads_nothing_from_real_home() {
    let bin = require_omp!();
    if !isolation_enabled() {
        return;
    }
    let real_home = std::env::var("HOME").expect("HOME");
    let bin = bin.canonicalize().unwrap();
    let sb = Sandbox::new();
    let strace_out = sb.dir.path().join("strace.txt");

    let mut cmd = Command::new("strace");
    cmd.args(["-f", "-qq", "-s", "300", "-e", STRACE_SYSCALLS, "-o"])
        .arg(&strace_out)
        .arg(&bin)
        .args(["--mode", "rpc-ui"])
        .env_clear()
        .envs(sb.env())
        .current_dir(sb.work())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().unwrap();
    {
        use std::io::Write;
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, r#"{{"type":"get_state","id":"iso-1"}}"#).unwrap();
        stdin.flush().unwrap();
    }
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::BufRead;
        for line in std::io::BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
        {
            if line.contains(r#""id":"iso-1""#) {
                let _ = tx.send(line);
                break;
            }
        }
    });
    let response = rx.recv_timeout(Duration::from_secs(120));
    drop(child.stdin.take());
    let _ = child.kill();
    let _ = child.wait();
    let response = response.expect("no get_state response under strace");
    let frame: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(frame["success"], true, "{response}");

    let model = &frame["data"]["model"];
    let trace: Vec<String> = std::fs::read_to_string(&strace_out)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    let loopback: Vec<&str> = trace
        .iter()
        .filter(|l| l.contains("connect(") && l.contains("127.0.0.1"))
        .map(String::as_str)
        .collect();
    eprintln!(
        "empty-profile model: provider={} id={} baseUrl={}; loopback connect calls: {}",
        model["provider"],
        model["id"],
        model["baseUrl"],
        loopback.len()
    );
    for l in &loopback {
        eprintln!("  {l}");
    }

    let omp_path = bin.to_string_lossy().into_owned();
    let offenders = real_home_accesses(&trace, &real_home, &[&omp_path]);
    assert!(
        offenders.is_empty(),
        "omp touched the real home ({} accesses, binary {omp_path} excluded):\n{}",
        offenders.len(),
        offenders.join("\n")
    );
}
