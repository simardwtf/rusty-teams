//! Scriptable stand-in for baresip, used by the supervisor tests (Task 13).
//!
//! `fake_baresip -f <dir>`: reads `ctrl_tcp_listen` from `<dir>/config`, listens, then replays
//! the JSONL script named by `FAKE_BARESIP_SCRIPT`:
//!   {"expect": {...}}  read one frame; every key of `expect` must equal the received one
//!   {"emit": {...}}    send a frame; the string "$token" is replaced by the last request's token
//!   {"exit": n}        exit immediately with status n
//! After the script it idles until the client disconnects. Like the real baresip it touches
//! nothing outside `<dir>` (it creates an empty-template `accounts` there if missing) and never
//! reads `$HOME`. `FAKE_BARESIP_RECORD` names a JSON file receiving `{argv, env, accounts}`
//! as they were at load time; the record is written only when that variable is set.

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

    if let Some(record) = std::env::var_os("FAKE_BARESIP_RECORD") {
        let env: serde_json::Map<String, Value> = std::env::vars()
            .map(|(k, v)| (k, Value::String(v)))
            .collect();
        let rec = json!({ "argv": args, "env": env, "accounts": accounts });
        std::fs::write(record, rec.to_string()).map_err(|e| format!("record: {e}"))?;
    }

    let script: Vec<Value> = match std::env::var_os("FAKE_BARESIP_SCRIPT") {
        Some(p) => std::fs::read_to_string(p)
            .map_err(|e| format!("script: {e}"))?
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).map_err(|e| format!("script line: {e}")))
            .collect::<Result<_, _>>()?,
        None => Vec::new(),
    };

    let listener = TcpListener::bind(&listen).map_err(|e| format!("listen {listen}: {e}"))?;
    println!("{BANNER}");
    println!("baresip is ready.");
    let (mut stream, _) = listener.accept().map_err(|e| format!("accept: {e}"))?;
    let mut decoder = NetstringDecoder::new();
    let mut pending: std::collections::VecDeque<Value> = Default::default();
    let mut last_token = Value::Null;

    for step in script {
        if let Some(code) = step.get("exit") {
            return Ok(code.as_u64().unwrap_or(0) as u8);
        }
        if let Some(emit) = step.get("emit") {
            let frame = phone_sip::encode(&substitute(emit, &last_token));
            stream.write_all(&frame).map_err(|e| format!("emit: {e}"))?;
        } else if let Some(expect) = step.get("expect") {
            let got = next_frame(&mut stream, &mut decoder, &mut pending)?
                .ok_or("client closed while an expected frame was pending")?;
            if !subset(expect, &got) {
                eprintln!("fake_baresip: expected {expect}, got {got}");
                return Ok(3);
            }
            last_token = got.get("token").cloned().unwrap_or(Value::Null);
        } else {
            return Err(format!("unknown script step {step}"));
        }
    }
    // Idle until the client goes away.
    while next_frame(&mut stream, &mut decoder, &mut pending)?.is_some() {}
    Ok(0)
}

fn substitute(v: &Value, token: &Value) -> Value {
    match v {
        Value::String(s) if s == "$token" => token.clone(),
        Value::Array(a) => Value::Array(a.iter().map(|x| substitute(x, token)).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, x)| (k.clone(), substitute(x, token)))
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
            pending.push_back(r.map_err(|e| format!("bad frame: {e}"))?);
        }
    }
}
