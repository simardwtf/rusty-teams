//! Minimal HTTP/1.1 stub of the VoIP.ms REST endpoint. One request per connection.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// What the stub does with a request after reading it completely.
pub enum Reply {
    /// HTTP 200 with this body.
    Json(String),
    /// Arbitrary status and body.
    Http(u16, String),
    /// Read the request, then stall without answering.
    Stall,
    /// Read the request, then drop the connection without answering.
    Hangup,
}

impl Reply {
    pub fn json(s: &str) -> Reply {
        Reply::Json(s.to_owned())
    }
    pub fn status(status: &str) -> Reply {
        Reply::Json(format!(r#"{{"status":"{status}"}}"#))
    }
}

#[derive(Clone, Debug)]
pub struct Recorded {
    /// HTTP verb as received.
    pub verb: String,
    /// Raw query string of the request line (empty when none).
    pub query: String,
    /// Raw body.
    pub body: String,
    /// Parameters from the query (GET) or the form body (POST).
    pub params: HashMap<String, String>,
}

impl Recorded {
    pub fn param(&self, k: &str) -> Option<&str> {
        self.params.get(k).map(String::as_str)
    }
    pub fn voipms_method(&self) -> &str {
        self.param("method").unwrap_or("")
    }
}

type Handler = Box<dyn Fn(&Recorded) -> Reply + Send + Sync>;

pub struct Stub {
    pub url: url::Url,
    pub requests: Arc<Mutex<Vec<Recorded>>>,
}

impl Stub {
    pub async fn start(handler: impl Fn(&Recorded) -> Reply + Send + Sync + 'static) -> Stub {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let handler: Arc<Handler> = Arc::new(Box::new(handler));
        let rec = requests.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let handler = handler.clone();
                let rec = rec.clone();
                tokio::spawn(async move {
                    let Some(req) = read_request(&mut sock).await else {
                        return;
                    };
                    rec.lock().unwrap().push(req.clone());
                    let (status, body) = match handler(&req) {
                        Reply::Json(b) => (200, b),
                        Reply::Http(s, b) => (s, b),
                        Reply::Stall => {
                            tokio::time::sleep(Duration::from_secs(60)).await;
                            return;
                        }
                        Reply::Hangup => return,
                    };
                    let head = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(body.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        Stub {
            url: url::Url::parse(&format!("http://{addr}/api/v1/rest.php")).unwrap(),
            requests,
        }
    }

    /// Scripted by VoIP.ms method name; unscripted methods answer `invalid_method`.
    pub async fn scripted(script: Vec<(&'static str, Reply)>) -> Stub {
        let script = Mutex::new(script);
        Stub::start(move |r| {
            let mut s = script.lock().unwrap();
            match s.iter().position(|(m, _)| *m == r.voipms_method()) {
                Some(i) => {
                    // Clone-by-kind: replies are consumed unless they are the last for the method.
                    let last = s.iter().filter(|(m, _)| *m == r.voipms_method()).count() == 1;
                    if last {
                        clone_reply(&s[i].1)
                    } else {
                        s.remove(i).1
                    }
                }
                None => Reply::status("invalid_method"),
            }
        })
        .await
    }

    pub fn recorded(&self) -> Vec<Recorded> {
        self.requests.lock().unwrap().clone()
    }
}

fn clone_reply(r: &Reply) -> Reply {
    match r {
        Reply::Json(b) => Reply::Json(b.clone()),
        Reply::Http(s, b) => Reply::Http(*s, b.clone()),
        Reply::Stall => Reply::Stall,
        Reply::Hangup => Reply::Hangup,
    }
}

/// An address with nothing listening.
pub async fn dead_url() -> url::Url {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    drop(l);
    url::Url::parse(&format!("http://{addr}/api/v1/rest.php")).unwrap()
}

async fn read_request(sock: &mut tokio::net::TcpStream) -> Option<Recorded> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        let n = sock.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let verb = first.next()?.to_owned();
    let target = first.next()?;
    let query = target
        .split_once('?')
        .map(|(_, q)| q)
        .unwrap_or("")
        .to_owned();
    let len: usize = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse().ok())
        .unwrap_or(0);
    while buf.len() < head_end + len {
        let n = sock.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = String::from_utf8_lossy(&buf[head_end..head_end + len]).into_owned();
    let src = if verb == "POST" { &body } else { &query };
    let params = url::form_urlencoded::parse(src.as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    Some(Recorded {
        verb,
        query,
        body,
        params,
    })
}
