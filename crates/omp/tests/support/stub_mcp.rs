//! A tiny local MCP server over streamable HTTP for the real-omp bridge
//! tests: one `ping` tool that answers `pong`, served the 2025-06-18
//! (handshake-era) way. It checks `Authorization: Bearer <token>` the way the
//! app's own MCP server does (401 otherwise) and records every request, so a
//! test can see what reached it and how.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// One HTTP request the stub received.
#[derive(Debug, Clone)]
pub struct Seen {
    /// `METHOD path`.
    pub line: String,
    pub authorization: Option<String>,
    /// The JSON-RPC method, for a POST.
    pub rpc: Option<String>,
    /// `params.name` of a `tools/call`.
    pub tool: Option<String>,
    /// The raw head (request line and headers) and body.
    pub head: String,
    pub body: String,
}

pub struct StubMcp {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl StubMcp {
    /// Serves until dropped. Only requests carrying `Bearer <token>` are
    /// answered; `instructions` go into the `initialize` result.
    pub fn start(token: &str, instructions: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let bearer = format!("Bearer {token}");
        let instructions = instructions.to_owned();
        {
            let stop = Arc::clone(&stop);
            let seen = Arc::clone(&seen);
            thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let seen = Arc::clone(&seen);
                            let bearer = bearer.clone();
                            let instructions = instructions.clone();
                            thread::spawn(move || {
                                let _ = serve(stream, &bearer, &instructions, &seen);
                            });
                        }
                        Err(_) => thread::sleep(Duration::from_millis(20)),
                    }
                }
            });
        }
        Self { addr, stop, seen }
    }

    pub fn url(&self) -> String {
        format!("http://{}/mcp", self.addr)
    }

    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    /// `tools/call` requests for `tool` that carried the right token.
    pub fn calls(&self, tool: &str) -> usize {
        self.seen()
            .iter()
            .filter(|s| s.rpc.as_deref() == Some("tools/call") && s.tool.as_deref() == Some(tool))
            .count()
    }
}

impl Drop for StubMcp {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().skip(1).find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

/// Reads one request: head, then a `Content-Length` or chunked body.
fn read_request(stream: &mut TcpStream) -> std::io::Result<Option<(String, String)>> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(i) = find(&buf, b"\r\n\r\n") {
            break i;
        }
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut body = buf[head_end + 4..].to_vec();
    if header(&head, "transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        // Read until the terminating zero-size chunk, then decode.
        while find(&body, b"0\r\n\r\n").is_none() {
            let n = stream.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
        let mut decoded = Vec::new();
        let mut rest = &body[..];
        while let Some(i) = find(rest, b"\r\n") {
            let size =
                usize::from_str_radix(String::from_utf8_lossy(&rest[..i]).trim(), 16).unwrap_or(0);
            if size == 0 {
                break;
            }
            let start = i + 2;
            decoded.extend_from_slice(&rest[start..(start + size).min(rest.len())]);
            rest = &rest[(start + size + 2).min(rest.len())..];
        }
        body = decoded;
    } else {
        let length = header(&head, "content-length")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        while body.len() < length {
            let n = stream.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
    }
    Ok(Some((head, String::from_utf8_lossy(&body).into_owned())))
}

fn serve(
    mut stream: TcpStream,
    bearer: &str,
    instructions: &str,
    seen: &Mutex<Vec<Seen>>,
) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let Some((head, body)) = read_request(&mut stream)? else {
        return Ok(());
    };
    let line = head.lines().next().unwrap_or_default().to_owned();
    let line = line
        .rsplit_once(' ')
        .map_or(line.clone(), |(l, _)| l.to_owned());
    let authorization = header(&head, "authorization").map(str::to_owned);
    let json: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
    let rpc = json["method"].as_str().map(str::to_owned);
    let tool = json["params"]["name"].as_str().map(str::to_owned);
    seen.lock().unwrap().push(Seen {
        line: line.clone(),
        authorization: authorization.clone(),
        rpc: rpc.clone(),
        tool,
        head: head.clone(),
        body: body.clone(),
    });
    if authorization.as_deref() != Some(bearer) {
        return respond(&mut stream, "401 Unauthorized", None, "");
    }
    if !line.starts_with("POST") {
        // No GET listener, nothing to DELETE.
        return respond(&mut stream, "405 Method Not Allowed", None, "");
    }
    let id = json.get("id").cloned();
    let Some(id) = id else {
        // A notification.
        return respond(&mut stream, "202 Accepted", None, "");
    };
    let result = match rpc.as_deref() {
        Some("initialize") => serde_json::json!({
            "protocolVersion": json["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": { "name": "stub-teams", "version": "0.1.0" },
            "instructions": instructions,
        }),
        Some("tools/list") => serde_json::json!({
            "tools": [{
                "name": "ping",
                "description": "Answers pong.",
                "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
            }]
        }),
        Some("tools/call") => serde_json::json!({
            "content": [{ "type": "text", "text": "pong" }],
            "isError": false
        }),
        Some("ping") => serde_json::json!({}),
        _ => {
            // `server/discover` and anything else: not a modern server.
            let error = serde_json::json!({
                "jsonrpc": "2.0", "id": id,
                "error": { "code": -32601, "message": "Method not found" }
            });
            return respond(&mut stream, "400 Bad Request", None, &error.to_string());
        }
    };
    let out = serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result });
    respond(
        &mut stream,
        "200 OK",
        Some("stub-session-1"),
        &out.to_string(),
    )
}

fn respond(
    stream: &mut TcpStream,
    status: &str,
    session: Option<&str>,
    body: &str,
) -> std::io::Result<()> {
    let session = session
        .map(|s| format!("Mcp-Session-Id: {s}\r\n"))
        .unwrap_or_default();
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{session}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    stream.flush()
}
