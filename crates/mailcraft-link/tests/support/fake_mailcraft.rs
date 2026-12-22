//! A stand-in for MailCraft's control channel on `127.0.0.1:<free port>`.
//!
//! It writes a key file into a temporary settings folder, replays the
//! recorded 0.18.0 replies and records every line it receives.

#![allow(dead_code)]

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

pub fn fixture(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// A key the way MailCraft writes it: 64 lowercase hex digits.
pub fn key_text(n: u64) -> String {
    format!(
        "{:064x}",
        0x0123_4567_89ab_cdef_fedc_ba98_7654_3210u128.wrapping_mul(u128::from(n) + 1)
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Behavior {
    Genuine,
    /// Answers the challenge with a wrong proof.
    WrongProof,
    /// Answers the challenge with a reply that has no proof.
    NoProof,
    /// Answers the first line like an HTTP server.
    Http,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OnUnauthorized {
    Nothing,
    /// Write the key the fake accepts into the key file.
    HealFile,
    /// Accept a new key and write yet another one into the file, every time.
    Churn,
}

pub enum Reply {
    Result(Value),
    Error(String),
    /// Sent as is, then a newline.
    Raw(Vec<u8>),
    /// No reply at all.
    Silent,
    /// Closes the connection without a reply.
    Close,
}

struct State {
    behavior: Behavior,
    accepted_key: String,
    /// The key the proof is made with: the one in the key file.
    proof_key: String,
    on_unauthorized: OnUnauthorized,
    churn: u64,
    lines: Vec<String>,
    connections: usize,
    replies: HashMap<String, VecDeque<Reply>>,
}

pub struct Fake {
    pub port: u16,
    pub dir: tempfile::TempDir,
    state: Arc<Mutex<State>>,
    task: JoinHandle<()>,
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Fake {
    pub async fn start() -> Fake {
        Fake::start_with(Behavior::Genuine).await
    }

    pub async fn start_with(behavior: Behavior) -> Fake {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let dir = tempfile::tempdir().unwrap();
        let key = key_text(1);
        std::fs::write(mailcraft_link::key_path(dir.path(), port), &key).unwrap();
        let state = Arc::new(Mutex::new(State {
            behavior,
            proof_key: key.clone(),
            accepted_key: key,
            on_unauthorized: OnUnauthorized::Nothing,
            churn: 100,
            lines: Vec::new(),
            connections: 0,
            replies: HashMap::new(),
        }));
        let shared = state.clone();
        let key_file = mailcraft_link::key_path(dir.path(), port);
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                shared.lock().unwrap().connections += 1;
                tokio::spawn(serve(stream, shared.clone(), key_file.clone()));
            }
        });
        Fake {
            port,
            dir,
            state,
            task,
        }
    }

    pub fn settings(&self) -> &Path {
        self.dir.path()
    }

    pub fn key_file(&self) -> PathBuf {
        mailcraft_link::key_path(self.dir.path(), self.port)
    }

    /// The key the fake accepts. Tests assert it is in no recorded line.
    pub fn key(&self) -> String {
        self.state.lock().unwrap().accepted_key.clone()
    }

    /// The fake accepts `accepted`; the file keeps the old key.
    pub fn set_accepted_key(&self, accepted: &str, on_unauthorized: OnUnauthorized) {
        let mut state = self.state.lock().unwrap();
        state.accepted_key = accepted.to_owned();
        state.on_unauthorized = on_unauthorized;
    }

    /// Queues replies for `method`; the last one repeats.
    pub fn reply(&self, method: &str, replies: Vec<Reply>) {
        self.state
            .lock()
            .unwrap()
            .replies
            .insert(method.to_owned(), replies.into());
    }

    pub fn lines(&self) -> Vec<String> {
        self.state.lock().unwrap().lines.clone()
    }

    pub fn methods(&self) -> Vec<String> {
        self.lines()
            .iter()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter_map(|v| v["method"].as_str().map(str::to_owned))
            .collect()
    }

    /// Every received request with `method`.
    pub fn requests(&self, method: &str) -> Vec<Value> {
        self.lines()
            .iter()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|v| v["method"] == method)
            .collect()
    }

    pub fn connections(&self) -> usize {
        self.state.lock().unwrap().connections
    }
}

fn proof(key: &str, nonce: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key.as_bytes()).unwrap();
    mac.update(format!("mailcraft-control-v1 {nonce}").as_bytes());
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn default_result(method: &str) -> Value {
    match method {
        "app.status" => json!({"mailbox": "open", "opening": null}),
        "engine.commands" => fixture("engine-commands.json")["result"].clone(),
        "folder.list" => fixture("folder-list.json")["result"].clone(),
        "mail.new" => fixture("mail-new.json")["result"].clone(),
        "compose.attach" => fixture("compose-attach.json")["attached"]["result"].clone(),
        "compose.popOut" => json!({"compose": 1, "popOut": true, "window": 1}),
        _ => json!({}),
    }
}

async fn serve(stream: tokio::net::TcpStream, state: Arc<Mutex<State>>, key_file: PathBuf) {
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    let mut authed = false;
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let line = line.trim_end_matches(['\r', '\n']).to_owned();
        let (behavior, accepted, proof_key) = {
            let mut s = state.lock().unwrap();
            s.lines.push(line.clone());
            (s.behavior, s.accepted_key.clone(), s.proof_key.clone())
        };
        let Ok(request) = serde_json::from_str::<Value>(&line) else {
            let _ = write
                .write_all(b"{\"error\":\"bad JSON: x; closing the connection\",\"ok\":false}\n")
                .await;
            return;
        };
        let id = request["id"].clone();
        let method = request["method"].as_str().unwrap_or("").to_owned();
        let out: Vec<u8> = match method.as_str() {
            "auth.challenge" => {
                let nonce = request["params"]["nonce"].as_str().unwrap_or("");
                match behavior {
                    Behavior::Http => {
                        let _ = write.write_all(b"HTTP/1.0 400 Bad Request\r\n\r\n").await;
                        return;
                    }
                    Behavior::WrongProof => ok(&id, json!({"proof": proof(&key_text(99), nonce)})),
                    Behavior::NoProof => ok(&id, json!({})),
                    Behavior::Genuine => ok(&id, json!({"proof": proof(&proof_key, nonce)})),
                }
            }
            "auth" => {
                if request["key"].as_str() == Some(accepted.as_str()) {
                    authed = true;
                    ok(&id, json!({}))
                } else {
                    unauthorized(&state, &key_file);
                    let _ = write.write_all(&err(&id, "unauthorized")).await;
                    return;
                }
            }
            _ if !authed => {
                let _ = write.write_all(&err(&id, "unauthorized")).await;
                return;
            }
            _ => {
                let queued = {
                    let mut s = state.lock().unwrap();
                    s.replies.get_mut(&method).and_then(|q| {
                        if q.len() > 1 {
                            q.pop_front()
                        } else {
                            q.front().map(|r| match r {
                                Reply::Result(v) => Reply::Result(v.clone()),
                                Reply::Error(e) => Reply::Error(e.clone()),
                                Reply::Raw(b) => Reply::Raw(b.clone()),
                                Reply::Silent => Reply::Silent,
                                Reply::Close => Reply::Close,
                            })
                        }
                    })
                };
                match queued {
                    Some(Reply::Result(v)) => ok(&id, v),
                    Some(Reply::Error(e)) => err(&id, &e),
                    Some(Reply::Raw(mut b)) => {
                        b.push(b'\n');
                        b
                    }
                    Some(Reply::Silent) => continue,
                    Some(Reply::Close) => return,
                    None => ok(&id, default_result(&method)),
                }
            }
        };
        if write.write_all(&out).await.is_err() {
            return;
        }
    }
}

fn unauthorized(state: &Mutex<State>, key_file: &Path) {
    let mut s = state.lock().unwrap();
    match s.on_unauthorized {
        OnUnauthorized::Nothing => {}
        OnUnauthorized::HealFile => {
            std::fs::write(key_file, &s.accepted_key).unwrap();
            s.proof_key = s.accepted_key.clone();
        }
        OnUnauthorized::Churn => {
            s.churn += 2;
            s.accepted_key = key_text(s.churn);
            s.proof_key = key_text(s.churn + 1);
            std::fs::write(key_file, &s.proof_key).unwrap();
        }
    }
}

fn ok(id: &Value, result: Value) -> Vec<u8> {
    let mut line = serde_json::to_vec(&json!({"id": id, "ok": true, "result": result})).unwrap();
    line.push(b'\n');
    line
}

fn err(id: &Value, message: &str) -> Vec<u8> {
    let mut line = serde_json::to_vec(&json!({"error": message, "id": id, "ok": false})).unwrap();
    line.push(b'\n');
    line
}
