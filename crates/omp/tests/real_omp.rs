//! Integration tests against a real omp binary. Every test is skipped unless
//! `OMP_BIN` names the binary; the isolation test also needs `OMP_ISOLATION=1`
//! and `strace` on `PATH`. Run with
//! `OMP_BIN=$(which omp) cargo test -p omp --features fake-omp --test real_omp`.
//!
//! omp starts no child on a profile without a model, and a new profile has
//! one only where a local model server listens. So every sandbox declares
//! the stub provider (`support/stub_provider.rs`) as its model: the tests
//! pass with nothing else on the machine, also in a network namespace that
//! has only its own loopback
//! (`unshare -rn sh -c 'ip link set lo up; exec cargo test ...'`).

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
    bin: PathBuf,
    /// The profile's model until a test declares its own: a child starts
    /// with it, and whatever omp sends a model is on record here.
    stub: StubProvider,
}

impl Drop for Sandbox {
    /// Also runs on panic: omp leaves a detached daemon per config root.
    fn drop(&mut self) {
        self.stop_daemon();
    }
}

impl Sandbox {
    fn new(bin: &Path) -> Self {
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
        let sandbox = Self {
            dir,
            profile,
            bin: bin.to_path_buf(),
            stub: StubProvider::start("true"),
        };
        sandbox.write_stub_models(&sandbox.stub.base_url());
        sandbox
    }

    /// The prompts omp sent this sandbox's stub model.
    fn prompts(&self) -> Vec<String> {
        self.stub
            .requests()
            .into_iter()
            .filter(|request| request.contains("chat/completions"))
            .collect()
    }

    /// Stops this sandbox's omp daemon (on its own thread and runtime, so it
    /// also works inside a tokio test).
    fn stop_daemon(&self) {
        let binary = omp::OmpBinary {
            path: self.bin.clone(),
            version: omp::Version {
                major: 19,
                minor: 7,
                patch: 1,
            },
        };
        let profile = self.profile.clone();
        let result = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(omp::stop_daemon(&binary, &profile))
        })
        .join();
        if !matches!(result, Ok(Ok(()))) {
            eprintln!("could not stop the omp daemon: {result:?}");
        }
    }

    /// Ends whatever still runs with this sandbox's profile and waits until
    /// it is gone. An omp that outlives its test (strace was killed, its
    /// tracee goes on until it has read the end of its input) would write
    /// its log under the config root after that was cleaned up.
    fn end_processes(&self) {
        let agent = self.profile.agent_dir();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let pids = processes_for(&agent, None);
            if pids.is_empty() {
                return;
            }
            if Instant::now() >= deadline {
                eprintln!("still running with the sandbox's profile: {pids:?}");
                return;
            }
            for pid in pids {
                let _ = Command::new("kill")
                    .args(["-KILL", &pid.to_string()])
                    .stderr(Stdio::null())
                    .status();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn work(&self) -> PathBuf {
        self.dir.path().join("work")
    }

    /// The child's whole environment: nothing of the parent's but `PATH`.
    /// The parent also names another omp profile and session folder, as a
    /// terminal that runs omp may: `child_env` must drop them, or every test
    /// here runs on a profile without the stub model.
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
            ("OMP_PROFILE", "elsewhere".into()),
            ("PI_PROFILE", "elsewhere".into()),
            ("PI_CODING_AGENT_SESSION_DIR", p.join("elsewhere").into()),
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
    let sb = Sandbox::new(&bin);
    let (client, _events) = RpcClient::spawn(sb.config(&bin, &[])).await.unwrap();
    let state = client.request("get_state", Value::Null).await.unwrap();
    assert!(state.get("sessionId").is_some(), "get_state: {state}");
    let providers = client
        .request("get_login_providers", Value::Null)
        .await
        .unwrap();
    assert!(!providers.is_null(), "get_login_providers returned nothing");
    // An alarm, not a rule of the code: the table used while omp cannot be
    // asked (a profile without a model) names nothing this omp does not
    // know. It is a recording of one omp version.
    let live = omp::providers(&client).await.unwrap();
    let unknown: Vec<String> = omp::known_providers()
        .into_iter()
        .filter(|known| !live.iter().any(|p| p.id == known.id))
        .map(|known| known.id)
        .collect();
    assert!(
        unknown.is_empty(),
        "crates/omp/src/login_providers.tsv is a recording of omp 19.8.1 and names providers \
         the installed omp does not have: {unknown:?}. Record the table again from the \
         installed omp (the command is in the file's first lines); nothing else is wrong."
    );
    let missing = live.len() - omp::known_providers().len();
    if missing > 0 {
        eprintln!("login_providers.tsv lacks {missing} providers of this omp");
    }
    client.close(Duration::from_secs(2)).await;
    // A child that only answers questions never prompts the model.
    assert!(
        sb.prompts().is_empty(),
        "omp prompted the model: {:?}",
        sb.prompts()
    );
}

/// A custom provider's key is refused under a variable omp reads itself
/// (`models::reserved_variable`). The table is a recording of the
/// "Environment Variables" of `omp --help`: a variable a newer omp lists and
/// the table lacks fails this.
#[test]
fn every_variable_omp_documents_is_reserved_for_custom_keys() {
    let bin = require_omp!();
    let sb = Sandbox::new(&bin);
    let out = sb.omp(&bin, &["--help"]);
    let help = String::from_utf8_lossy(&out.stdout);
    let names: Vec<&str> = help
        .lines()
        .filter_map(|line| {
            let (name, rest) = line.strip_prefix("  ")?.split_once(' ')?;
            let named = name.len() > 3
                && name
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
            (named && rest.trim_start().starts_with("- ")).then_some(name)
        })
        .collect();
    assert!(
        names.contains(&"OPENAI_API_KEY") && names.len() > 20,
        "omp --help no longer lists its variables this way: {names:?}"
    );
    let free: Vec<&&str> = names
        .iter()
        .filter(|name| !omp::models::reserved_variable(name))
        .collect();
    assert!(
        free.is_empty(),
        "add to the table of omp's variables: {free:?}"
    );
}

/// Pids of the processes whose environment names `agent_dir`; with `arg`,
/// only those with that argument on their command line.
fn processes_for(agent_dir: &Path, arg: Option<&str>) -> Vec<u32> {
    let want = format!("PI_CODING_AGENT_DIR={}", agent_dir.display());
    std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(|e| {
            let pid: u32 = e.file_name().to_str()?.parse().ok()?;
            if let Some(arg) = arg {
                let cmd = std::fs::read(e.path().join("cmdline")).ok()?;
                if !cmd.split(|b| *b == 0).any(|a| a == arg.as_bytes()) {
                    return None;
                }
            }
            let env = std::fs::read(e.path().join("environ")).ok()?;
            env.split(|b| *b == 0)
                .any(|v| v == want.as_bytes())
                .then_some(pid)
        })
        .collect()
}

/// Pids of `omp __omp_worker_daemon` processes whose environment names `agent_dir`.
fn daemons_for(agent_dir: &Path) -> Vec<u32> {
    processes_for(agent_dir, Some("__omp_worker_daemon"))
}

#[tokio::test]
async fn stop_daemon_ends_the_daemon_a_child_left_behind() {
    let bin = require_omp!();
    let sb = Sandbox::new(&bin);
    let (client, _events) = RpcClient::spawn(sb.config(&bin, &[])).await.unwrap();
    client.request("get_state", Value::Null).await.unwrap();
    // omp starts the daemon some time after startup; wait for it while the
    // child is alive, then let the child go: the daemon must outlive it.
    let agent = sb.profile.agent_dir();
    let deadline = Instant::now() + Duration::from_secs(30);
    while daemons_for(&agent).is_empty() {
        assert!(Instant::now() < deadline, "no omp daemon appeared");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    client.close(Duration::from_secs(2)).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !daemons_for(&agent).is_empty(),
        "the daemon died with its child"
    );
    let binary = omp::OmpBinary {
        path: bin.clone(),
        version: omp::Version {
            major: 19,
            minor: 7,
            patch: 1,
        },
    };
    omp::stop_daemon(&binary, &sb.profile).await.unwrap();
    assert!(
        daemons_for(&agent).is_empty(),
        "the daemon is still running"
    );
}

#[test]
fn real_config_round_trip() {
    let bin = require_omp!();
    let sb = Sandbox::new(&bin);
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
    let sb = Sandbox::new(bin);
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

/// omp 19.8.2 and 19.7.1 label the session-wide bash answer
/// "Approve bash for this session". The card withholds that answer by the
/// word "session". A rename or a translation fails this.
#[tokio::test]
async fn a_tool_approval_labels_the_session_grant_in_english() {
    let bin = require_omp!();
    let sb = Sandbox::new(&bin);
    let stub = StubProvider::start("true");
    sb.write_stub_models(&stub.base_url());
    let (client, mut events) = RpcClient::spawn(sb.config(&bin, &["--model", "stub/stub-model"]))
        .await
        .unwrap();
    client.prompt("run it", None).await.unwrap();
    let req = approval_request(&mut events).await;
    let labels = req.options.join(" | ").to_ascii_lowercase();
    assert!(
        labels.contains("session"),
        "the card matches the English word session; omp's labels are {:?}",
        req.options
    );
    assert!(
        req.options
            .iter()
            .any(|o| o.to_ascii_lowercase().starts_with("deny")
                || o.to_ascii_lowercase().starts_with("reject")),
        "{:?}",
        req.options
    );
    client.close(Duration::from_secs(2)).await;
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

/// Starts a session whose scripted `bash` call runs `command`, approves it,
/// and waits until a `sleep 300` of the sandbox runs. The client and its
/// events, and the stub (keep it alive).
async fn run_sleep(
    sb: &Sandbox,
    bin: &Path,
    command: &str,
) -> (RpcClient, Receiver<Event>, StubProvider) {
    let stub = StubProvider::start(command);
    sb.write_stub_models(&stub.base_url());
    let (client, mut events) = RpcClient::spawn(sb.config(bin, &["--model", "stub/stub-model"]))
        .await
        .unwrap();
    client.prompt("start the sleep", None).await.unwrap();
    let req = approval_request(&mut events).await;
    let approve = req
        .options
        .iter()
        .find(|o| o.to_lowercase().starts_with("approve"))
        .unwrap_or_else(|| panic!("no Approve in {:?}", req.options))
        .clone();
    client
        .answer_ui(&req.id, UiAnswer::Value(approve))
        .await
        .unwrap();
    let agent = sb.profile.agent_dir();
    let deadline = Instant::now() + Duration::from_secs(30);
    while processes_for(&agent, Some("300")).is_empty() {
        assert!(Instant::now() < deadline, "the sleep never started");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    (client, events, stub)
}

/// Waits up to 5 s for the sandbox's `sleep 300` to be gone; kills what is
/// left (so a failure leaves nothing running) and returns it.
async fn sleeps_left(sb: &Sandbox) -> Vec<u32> {
    let agent = sb.profile.agent_dir();
    let deadline = Instant::now() + Duration::from_secs(5);
    let running = || -> Vec<u32> {
        processes_for(&agent, Some("300"))
            .into_iter()
            .filter(|pid| {
                std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
                    stat.rsplit_once(')')
                        .and_then(|(_, rest)| rest.trim_start().chars().next())
                        != Some('Z')
                })
            })
            .collect()
    };
    while !running().is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let left = running();
    for pid in &left {
        let _ = Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status();
    }
    left
}

/// omp 19.8.2 runs each command of its bash tool in a session of its own:
/// a command it put in the background outlives omp's own exit, and one in
/// the foreground outlives omp when omp is killed. Neither outlives the
/// child here.
#[tokio::test]
async fn a_closed_session_leaves_no_command_running() {
    let bin = require_omp!();
    let sb = Sandbox::new(&bin);
    let (client, mut events, _stub) = run_sleep(&sb, &bin, "/usr/bin/sleep 300 &").await;
    wait_prompt_done(&mut events).await;
    client.close(Duration::from_secs(5)).await;
    let left = sleeps_left(&sb).await;
    assert!(
        left.is_empty(),
        "the background command still runs: {left:?}"
    );
}

/// What keeps a session from being parked or evicted
/// ([`RpcClient::runs_commands`]), measured on omp 19.8.9: a command the
/// bash tool left in the background is a child of omp in a process group of
/// its own and counts; a stdio MCP server is a child of omp's daemon and
/// does not, or every idle session would hold its slot.
#[tokio::test]
async fn a_background_command_counts_as_running_and_a_daemon_helper_does_not() {
    let bin = require_omp!();
    let sb = Sandbox::new(&bin);
    std::fs::write(
        sb.profile.agent_dir().join("mcp.json"),
        r#"{"mcpServers":{"probe":{"command":"/usr/bin/sleep","args":["301"]}}}"#,
    )
    .unwrap();
    let (client, mut events, _stub) = run_sleep(&sb, &bin, "/usr/bin/sleep 300 &").await;
    wait_prompt_done(&mut events).await;
    let agent = sb.profile.agent_dir();
    let command = processes_for(&agent, Some("300"));
    let with_command = client.runs_commands().await;

    for pid in &command {
        let _ = Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status();
    }
    let left = sleeps_left(&sb).await;
    let helper = processes_for(&agent, Some("301"));
    let with_helper_only = client.runs_commands().await;
    client.close(Duration::from_secs(5)).await;
    sb.end_processes();

    assert_eq!(command.len(), 1, "the background command: {command:?}");
    assert!(with_command, "the background command was not seen");
    assert!(left.is_empty(), "the command survived SIGKILL: {left:?}");
    assert_eq!(helper.len(), 1, "the MCP stand-in: {helper:?}");
    assert!(
        !with_helper_only,
        "the daemon's helper counted as a command"
    );
}

#[tokio::test]
async fn a_killed_session_leaves_no_command_running() {
    let bin = require_omp!();
    let sb = Sandbox::new(&bin);
    let (client, mut events, _stub) = run_sleep(&sb, &bin, "/usr/bin/sleep 300").await;
    drop(client);
    while !matches!(
        next_event(&mut events, Duration::from_secs(20)).await,
        Event::Exited(_)
    ) {}
    let left = sleeps_left(&sb).await;
    assert!(
        left.is_empty(),
        "the running command outlived omp: {left:?}"
    );
}

/// The first example form of omp's `ask` tool prompt (omp 19.8.9).
const ASK_EXAMPLE: &str = r#"<form>
  <p>Sessions live in memory and are lost on restart.</p>
  <fieldset>
    <legend>Session store</legend>
    <label><input type="radio" name="store" value="sqlite" checked> SQLite: one file, no new service</label>
    <label><input type="radio" name="store" value="redis"> Redis: shared across instances, needs ops</label>
  </fieldset>
  <label>Session lifetime (days) <input type="number" name="ttl_days" value="30" min="1"></label>
</form>"#;

/// The `ask` tool's form reaches the host as it was written, and omp takes
/// the answer the card builds for it (`dialog_fields.rs` in the app): the
/// typed "Other" text as the radio group's value and the number as a JSON
/// number. What the model then reads names both.
#[tokio::test]
async fn the_ask_tools_form_arrives_whole_and_takes_other_text_and_a_number() {
    let bin = require_omp!();
    let sb = Sandbox::new(&bin);
    let stub = StubProvider::start_tool("ask", serde_json::json!({ "html": ASK_EXAMPLE }));
    sb.write_stub_models(&stub.base_url());
    let (client, mut events) = RpcClient::spawn(sb.config(&bin, &["--model", "stub/stub-model"]))
        .await
        .unwrap();
    client.prompt("ask me", None).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(90);
    let form = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match next_event(&mut events, left).await {
            Event::UiRequest(req) if req.method == "form" => break req,
            Event::UiRequest(req) if req.approval => panic!("ask needed an approval: {req:?}"),
            Event::PromptResult { status, error, .. } => {
                panic!("prompt ended ({status:?}, {error:?}) before the form")
            }
            Event::Exited(info) => panic!("omp exited: {info:?}"),
            _ => {}
        }
    };
    assert_eq!(form.raw["html"], ASK_EXAMPLE);
    assert!(form.title.is_none(), "the question is in the form only");

    let answer = serde_json::json!({ "store": "Postgres", "ttl_days": 14 });
    client
        .answer_ui(
            &form.id,
            UiAnswer::Data(answer.as_object().unwrap().clone()),
        )
        .await
        .unwrap();
    wait_prompt_done(&mut events).await;
    client.close(Duration::from_secs(2)).await;

    let told: Vec<String> = stub
        .bodies()
        .iter()
        .filter_map(|body| serde_json::from_str::<Value>(body).ok())
        .flat_map(|body| body["messages"].as_array().cloned().unwrap_or_default())
        .filter(|message| message["role"] == "tool")
        .map(|message| message["content"].to_string())
        .collect();
    let result = told.last().expect("omp sent the model no tool result");
    assert!(
        result.contains("Postgres") && result.contains(r#"\"ttl_days\": 14"#),
        "{result}"
    );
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

/// What a traced process did under an omp config root (`~/.omp`).
#[derive(Debug, Default)]
struct RootUse<'a> {
    /// Writes (open for write/create, mkdir, unlink, rename, ...) outside `natives/`.
    writes: Vec<&'a str>,
    /// Any access at all to `run/`, `logs/`, `debug/` or `agent/`.
    forbidden: Vec<&'a str>,
    /// Remaining accesses outside `natives/` (reads, stats of the root itself).
    other: Vec<&'a str>,
}

fn quoted_paths(line: &str) -> Vec<&str> {
    line.split('"').skip(1).step_by(2).collect()
}

fn is_write(line: &str) -> bool {
    let call = line.split_once(' ').map_or(line, |(_, rest)| rest);
    let name = call.split('(').next().unwrap_or("");
    if name.starts_with("open") {
        return ["O_WRONLY", "O_RDWR", "O_CREAT", "O_TRUNC"]
            .iter()
            .any(|f| line.contains(f));
    }
    [
        "mkdir", "unlink", "rmdir", "rename", "symlink", "link", "chmod", "truncate",
    ]
    .iter()
    .any(|p| name.starts_with(p))
}

/// Classifies every traced access under `root`; `natives/` is the only
/// subtree allowed to be written.
fn root_use<'a>(trace: &'a [String], root: &str) -> RootUse<'a> {
    let below = format!("{root}/");
    let mut out = RootUse::default();
    for line in trace {
        let rels: Vec<&str> = quoted_paths(line)
            .into_iter()
            .filter_map(|p| p.strip_prefix(&below))
            .collect();
        if rels.is_empty() || rels.iter().all(|r| r.starts_with("natives")) {
            continue;
        }
        if rels.iter().any(|r| {
            ["run", "logs", "debug", "agent"]
                .iter()
                .any(|d| *r == *d || r.starts_with(&format!("{d}/")))
        }) {
            out.forbidden.push(line);
        } else if is_write(line) {
            out.writes.push(line);
        } else {
            out.other.push(line);
        }
    }
    out
}

const STRACE_SYSCALLS: &str = "trace=openat,open,stat,statx,access,connect,mkdir,mkdirat,unlink,unlinkat,rmdir,rename,renameat,renameat2,symlink,link,chmod,truncate";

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

/// Runs `get_state` against omp under strace with exactly `env`, kills it,
/// and returns the response frame and the strace lines.
fn get_state_under_strace(
    bin: &Path,
    env: Vec<(OsString, OsString)>,
    cwd: &Path,
) -> (Value, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let strace_out = dir.path().join("strace.txt");
    let mut cmd = Command::new("strace");
    cmd.args(["-f", "-qq", "-s", "300", "-e", STRACE_SYSCALLS, "-o"])
        .arg(&strace_out)
        .arg(bin)
        .args(["--mode", "rpc-ui"])
        .env_clear()
        .envs(env)
        .current_dir(cwd)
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
    let trace = std::fs::read_to_string(&strace_out)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    (frame, trace)
}

#[test]
fn isolation_reads_nothing_from_real_home() {
    let bin = require_omp!();
    if !isolation_enabled() {
        return;
    }
    let real_home = std::env::var("HOME").expect("HOME");
    let bin = bin.canonicalize().unwrap();
    let sb = Sandbox::new(&bin);
    let (frame, trace) = get_state_under_strace(&bin, sb.env(), &sb.work());

    // The parent named another profile and session folder (see
    // `Sandbox::env`): the session is still the app profile's.
    let file = frame["data"]["sessionFile"].as_str().unwrap_or_default();
    assert!(
        Path::new(file).starts_with(sb.profile.sessions_dir()),
        "omp's session is outside the app's profile: {file:?} (want under {})",
        sb.profile.sessions_dir().display()
    );

    let model = &frame["data"]["model"];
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

/// Negative control for [`root_use`]: writes under `natives/` pass, any other
/// write and any touch of `run/` are reported.
#[test]
fn isolation_root_checker_flags_writes_outside_natives() {
    if !isolation_enabled() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("fake-omp-root");
    let r = root.display();
    let script = format!(
        "mkdir -p '{r}/natives/v1' '{r}/run' && touch '{r}/natives/v1/lib.node' '{r}/run/token' '{r}/stray' && cat '{r}/stray' >/dev/null"
    );
    let out = dir.path().join("strace.txt");
    let status = Command::new("strace")
        .args(["-f", "-qq", "-s", "300", "-e", STRACE_SYSCALLS, "-o"])
        .arg(&out)
        .args(["sh", "-c", &script])
        .status()
        .unwrap();
    assert!(status.success());
    let trace: Vec<String> = std::fs::read_to_string(&out)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    let used = root_use(&trace, &root.to_string_lossy());
    assert!(
        used.forbidden.iter().any(|l| l.contains("run/token")),
        "{used:?}"
    );
    assert!(used.writes.iter().any(|l| l.contains("/stray")), "{used:?}");
    assert!(
        used.writes
            .iter()
            .chain(&used.forbidden)
            .all(|l| !l.contains("lib.node")),
        "natives was flagged: {used:?}"
    );
}

/// What a test's omp leaves under a config root of the home it runs with.
/// Cleaned up when the guard goes, on every way out of the test, a failed
/// assertion included: the sandbox's daemon is stopped and whatever else
/// still runs with its profile is ended first, because they write there,
/// then the root is removed. A root that was there before the test is not
/// the test's: nothing of it is deleted.
struct OwnRoot<'a> {
    path: PathBuf,
    existed: bool,
    sandbox: Option<&'a Sandbox>,
}

impl<'a> OwnRoot<'a> {
    /// Call before anything can create `path`.
    fn watch(path: PathBuf, sandbox: Option<&'a Sandbox>) -> Self {
        // A dangling link counts as there.
        let existed = path.symlink_metadata().is_ok();
        Self {
            path,
            existed,
            sandbox,
        }
    }
}

impl Drop for OwnRoot<'_> {
    fn drop(&mut self) {
        if let Some(sandbox) = self.sandbox {
            sandbox.stop_daemon();
            sandbox.end_processes();
        }
        if !self.existed {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

#[test]
fn a_root_the_test_made_goes_on_every_way_out_and_one_that_was_there_stays() {
    let dir = tempfile::tempdir().unwrap();
    // Made during the test, which then fails.
    let made = dir.path().join("made");
    let failed = std::panic::catch_unwind(|| {
        let _root = OwnRoot::watch(made.clone(), None);
        std::fs::create_dir_all(made.join("debug")).unwrap();
        std::fs::write(made.join("debug/omp.log"), "log").unwrap();
        panic!("the test's assertion failed");
    });
    assert!(failed.is_err());
    assert!(!made.exists(), "left behind after a failed assertion");
    // And when the test passes.
    {
        let _root = OwnRoot::watch(made.clone(), None);
        std::fs::create_dir_all(made.join("logs")).unwrap();
    }
    assert!(!made.exists(), "left behind after a pass");

    // There before the test: kept, with what the test added to it.
    let old = dir.path().join("old");
    std::fs::create_dir_all(&old).unwrap();
    std::fs::write(old.join("token"), "the owner's").unwrap();
    {
        let _root = OwnRoot::watch(old.clone(), None);
        std::fs::write(old.join("added"), "by the test").unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(old.join("token")).unwrap(),
        "the owner's"
    );
}

/// Production layout: the REAL HOME, with `PI_CODING_AGENT_DIR` and
/// `PI_CONFIG_DIR` from `child_env`. Only `~/.omp/natives` may be written and
/// nothing of the terminal omp's `run/`, `logs/`, `debug/`, `agent/` may be
/// touched. Runs only `get_state`: it creates no session.
#[test]
fn production_env_leaves_the_terminal_omp_root_alone() {
    let bin = require_omp!();
    if !isolation_enabled() {
        return;
    }
    let real_home = std::env::var("HOME").expect("HOME");
    let bin = bin.canonicalize().unwrap();
    let sb = Sandbox::new(&bin);
    // omp puts its daemon, logs and debug files there. Declared after the
    // sandbox, so it goes first, whatever ends this test.
    let _own_root = OwnRoot::watch(
        Path::new(&real_home).join(omp::OMP_CONFIG_DIRNAME),
        Some(&sb),
    );
    let mut env: Vec<(OsString, OsString)> = sb
        .env()
        .into_iter()
        .filter(|(k, _)| {
            ![
                "HOME",
                "XDG_CONFIG_HOME",
                "XDG_DATA_HOME",
                "XDG_CACHE_HOME",
                "XDG_STATE_HOME",
            ]
            .iter()
            .any(|n| k == n)
        })
        .collect();
    env.push(("HOME".into(), real_home.clone().into()));
    if let Some(v) = std::env::var_os("XDG_RUNTIME_DIR") {
        env.push(("XDG_RUNTIME_DIR".into(), v));
    }
    let (_, trace) = get_state_under_strace(&bin, env, &sb.work());

    let terminal_root = format!("{real_home}/.omp");
    let used = root_use(&trace, &terminal_root);
    eprintln!(
        "~/.omp accesses outside natives/ that are neither writes nor forbidden: {}",
        used.other.len()
    );
    for l in &used.other {
        eprintln!("  {l}");
    }
    assert!(
        used.writes.is_empty() && used.forbidden.is_empty(),
        "omp touched the terminal omp root:\nwrites:\n{}\nforbidden:\n{}",
        used.writes.join("\n"),
        used.forbidden.join("\n")
    );
}
