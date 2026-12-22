// Decisions from the capability probe (Task 1 Steps 5 and 6, spec 7.2). Values marked `pending probe run`
// are conservative defaults until the owner has run `teams-probe files-caps` and `--scratch` on a real account.
//
// - Scope name per call family: drive calls (`/me/drive`, `/drives/...`, uploads, search) use
//   `FILES_SCOPE_NAME`; site calls (`/sites`, `/me/followedSites`) use `SITES_SCOPE_NAME`.
// - `COMMIT_RECHECKS_IF_MATCH`: whether the upload commit re-checks `If-Match` after the session was created.
//   `false` means save-back must use `deferCommit`, re-read the eTag and commit only if it is unchanged (7.5 step 6).
// - `discardCheckout`: availability is unknown until the scratch run; the UI offers it only after it is confirmed.

use std::future::Future;
use std::pin::Pin;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::Value;
use session::{Method, Request, Scope, Session};

pub const GRAPH_V1: &str = "https://graph.microsoft.com/v1.0";

/// Scope name for drive calls. pending probe run (Task 1 Step 5/6)
pub const FILES_SCOPE_NAME: &str = "Files.ReadWrite.All";
/// Scope name for site calls. pending probe run (Task 1 Step 5/6)
pub const SITES_SCOPE_NAME: &str = "Sites.Read.All";
/// Whether the commit of an upload session re-checks `If-Match`. pending probe run (Task 1 Step 5/6)
pub const COMMIT_RECHECKS_IF_MATCH: bool = false;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

const UNRESERVED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// One URL path segment: everything but unreserved characters is percent-encoded.
pub fn segment(text: &str) -> String {
    utf8_percent_encode(text, UNRESERVED).to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Auth {
    /// The session's Graph token.
    Graph,
    /// A pre-authenticated URL (upload session, download): no Authorization header.
    PreAuthenticated,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DriveBody {
    None,
    Json(Value),
    Bytes(Vec<u8>),
}

#[derive(Clone)]
pub struct DriveRequest {
    pub method: Method,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: DriveBody,
    pub auth: Auth,
}

/// Prints the method and the host only: pre-authenticated URLs carry a credential in the path or query.
impl std::fmt::Debug for DriveRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let host = self
            .url
            .split_once("://")
            .map_or("", |(_, rest)| rest.split(['/', '?']).next().unwrap_or(""));
        let body = match &self.body {
            DriveBody::None => "none",
            DriveBody::Json(_) => "json",
            DriveBody::Bytes(_) => "bytes",
        };
        formatter
            .debug_struct("DriveRequest")
            .field("method", &self.method)
            .field("host", &host)
            .field("headers", &self.headers.len())
            .field("body", &body)
            .field("auth", &self.auth)
            .finish()
    }
}

impl DriveRequest {
    pub fn graph(method: Method, url: impl Into<String>) -> Self {
        DriveRequest {
            method,
            url: url.into(),
            headers: Vec::new(),
            body: DriveBody::None,
            auth: Auth::Graph,
        }
    }

    pub fn get(url: impl Into<String>) -> Self {
        Self::graph(Method::Get, url)
    }

    pub fn json(method: Method, url: impl Into<String>, body: Value) -> Self {
        DriveRequest {
            body: DriveBody::Json(body),
            ..Self::graph(method, url)
        }
    }

    pub fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_owned(), value.into()));
        self
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DriveResponse {
    pub status: u16,
    pub body: Value,
    pub bytes: Option<Vec<u8>>,
    pub retry_after: Option<String>,
}

impl DriveResponse {
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// `error.code` of a Graph error body, when it is a short plain identifier.
    pub fn error_code(&self) -> Option<String> {
        let code = self.body.pointer("/error/code")?.as_str()?;
        (code.len() <= 64
            && !code.is_empty()
            && code
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .then(|| code.to_owned())
    }
}

/// Why a request got no answer. Never carries a URL, an id or a token.
#[derive(Debug, thiserror::Error)]
pub enum SendError {
    #[error("the Teams session failed: {0}")]
    Session(String),
    #[error("request not supported: {0}")]
    Unsupported(&'static str),
    #[error("the answer could not be read")]
    Unreadable,
}

pub trait DriveSend: Send + Sync {
    fn send(&self, request: DriveRequest) -> BoxFuture<'_, Result<DriveResponse, SendError>>;
}

/// Production sender: the Teams session. Failed statuses come back as values (`Session::batch`).
#[derive(Clone)]
pub struct SessionSend {
    session: Session,
    scope: Scope,
    sites_scope: Option<Scope>,
}

impl SessionSend {
    pub fn new(session: Session, scope_name: &'static str) -> Self {
        SessionSend {
            session,
            scope: Scope::graph(scope_name),
            sites_scope: None,
        }
    }

    /// Token scope for `/sites` and `/me/followedSites` calls; others keep the drive scope.
    pub fn with_sites_scope(mut self, scope_name: &'static str) -> Self {
        self.sites_scope = Some(Scope::graph(scope_name));
        self
    }

    fn scope_for(&self, url: &str) -> &Scope {
        let path = url.strip_prefix(GRAPH_V1).unwrap_or(url);
        match &self.sites_scope {
            Some(sites) if path.starts_with("/sites") || path.starts_with("/me/followedSites") => {
                sites
            }
            _ => &self.scope,
        }
    }
}

fn to_session_request(request: DriveRequest) -> Result<(Request, bool), SendError> {
    let DriveRequest {
        method,
        url,
        headers,
        body,
        auth,
    } = request;
    let download = auth == Auth::PreAuthenticated && method == Method::Get;
    let built = match (auth, body) {
        (Auth::Graph, DriveBody::None) => Request {
            method,
            headers,
            ..Request::get(url)
        },
        (Auth::Graph, DriveBody::Json(value)) => Request {
            headers,
            ..Request::with_body(method, url, value)
        },
        (Auth::Graph, DriveBody::Bytes(_)) => {
            return Err(SendError::Unsupported(
                "bytes go only to pre-authenticated URLs",
            ));
        }
        (Auth::PreAuthenticated, DriveBody::None) if download => {
            Request::anonymous_binary_get(url, headers)
        }
        (Auth::PreAuthenticated, DriveBody::None) => Request {
            method,
            headers,
            anonymous: true,
            ..Request::get(url)
        },
        (Auth::PreAuthenticated, DriveBody::Bytes(bytes)) => {
            Request::anonymous_bytes(method, url, headers, STANDARD.encode(bytes))
        }
        (Auth::PreAuthenticated, DriveBody::Json(_)) => {
            return Err(SendError::Unsupported(
                "pre-authenticated URLs take bytes, not JSON",
            ));
        }
    };
    Ok((built, download))
}

impl DriveSend for SessionSend {
    fn send(&self, request: DriveRequest) -> BoxFuture<'_, Result<DriveResponse, SendError>> {
        Box::pin(async move {
            let scope = self.scope_for(&request.url).clone();
            let (built, download) = to_session_request(request)?;
            let mut answers = self
                .session
                .batch(&[built], &scope)
                .await
                .map_err(|error| SendError::Session(error.to_string()))?;
            if answers.len() != 1 {
                return Err(SendError::Unreadable);
            }
            let answer = answers.remove(0);
            let success = answer.is_success();
            let (body, bytes) = if download && success {
                let encoded = answer
                    .body
                    .get("base64")
                    .and_then(Value::as_str)
                    .ok_or(SendError::Unreadable)?;
                let bytes = STANDARD
                    .decode(encoded)
                    .map_err(|_| SendError::Unreadable)?;
                (Value::Null, Some(bytes))
            } else {
                (answer.body, None)
            };
            Ok(DriveResponse {
                status: answer.status,
                body,
                bytes,
                retry_after: answer.retry_after,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn segments_encode_everything_but_unreserved() {
        assert_eq!(segment("b!d x/1"), "b%21d%20x%2F1");
        assert_eq!(segment("a-b_c.d~e"), "a-b_c.d~e");
    }

    #[test]
    fn graph_json_keeps_headers_and_pre_authenticated_bytes_are_anonymous() {
        let (json_request, _) = to_session_request(
            DriveRequest::json(Method::Post, "u", json!({"a": 1})).header("If-Match", "\"1\""),
        )
        .unwrap();
        assert!(!json_request.anonymous);
        assert_eq!(json_request.headers.len(), 1);
        let (bytes_request, _) = to_session_request(DriveRequest {
            method: Method::Put,
            url: "u".into(),
            headers: Vec::new(),
            body: DriveBody::Bytes(vec![1, 2, 3]),
            auth: Auth::PreAuthenticated,
        })
        .unwrap();
        assert!(bytes_request.anonymous);
        assert_eq!(bytes_request.body_base64.as_deref(), Some("AQID"));
        let (download, is_download) = to_session_request(DriveRequest {
            method: Method::Get,
            url: "u".into(),
            headers: vec![("Range".into(), "bytes=0-1".into())],
            body: DriveBody::None,
            auth: Auth::PreAuthenticated,
        })
        .unwrap();
        assert!(is_download && download.binary && download.anonymous);
    }

    #[test]
    fn debug_output_shows_the_host_only() {
        let request = DriveRequest::get("https://upload.example/path/secret?tempauth=abc")
            .header("If-Match", "etag-text");
        let shown = format!("{request:?}");
        assert!(shown.contains("upload.example"));
        assert!(
            !shown.contains("secret")
                && !shown.contains("tempauth")
                && !shown.contains("etag-text")
        );
    }

    #[test]
    fn bytes_with_the_graph_token_are_refused() {
        let request = DriveRequest {
            body: DriveBody::Bytes(vec![1]),
            ..DriveRequest::graph(Method::Put, "u")
        };
        assert!(to_session_request(request).is_err());
    }
}
