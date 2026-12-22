//! Scripted stand-in for `omp --mode rpc-ui`, driven by the client tests.
//! Built only with the `fake-omp` feature.
//!
//! `FAKE_OMP_SCRIPT` names a JSONL file; each line is one step, run in order:
//!
//! - `{"send": <frame>}` writes `<frame>` as one stdout line. A string value
//!   `"$name"` anywhere inside it is replaced by the `id` of the command bound
//!   to `name` (see `expect`).
//! - `{"send_many": {"frame": <frame>, "count": <n>}}` writes `<frame>` `<n>`
//!   times, each with a `seq` field counting from 0.
//! - `{"send_raw": "<text>"}` writes `<text>` to stdout exactly as given.
//! - `{"expect": <pattern>, "as": "<name>"}` waits for the next stdin line and
//!   checks that it contains `<pattern>` (objects match key by key,
//!   recursively; anything else by equality). The command is bound to
//!   `<name>`, or to its `type` when `as` is absent.
//! - `{"reply": "<name>", "data": <value>}` answers the bound command with a
//!   success response; with `"error": "<text>"` (and an optional `"code"`) it
//!   answers with a failure.
//! - `{"expect_eof": true}` waits for stdin to close.
//! - `{"stderr": "<text>"}` writes one stderr line.
//! - `{"sleep_ms": <n>}` sleeps.
//! - `{"spawn_sleeper_s": <n>}` starts `sleep <n>`, which inherits (and so
//!   holds open) the fake's stdio after the fake has exited.
//! - `{"spawn_grandchild": {"seconds": <n>, "own_session": <bool>,
//!   "pid_file": "<path>"}}` starts `sleep <n>` with its stdio closed, in a
//!   session of its own when `own_session` is true (as omp runs each command
//!   of its bash tool), and appends its pid to `pid_file`. It inherits the
//!   fake's environment.
//! - `{"spawn_daemon": {"pid_file": "<path>"}}` starts this binary as
//!   `__omp_worker_daemon` in a session of its own, with the fake's
//!   environment (as omp starts its daemon), and appends its pid to
//!   `pid_file`.
//! - `{"exit": <code>}` exits at once.
//!
//! Waits for stdin give up after 10 s. After the last step the fake reads
//! stdin until it closes, then exits 0, as omp does. A failed check prints
//! `fake_omp: ...` to stderr and exits 101.
//!
//! Without `FAKE_OMP_SCRIPT`, the fake serves a whole profile from
//! `$PI_CODING_AGENT_DIR/fake/` (the host tests): `omp config get ...` prints
//! the contents of `approval` (default `always-ask`) as omp's `--json` answer,
//! and `omp config get tools.approval ...` the record in `policy.json`
//! (default `{}`); `omp config get bash.patterns ...` the list in
//! `patterns.json` (default `[]`); `omp config get tools.restrictedFolders ...` the list in
//! `restricted.json` (default `[]`), or outside the profile's root the one in
//! `restricted.project.json` when that file exists (a project's list
//! replaces the profile's);
//! `omp session lease ...` prints `lease.json` (default nothing held); any
//! other invocation is a child and runs `script.<n>.jsonl`, `<n>` counting the
//! children started so far (`script.jsonl` when that file does not exist),
//! capturing to `capture.jsonl`. `lease.json` may also be
//! `{"held_while_alive": [<id>...]}`: those ids are held for as long as the
//! first child started is still running (Linux). Every config and lease call appends its argv
//! and the names of its environment variables (`env`, sorted) to
//! `calls.jsonl`.
//!
//! `omp login <provider>` (profile mode) behaves as omp 19.7.1 does for an
//! API-key provider, scripted by `login.json`: it prints a banner, then the
//! prompt without a newline and reads one line from stdin. Input that arrived
//! before the prompt is dropped (as omp does), and end of input before it or
//! before the line is `Login failed: Login cancelled: stdin closed`, exit 1.
//! It records `{"pid", "argv", "env", "prompt", "stdin"}` (`env` holds
//! `NAME=value`; `stdin` is the line read, null when none) to
//! `login.record.json`. Keys, all optional: `prompt` (text), `outcome`
//! (`ok`, the default, or `reject`), `reject_line` (stderr line on `reject`;
//! `{key}` is replaced by the line read, `{masked}` by `****` and its last
//! four characters), `second_prompt` (print another prompt after the first
//! line and read again), `split_banner` (the banner ends in `: ` and arrives
//! in two writes), `hang` (sleep after reading instead of finishing).
//!
//! With a `browser` object in `login.json`, `omp login <provider>` behaves as
//! omp 19.8.1 does for a browser sign-in: it prints the page to open, the
//! local shortcut, the wait line and the prompt for a pasted address, and
//! finishes by itself (the browser called back) after `finish_ms` (default
//! 300). End of input before that is `Login failed: Login cancelled`, exit 1.
//! The record is written at start, with a null `stdin` until a line arrives.
//! Keys of `browser`, all optional: `url`, `launch` (the shortcut; none when
//! absent), `instructions` (a line after them), `ask_first` (a prompt printed
//! before the page, answered on stdin), `finish_ms`, `outcome` and
//! `reject_line` as above, `hang` (wait for the browser for ever), `styled`
//! (every printed line in bold, the codes around the text of the line, so
//! the prompt ends in `": "` plus a reset code), `browser_pid_file` (starts
//! `sleep 300` with its stdio closed, as the system's opener starts a
//! browser that was not running, and appends its pid to that file).
//!
//! `FAKE_OMP_CAPTURE`, when set, names a JSONL file that receives one
//! `{"pid", "argv", "cwd", "env"}` record at start (`env` holds the sorted
//! variable names), then one `{"sent": <n>, "frame": <command>}` record per
//! stdin line as it arrives, where `<n>` counts the stdout writes the fake had
//! started by then.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(10);

/// The profile directory of the host tests, when the script is not named.
fn profile_dir() -> Option<PathBuf> {
    if std::env::var_os("FAKE_OMP_SCRIPT").is_some() {
        return None;
    }
    std::env::var_os("PI_CODING_AGENT_DIR").map(|d| PathBuf::from(d).join("fake"))
}

fn read_or(dir: &Path, name: &str, default: &str) -> String {
    std::fs::read_to_string(dir.join(name)).unwrap_or_else(|_| default.to_owned())
}

/// Answers `omp config get` and `omp session lease`; `false` for a child.
fn answer_cli(dir: &Path) -> bool {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let answer = match argv.first().map(String::as_str) {
        Some("config") if argv.iter().any(|a| a == "tools.approval") => {
            let policy: Value = serde_json::from_str(&read_or(dir, "policy.json", "{}"))
                .unwrap_or_else(|e| fail(&format!("bad policy.json: {e}")));
            json!({"key": "tools.approval", "value": policy, "type": "record"}).to_string()
        }
        Some("config") if argv.iter().any(|a| a == "bash.patterns") => {
            let patterns: Value = serde_json::from_str(&read_or(dir, "patterns.json", "[]"))
                .unwrap_or_else(|e| fail(&format!("bad patterns.json: {e}")));
            json!({"key": "bash.patterns", "value": patterns, "type": "array"}).to_string()
        }
        Some("config") if argv.iter().any(|a| a == "tools.restrictedFolders") => {
            let root = dir
                .parent()
                .and_then(Path::parent)
                .map(std::fs::canonicalize);
            let here = std::env::current_dir().map(std::fs::canonicalize);
            let at_profile = match (root, here) {
                (Some(Ok(root)), Ok(Ok(here))) => root == here,
                _ => true,
            };
            let name = if !at_profile && dir.join("restricted.project.json").exists() {
                "restricted.project.json"
            } else {
                "restricted.json"
            };
            let folders: Value = serde_json::from_str(&read_or(dir, name, "[]"))
                .unwrap_or_else(|e| fail(&format!("bad {name}: {e}")));
            json!({"key": "tools.restrictedFolders", "value": folders, "type": "array"}).to_string()
        }
        Some("config") => {
            let value = read_or(dir, "approval", "always-ask");
            json!({"key": "tools.approvalMode", "value": value.trim(), "type": "enum"}).to_string()
        }
        Some("session") if argv.iter().any(|a| a == "lease") => {
            let lease = read_or(dir, "lease.json", r#"{"held":[],"unknown":[]}"#);
            resolve_lease(dir, &lease)
        }
        _ => return false,
    };
    let calls = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("calls.jsonl"))
        .unwrap_or_else(|e| fail(&format!("cannot open calls.jsonl: {e}")));
    let mut env: Vec<String> = std::env::vars_os()
        .map(|(k, _)| k.to_string_lossy().into_owned())
        .collect();
    env.sort();
    record(&calls, &json!({"argv": argv, "env": env}));
    println!("{}", answer.trim());
    true
}

/// `omp login <provider>`; `false` for any other invocation.
fn answer_login(dir: &Path) -> bool {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.first().map(String::as_str) != Some("login") {
        return false;
    }
    let spec: Value = serde_json::from_str(&read_or(dir, "login.json", "{}"))
        .unwrap_or_else(|e| fail(&format!("bad login.json: {e}")));
    if let Some(browser) = spec.get("browser") {
        browser_login(dir, &argv, browser);
    }
    let text = |k: &str, d: &str| spec.get(k).and_then(Value::as_str).unwrap_or(d).to_owned();
    let flag = |k: &str| spec.get(k).and_then(Value::as_bool).unwrap_or(false);
    let prompt = text("prompt", "Paste your Fake API key (sk-...): ");
    // Stdin is read from the start, as the pipe fills, but omp reads its line
    // only once it has printed the prompt: what arrived before is dropped, and
    // end of input before the prompt cancels the login.
    let (tx, lines) = mpsc::channel::<Option<String>>();
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        loop {
            let mut line = String::new();
            match stdin.read_line(&mut line) {
                Ok(n) if n > 0 && line.ends_with('\n') => {
                    let _ = tx.send(Some(line));
                }
                _ => {
                    let _ = tx.send(None);
                    return;
                }
            }
        }
    });
    std::thread::sleep(Duration::from_millis(300));
    let mut eof_before_prompt = false;
    while let Ok(early) = lines.try_recv() {
        eof_before_prompt |= early.is_none();
    }
    let mut out = std::io::stdout().lock();
    let say = |out: &mut std::io::StdoutLock<'_>, s: &str| {
        let _ = out.write_all(s.as_bytes());
        let _ = out.flush();
    };
    if flag("split_banner") {
        say(&mut out, "\nGet your key at: ");
        std::thread::sleep(Duration::from_millis(50));
        say(&mut out, "https://example.invalid/keys\n\n");
    } else {
        say(
            &mut out,
            "\nOpen this URL in your browser:\nhttps://example.invalid/keys\n\n",
        );
    }
    say(&mut out, &prompt);
    let record_path = dir.join("login.record.json");
    let env: Vec<String> = std::env::vars_os()
        .map(|(k, v)| format!("{}={}", k.to_string_lossy(), v.to_string_lossy()))
        .collect();
    let write_record = |stdin: Option<&str>| {
        let record = json!({"pid": std::process::id(), "argv": argv, "env": env,
            "prompt": prompt, "stdin": stdin});
        std::fs::write(&record_path, record.to_string())
            .unwrap_or_else(|e| fail(&format!("cannot write the login record: {e}")));
    };
    fn cancelled(reason: &str) -> ! {
        eprintln!("Login failed: Login cancelled: {reason}");
        std::process::exit(1)
    }
    let read = |what: &str| -> String {
        if eof_before_prompt {
            write_record(None);
            cancelled("stdin closed");
        }
        match lines.recv_timeout(WAIT) {
            Ok(Some(line)) => line.trim_end_matches(['\n', '\r']).to_owned(),
            Ok(None) | Err(_) => {
                write_record(None);
                cancelled(&format!("stdin closed ({what})"));
            }
        }
    };
    let key = read("key");
    write_record(Some(&key));
    if flag("second_prompt") {
        say(&mut out, "\nPaste your Account ID: ");
        read("second");
    }
    if flag("hang") {
        std::thread::sleep(Duration::from_secs(600));
    }
    if text("outcome", "ok") == "reject" {
        let last4: String = key
            .chars()
            .rev()
            .take(4)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let line = text("reject_line", "Login failed: key rejected")
            .replace("{key}", &key)
            .replace("{masked}", &format!("****{last4}"));
        eprintln!("{line}");
        std::process::exit(1);
    }
    say(&mut out, "\nLogged in to Fake\n");
    true
}

/// `omp login <provider>` for a browser sign-in; see the module docs.
fn browser_login(dir: &Path, argv: &[String], spec: &Value) -> ! {
    let text = |k: &str| spec.get(k).and_then(Value::as_str);
    let env: Vec<String> = std::env::vars_os()
        .map(|(k, v)| format!("{}={}", k.to_string_lossy(), v.to_string_lossy()))
        .collect();
    let record_path = dir.join("login.record.json");
    let write_record = |stdin: Option<&str>| {
        let record = json!({"pid": std::process::id(), "argv": argv, "env": env,
            "prompt": Value::Null, "stdin": stdin});
        std::fs::write(&record_path, record.to_string())
            .unwrap_or_else(|e| fail(&format!("cannot write the login record: {e}")));
    };
    write_record(None);
    let (tx, input) = mpsc::channel::<Option<String>>();
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        loop {
            let mut line = String::new();
            match stdin.read_line(&mut line) {
                Ok(n) if n > 0 => {
                    let _ = tx.send(Some(line.trim_end_matches(['\n', '\r']).to_owned()));
                }
                _ => {
                    let _ = tx.send(None);
                    return;
                }
            }
        }
    });
    let styled = spec.get("styled").and_then(Value::as_bool) == Some(true);
    let say = |s: &str| {
        let mut out = std::io::stdout().lock();
        for part in s.split_inclusive('\n') {
            let (body, end) = match part.strip_suffix('\n') {
                Some(body) => (body, "\n"),
                None => (part, ""),
            };
            if styled && !body.is_empty() {
                let _ = write!(out, "\x1b[1m{body}\x1b[22m{end}");
            } else {
                let _ = write!(out, "{body}{end}");
            }
        }
        let _ = out.flush();
    };
    let cancelled = || -> ! {
        eprintln!("Login failed: Login cancelled");
        std::process::exit(1)
    };
    if let Some(prompt) = text("ask_first") {
        say(prompt);
        match input.recv_timeout(WAIT) {
            Ok(Some(line)) => write_record(Some(&line)),
            _ => cancelled(),
        }
    }
    let url = text("url").unwrap_or("https://auth.example/authorize?state=fake");
    if let Some(pid_file) = spec.get("browser_pid_file") {
        let mut browser = std::process::Command::new("sleep");
        browser.arg("300");
        spawn_recorded(&mut browser, false, pid_file);
    }
    say(&format!("\nOpen this URL in your browser:\n{url}\n"));
    if let Some(launch) = text("launch") {
        say(&format!("Local shortcut (this machine only): {launch}\n"));
    }
    if let Some(instructions) = text("instructions") {
        say(&format!("{instructions}\n"));
    }
    say("\n");
    say("Waiting for you to finish in the browser\u{2026}\n");
    say("Paste the address from your browser (or the code it shows): ");
    if spec.get("hang").and_then(Value::as_bool) == Some(true) {
        std::thread::sleep(Duration::from_secs(600));
    }
    let finish =
        Duration::from_millis(spec.get("finish_ms").and_then(Value::as_u64).unwrap_or(300));
    match input.recv_timeout(finish) {
        // A pasted address stands in for the browser's callback.
        Ok(Some(line)) => write_record(Some(&line)),
        Ok(None) => cancelled(),
        // The browser called back.
        Err(_) => {}
    }
    if text("outcome") == Some("reject") {
        eprintln!(
            "{}",
            text("reject_line").unwrap_or("Login failed: sign-in rejected")
        );
        std::process::exit(1);
    }
    say("\nLogged in to Fake\n");
    std::process::exit(0)
}

fn resolve_lease(dir: &Path, lease: &str) -> String {
    let Ok(Value::Object(spec)) = serde_json::from_str::<Value>(lease) else {
        return lease.to_owned();
    };
    let Some(ids) = spec.get("held_while_alive") else {
        return lease.to_owned();
    };
    let first_pid = read_or(dir, "capture.jsonl", "")
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find_map(|r| r.get("pid").and_then(Value::as_u64));
    let alive = first_pid.is_some_and(|pid| Path::new(&format!("/proc/{pid}")).exists());
    json!({"held": if alive { ids.clone() } else { json!([]) }, "unknown": []}).to_string()
}

/// Picks the script of this child and claims its index, atomically.
fn claim_script(dir: &Path) -> PathBuf {
    for n in 0.. {
        let claim = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(format!("claim.{n}")));
        match claim {
            Ok(_) => {
                let numbered = dir.join(format!("script.{n}.jsonl"));
                return if numbered.exists() {
                    numbered
                } else {
                    dir.join("script.jsonl")
                };
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => fail(&format!("cannot claim a script: {e}")),
        }
    }
    unreachable!()
}

fn main() {
    // Stands in for omp's detached daemon worker (see `omp::daemon`).
    if std::env::args().nth(1).as_deref() == Some("__omp_worker_daemon") {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(3600));
        }
    }
    let dir = profile_dir();
    if let Some(dir) = &dir
        && (answer_cli(dir) || answer_login(dir))
    {
        return;
    }
    let script = match &dir {
        Some(dir) => claim_script(dir).into_os_string(),
        None => std::env::var_os("FAKE_OMP_SCRIPT")
            .unwrap_or_else(|| fail("FAKE_OMP_SCRIPT is not set")),
    };
    let text = std::fs::read_to_string(&script)
        .unwrap_or_else(|e| fail(&format!("cannot read the script: {e}")));
    let steps: Vec<Value> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| fail(&format!("bad step {l}: {e}"))))
        .collect();
    let capture_path = std::env::var_os("FAKE_OMP_CAPTURE").or_else(|| {
        dir.as_ref()
            .map(|d| d.join("capture.jsonl").into_os_string())
    });
    let capture = capture_path.map(|path| {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap_or_else(|e| fail(&format!("cannot open the capture file: {e}")))
    });
    if let Some(file) = &capture {
        let mut env: Vec<String> = std::env::vars_os()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        env.sort();
        let argv: Vec<String> = std::env::args_os()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let cwd = std::env::current_dir().map(|d| d.to_string_lossy().into_owned());
        record(
            file,
            &json!({"pid": std::process::id(), "argv": argv, "cwd": cwd.ok(), "env": env}),
        );
    }
    let sent = Arc::new(AtomicUsize::new(0));
    let commands = read_stdin(capture, Arc::clone(&sent));
    let mut bound = HashMap::new();
    for step in &steps {
        run(step, &commands, &sent, &mut bound);
    }
    while let Ok(Some(_)) = commands.recv() {}
}

fn run(
    step: &Value,
    commands: &Receiver<Option<Value>>,
    sent: &AtomicUsize,
    bound: &mut HashMap<String, Value>,
) {
    if let Some(frame) = step.get("send") {
        let line = format!("{}\n", substitute(frame, bound));
        write_stdout(sent, line.as_bytes());
    } else if let Some(many) = step.get("send_many") {
        let count = many["count"].as_u64().unwrap_or(0);
        let mut out = Vec::new();
        for seq in 0..count {
            let mut frame = many["frame"].clone();
            frame["seq"] = json!(seq);
            out.extend_from_slice(format!("{frame}\n").as_bytes());
        }
        write_stdout(sent, &out);
    } else if let Some(raw) = step.get("send_raw").and_then(Value::as_str) {
        write_stdout(sent, raw.as_bytes());
    } else if let Some(pattern) = step.get("expect") {
        let frame = match commands.recv_timeout(WAIT) {
            Ok(Some(frame)) => frame,
            Ok(None) | Err(RecvTimeoutError::Disconnected) => {
                fail(&format!("stdin closed while expecting {pattern}"))
            }
            Err(RecvTimeoutError::Timeout) => fail(&format!("timed out expecting {pattern}")),
        };
        if !contains(&frame, pattern) {
            fail(&format!("expected {pattern}, got {frame}"));
        }
        let name = step
            .get("as")
            .or_else(|| frame.get("type"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        bound.insert(name, frame);
    } else if let Some(name) = step.get("reply").and_then(Value::as_str) {
        let command = bound
            .get(name)
            .unwrap_or_else(|| fail(&format!("reply to unbound command {name}")));
        let mut response = json!({"type": "response", "command": command["type"]});
        if let Some(id) = command.get("id") {
            response["id"] = id.clone();
        }
        if let Some(error) = step.get("error") {
            response["success"] = json!(false);
            response["error"] = error.clone();
            if let Some(code) = step.get("code") {
                response["code"] = code.clone();
            }
        } else {
            response["success"] = json!(true);
            if let Some(data) = step.get("data") {
                response["data"] = data.clone();
            }
        }
        write_stdout(sent, format!("{response}\n").as_bytes());
    } else if step.get("expect_eof").is_some() {
        match commands.recv_timeout(WAIT) {
            Ok(None) | Err(RecvTimeoutError::Disconnected) => {}
            Ok(Some(frame)) => fail(&format!("expected stdin to close, got {frame}")),
            Err(RecvTimeoutError::Timeout) => fail("timed out waiting for stdin to close"),
        }
    } else if let Some(text) = step.get("stderr").and_then(Value::as_str) {
        eprintln!("{text}");
    } else if let Some(ms) = step.get("sleep_ms").and_then(Value::as_u64) {
        std::thread::sleep(Duration::from_millis(ms));
    } else if let Some(secs) = step.get("spawn_sleeper_s").and_then(Value::as_u64) {
        if let Err(e) = std::process::Command::new("sleep")
            .arg(secs.to_string())
            .spawn()
        {
            fail(&format!("cannot start sleep: {e}"));
        }
    } else if let Some(spec) = step.get("spawn_grandchild") {
        let seconds = spec["seconds"].as_u64().unwrap_or(300);
        let mut command = std::process::Command::new("sleep");
        command.arg(seconds.to_string());
        let own_session = spec["own_session"].as_bool() == Some(true);
        spawn_recorded(&mut command, own_session, &spec["pid_file"]);
    } else if let Some(spec) = step.get("spawn_daemon") {
        let me = std::env::current_exe()
            .unwrap_or_else(|e| fail(&format!("cannot find this binary: {e}")));
        let mut command = std::process::Command::new(me);
        command.arg("__omp_worker_daemon");
        spawn_recorded(&mut command, true, &spec["pid_file"]);
    } else if let Some(code) = step.get("exit").and_then(Value::as_i64) {
        std::process::exit(i32::try_from(code).unwrap_or(1));
    } else {
        fail(&format!("unknown step {step}"));
    }
}

/// Starts `command` with its stdio closed (in a new session when
/// `own_session`) and appends its pid to the file `pid_file` names.
fn spawn_recorded(command: &mut std::process::Command, own_session: bool, pid_file: &Value) {
    use std::process::Stdio;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(not(unix))]
    let _ = own_session;
    #[cfg(unix)]
    if own_session {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe and touches no memory.
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    // Not waited for: it is meant to outlive the fake.
    let pid = command
        .spawn()
        .map(|child| child.id())
        .unwrap_or_else(|e| fail(&format!("cannot start a grandchild: {e}")));
    if let Some(path) = pid_file.as_str() {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap_or_else(|e| fail(&format!("cannot open {path}: {e}")));
        let _ = writeln!(file, "{pid}");
    }
}

/// Reads stdin on its own thread so commands are captured as they arrive,
/// even while the script sleeps. `None` marks end of input.
fn read_stdin(capture: Option<File>, sent: Arc<AtomicUsize>) -> Receiver<Option<Value>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match stdin.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let text = String::from_utf8_lossy(&buf);
            let text = text.trim_end_matches(['\n', '\r']);
            if text.trim().is_empty() {
                continue;
            }
            let frame = serde_json::from_str(text).unwrap_or_else(|_| json!({"unparsed": text}));
            if let Some(file) = &capture {
                record(
                    file,
                    &json!({"sent": sent.load(Ordering::SeqCst), "frame": frame}),
                );
            }
            if tx.send(Some(frame)).is_err() {
                return;
            }
        }
        let _ = tx.send(None);
    });
    rx
}

/// Counts the write before it starts, so a command that reacts to this
/// output is always captured with a count that includes it.
fn write_stdout(sent: &AtomicUsize, bytes: &[u8]) {
    sent.fetch_add(1, Ordering::SeqCst);
    let mut out = std::io::stdout().lock();
    if out.write_all(bytes).and_then(|()| out.flush()).is_err() {
        std::process::exit(1);
    }
}

fn record(mut file: &File, value: &Value) {
    let line = format!("{value}\n");
    if let Err(e) = file.write_all(line.as_bytes()) {
        fail(&format!("cannot write the capture file: {e}"));
    }
}

fn contains(actual: &Value, pattern: &Value) -> bool {
    match (actual, pattern) {
        (Value::Object(a), Value::Object(p)) => p
            .iter()
            .all(|(k, pv)| a.get(k).is_some_and(|av| contains(av, pv))),
        _ => actual == pattern,
    }
}

fn substitute(value: &Value, bound: &HashMap<String, Value>) -> Value {
    match value {
        Value::String(s) => match s.strip_prefix('$').and_then(|name| bound.get(name)) {
            Some(command) => command.get("id").cloned().unwrap_or(Value::Null),
            None => value.clone(),
        },
        Value::Array(items) => Value::Array(items.iter().map(|v| substitute(v, bound)).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), substitute(v, bound)))
                .collect(),
        ),
        _ => value.clone(),
    }
}

fn fail(msg: &str) -> ! {
    eprintln!("fake_omp: {msg}");
    std::process::exit(101)
}
