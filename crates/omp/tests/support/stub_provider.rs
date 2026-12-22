//! A tiny local OpenAI-compatible `/chat/completions` server for the real-omp
//! tests. A request that offers tools and carries no tool result yet gets one
//! scripted `bash` tool call; any other request gets a plain text answer.

// Each test binary that includes this file uses part of it.
#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

pub struct StubProvider {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<String>>>,
    bodies: Arc<Mutex<Vec<String>>>,
}

impl StubProvider {
    /// Binds a loopback port and serves until dropped. Every `bash` call the
    /// stub scripts runs `command`.
    pub fn start(command: &str) -> Self {
        Self::start_tool("bash", serde_json::json!({ "command": command }))
    }

    pub fn start_tool(name: &str, args: serde_json::Value) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let name = name.to_owned();
        let args = args.to_string();
        {
            let stop = Arc::clone(&stop);
            let requests = Arc::clone(&requests);
            let bodies = Arc::clone(&bodies);
            thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let requests = Arc::clone(&requests);
                            let bodies = Arc::clone(&bodies);
                            let name = name.clone();
                            let args = args.clone();
                            thread::spawn(move || {
                                let _ = serve(stream, &name, &args, &requests, &bodies);
                            });
                        }
                        Err(_) => thread::sleep(Duration::from_millis(20)),
                    }
                }
            });
        }
        Self {
            addr,
            stop,
            requests,
            bodies,
        }
    }

    pub fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    /// `METHOD path` of every request received so far.
    pub fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }

    /// The body of every request received so far (what omp sent the model).
    pub fn bodies(&self) -> Vec<String> {
        self.bodies.lock().unwrap().clone()
    }

    /// A `models.yml` that declares this server as provider `stub` with the
    /// model `stub-model`; its key is read from `STUB_API_KEY`.
    pub fn models_yml(&self) -> String {
        format!(
            "providers:\n  stub:\n    baseUrl: {}\n    apiKey: STUB_API_KEY\n    api: openai-completions\n    models:\n      - id: stub-model\n        name: Stub\n        reasoning: false\n        input: [text]\n        contextWindow: 32000\n        maxTokens: 4096\n",
            self.base_url()
        )
    }
}

impl Drop for StubProvider {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn serve(
    mut stream: TcpStream,
    name: &str,
    args: &str,
    requests: &Mutex<Vec<String>>,
    bodies: &Mutex<Vec<String>>,
) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        if let Some(i) = find(&buf, b"\r\n\r\n") {
            break i;
        }
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let request_line = head.lines().next().unwrap_or("").to_owned();
    requests.lock().unwrap().push(request_line.clone());
    let length = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    while buf.len() < header_end + 4 + length {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = String::from_utf8_lossy(&buf[header_end + 4..]).into_owned();
    bodies.lock().unwrap().push(body.clone());
    let json: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();

    if request_line.starts_with("GET") {
        // `/models` and engine fingerprint probes.
        let list = r#"{"object":"list","data":[{"id":"stub-model","object":"model"}]}"#;
        return respond(&mut stream, "application/json", list);
    }
    let has_tools = json["tools"].as_array().is_some_and(|t| !t.is_empty());
    let has_result = json["messages"]
        .as_array()
        .is_some_and(|m| m.iter().any(|m| m["role"] == "tool"));
    let tool_call = has_tools && !has_result;
    let stream_mode = json["stream"] == true;
    let message = if tool_call {
        serde_json::json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{
                "id": "call_stub_1", "type": "function",
                "function": { "name": name, "arguments": args }
            }]
        })
    } else {
        serde_json::json!({ "role": "assistant", "content": "done" })
    };
    let finish = if tool_call { "tool_calls" } else { "stop" };
    let usage = serde_json::json!({
        "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2
    });
    if !stream_mode {
        let out = serde_json::json!({
            "id": "stub-1", "object": "chat.completion", "created": 0,
            "model": "stub-model",
            "choices": [{ "index": 0, "message": message, "finish_reason": finish }],
            "usage": usage,
        });
        return respond(&mut stream, "application/json", &out.to_string());
    }
    let mut delta = message.clone();
    if let Some(calls) = delta.get_mut("tool_calls").and_then(|c| c.as_array_mut()) {
        calls[0]["index"] = 0.into();
    }
    let first = serde_json::json!({
        "id": "stub-1", "object": "chat.completion.chunk", "created": 0, "model": "stub-model",
        "choices": [{ "index": 0, "delta": delta, "finish_reason": null }],
    });
    let last = serde_json::json!({
        "id": "stub-1", "object": "chat.completion.chunk", "created": 0, "model": "stub-model",
        "choices": [{ "index": 0, "delta": {}, "finish_reason": finish }],
        "usage": usage,
    });
    let sse = format!("data: {first}\n\ndata: {last}\n\ndata: [DONE]\n\n");
    respond(&mut stream, "text/event-stream", &sse)
}

fn respond(stream: &mut TcpStream, content_type: &str, body: &str) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    stream.flush()
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}
