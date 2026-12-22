//! Scriptable stand-in for baresip, used by the supervisor tests (Task 13).
//!
//! `fake_baresip -f <dir>`: reads `ctrl_tcp_listen` from `<dir>/config`, listens, then replays
//! the JSONL script named by `FAKE_BARESIP_SCRIPT`:
//!   {"expect": {...}}  read one frame; every key of `expect` must equal the received one
//!   {"emit": {...}}    send a frame; the string "$token" is replaced by the last request's token
//!   {"exit": n}        exit immediately with status n
//!   {"print": "text"}  print a line on stdout
//!   {"raw": "text"}    send the text on the socket unframed
//!   {"sleep_ms": n}    pause
//!   "$token" in an emit is the last request's token, "$token<N>" the N-th (0-based) request's.
//! After the script it idles until the client disconnects. Like the real baresip it touches
//! nothing outside `<dir>` (it creates an empty-template `accounts` there if missing) and never
//! reads `$HOME`. `FAKE_BARESIP_RECORD` names a JSON file receiving `{argv, env, accounts}`
//! as they were at load time; the record is written only when that variable is set, or when
//! `<dir>/fake_script.jsonl` exists (then the script and the record live inside the profile:
//! `<dir>/fake_record.json`, plus every received frame appended to `<dir>/fake_received.jsonl`).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::ExitCode;

use phone_sip::NetstringDecoder;
use serde_json::{Value, json};

const BANNER: &str = "baresip v1.1.0 Copyright (C) 2010 - 2021 Alfred E. Heggestad et al.";

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("fake_baresip: {e}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<u8, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h") {
        println!("{BANNER}");
        eprintln!("Usage: baresip [options]");
        return Ok(254);
    }
    let dir = args
        .iter()
        .position(|a| a == "-f")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from)
        .ok_or("missing -f <dir>")?;

    let config = std::fs::read_to_string(dir.join("config")).map_err(|e| format!("config: {e}"))?;
    let listen = config
        .lines()
        .find_map(|l| l.strip_prefix("ctrl_tcp_listen "))
        .ok_or("config has no ctrl_tcp_listen")?
        .trim()
        .to_owned();

    // Real baresip writes a template when `accounts` is missing, inside the profile only.
    let accounts_path = dir.join("accounts");
    if !accounts_path.exists() {
        std::fs::write(&accounts_path, "# fake baresip accounts template\n")
            .map_err(|e| format!("accounts: {e}"))?;
    }
    let accounts = std::fs::read_to_string(&accounts_path).map_err(|e| format!("accounts: {e}"))?;

    let in_profile_script = dir.join("fake_script.jsonl");
    let record_path = std::env::var_os("FAKE_BARESIP_RECORD")
        .map(PathBuf::from)
        .or_else(|| {
            in_profile_script
                .exists()
                .then(|| dir.join("fake_record.json"))
        });
    let received_path = in_profile_script
        .exists()
        .then(|| dir.join("fake_received.jsonl"));

    if let Some(record) = record_path {
        let env: serde_json::Map<String, Value> = std::env::vars()
            .map(|(k, v)| (k, Value::String(v)))
            .collect();
        let rec = json!({
            "argv": args, "env": env, "accounts": accounts, "pid": std::process::id()
        });
        std::fs::write(record, rec.to_string()).map_err(|e| format!("record: {e}"))?;
    }

    let script_path = std::env::var_os("FAKE_BARESIP_SCRIPT")
        .map(PathBuf::from)
        .or_else(|| {
            in_profile_script
                .exists()
                .then(|| in_profile_script.clone())
        });
    let script: Vec<Value> = match script_path {
        Some(p) => std::fs::read_to_string(p)
            .map_err(|e| format!("script: {e}"))?
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).map_err(|e| format!("script line: {e}")))
            .collect::<Result<_, _>>()?,
        None => Vec::new(),
    };

    if dir.join("fake_never_ready").exists() {
        // Stands in for baresip with a busy ctrl port: alive, but nothing listens.
        std::thread::sleep(std::time::Duration::from_secs(60));
        return Ok(0);
    }
    let listener = TcpListener::bind(&listen).map_err(|e| format!("listen {listen}: {e}"))?;
    println!("{BANNER}");
    println!("baresip is ready.");
    let (mut stream, _) = listener.accept().map_err(|e| format!("accept: {e}"))?;
    let mut decoder = NetstringDecoder::new();
    let mut pending: std::collections::VecDeque<Value> = Default::default();
    let received = received_path;
    if in_profile_script.exists() && !dir.join("fake_mute").exists() {
        // The supervisor's secret-free readiness probe is answered like baresip would, before the
        // script starts (unless `<dir>/fake_mute` exists: a squatter that stays silent).
        let probe = next_frame(&mut stream, &mut decoder, &mut pending, None)?
            .ok_or("client closed before the probe")?;
        if probe.get("command").and_then(Value::as_str) != Some("uptime") {
            return Err(format!("first frame was not the uptime probe: {probe}"));
        }
        let resp = json!({
            "response": true, "ok": true, "data": "uptime: 0 secs\n",
            "token": probe.get("token").cloned().unwrap_or(Value::Null)
        });
        stream
            .write_all(&phone_sip::encode(&resp))
            .map_err(|e| format!("probe answer: {e}"))?;
    }
    let mut tokens: Vec<Value> = Vec::new();

    for step in script {
        if let Some(code) = step.get("exit") {
            return Ok(code.as_u64().unwrap_or(0) as u8);
        }
        if let Some(text) = step.get("print").and_then(Value::as_str) {
            println!("{text}");
        } else if let Some(ms) = step.get("sleep_ms").and_then(Value::as_u64) {
            std::thread::sleep(std::time::Duration::from_millis(ms));
        } else if let Some(raw) = step.get("raw").and_then(Value::as_str) {
            stream
                .write_all(raw.as_bytes())
                .map_err(|e| format!("raw: {e}"))?;
        } else if let Some(emit) = step.get("emit") {
            let frame = phone_sip::encode(&substitute(emit, &tokens));
            stream.write_all(&frame).map_err(|e| format!("emit: {e}"))?;
        } else if let Some(expect) = step.get("expect") {
            let got = next_frame(&mut stream, &mut decoder, &mut pending, received.as_deref())?
                .ok_or("client closed while an expected frame was pending")?;
            if !subset(expect, &got) {
                eprintln!("fake_baresip: expected {expect}, got {got}");
                return Ok(3);
            }
            tokens.push(got.get("token").cloned().unwrap_or(Value::Null));
        } else {
            return Err(format!("unknown script step {step}"));
        }
    }
    // Idle until the client goes away.
    while next_frame(&mut stream, &mut decoder, &mut pending, received.as_deref())?.is_some() {}
    Ok(0)
}

fn substitute(v: &Value, tokens: &[Value]) -> Value {
    match v {
        Value::String(s) if s.starts_with("$token") => {
            let idx = s["$token".len()..].parse::<usize>().ok();
            match idx {
                Some(i) => tokens.get(i).cloned().unwrap_or(Value::Null),
                None => tokens.last().cloned().unwrap_or(Value::Null),
            }
        }
        Value::Array(a) => Value::Array(a.iter().map(|x| substitute(x, tokens)).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, x)| (k.clone(), substitute(x, tokens)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn subset(expect: &Value, got: &Value) -> bool {
    match (expect, got) {
        (Value::Object(e), Value::Object(g)) => e
            .iter()
            .all(|(k, v)| g.get(k).is_some_and(|gv| subset(v, gv))),
        _ => expect == got,
    }
}

fn next_frame(
    stream: &mut std::net::TcpStream,
    decoder: &mut NetstringDecoder,
    pending: &mut std::collections::VecDeque<Value>,
    received: Option<&std::path::Path>,
) -> Result<Option<Value>, String> {
    loop {
        if let Some(v) = pending.pop_front() {
            return Ok(Some(v));
        }
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).map_err(|e| format!("read: {e}"))?;
        if n == 0 {
            return Ok(None);
        }
        for r in decoder.push(&buf[..n]) {
            let frame = r.map_err(|e| format!("bad frame: {e}"))?;
            if let Some(path) = received {
                let mut f = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .map_err(|e| format!("received log: {e}"))?;
                writeln!(f, "{frame}").map_err(|e| format!("received log: {e}"))?;
            }
            pending.push_back(frame);
        }
    }
}
