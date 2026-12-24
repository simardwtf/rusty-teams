use std::fmt;
use std::time::Duration;

use chrono::{Days, NaiveDate};
use phone_core::{
    AccessReport, Direction, FetchQuery, NumberRoute, OutgoingSms, ProviderError, ProviderFuture,
    ProviderNumber, ProviderSms, Scrubber, Secret, SendOutcome, SipAccount, SipProvider,
    SipRegistration, SmsProvider, Transport,
};
use reqwest::StatusCode;
use serde_json::Value;
use url::Url;

use crate::errors::{Failure, Status, classify_status, classify_transport, reason_text};
use crate::wire;

/// Rows requested per `getSMS` call (the provider default is 50). A window that returns this
/// many rows may have been cut off and is bisected.
pub const GET_SMS_LIMIT: usize = 1000;

/// Longest `getSMS` window in days, both ends included. The provider rejects ranges over 92.
pub const MAX_WINDOW_DAYS: i64 = 92;

/// SIP over TLS port of VoIP.ms servers.
const SIP_TLS_PORT: u16 = 5061;

/// Largest response body read; a bigger answer is not a provider answer.
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Longest provider status text surfaced in a `Rejected` reason.
const MAX_REASON_CHARS: usize = 80;

/// How a request is carried. The two sources disagree on whether the endpoint accepts POST
/// (spike notes, "Transport and authentication"); a probe with a real account decides. Both are
/// implemented and redacted identically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpMethod {
    /// Parameters in the query string (password in the URL).
    Get,
    /// Parameters as a form body.
    Post,
}

/// The one probe-dependent decision: provisional GET (spike notes, S1). Flip after the probe.
pub const DEFAULT_HTTP_METHOD: HttpMethod = HttpMethod::Get;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    pub connect: Duration,
    pub total: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(10),
            total: Duration::from_secs(30),
        }
    }
}

/// A VoIP.ms point of presence from `getServersInfo` (field names doc only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SipServer {
    pub pop: String,
    pub name: String,
    /// Device hostname such as `montreal1.voip.ms`.
    pub hostname: String,
    pub country: String,
}

pub struct VoipMsClient {
    http: reqwest::Client,
    base_url: Url,
    user: String,
    password: Secret,
    scrubber: Scrubber,
    method: HttpMethod,
    /// Device hostname used by `sip_settings`. The app picks one entry of [`servers`]
    /// (`SipServer::hostname`) and passes it to [`with_sip_server`]; the client does not guess.
    ///
    /// [`servers`]: VoipMsClient::servers
    /// [`with_sip_server`]: VoipMsClient::with_sip_server
    sip_server: Option<String>,
}

impl fmt::Debug for VoipMsClient {
    /// Host and transport only: no user, password, path or query.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VoipMsClient")
            .field("host", &self.base_url.host_str())
            .field("method", &self.method)
            .finish_non_exhaustive()
    }
}

/// Successful HTTP answer with a `status` string.
struct Answer {
    status: String,
    body: Value,
}

enum Reply {
    Success(Value),
    /// `no_sms`, `no_did`, `no_cdr` and friends.
    Empty(String),
}

impl VoipMsClient {
    /// `base_url` is the full endpoint, `https://voip.ms/api/v1/rest.php`. TLS certificates
    /// are always verified; plain `http` exists only for loopback stubs.
    pub fn new(base_url: Url, user: String, password: Secret, timeouts: Timeouts) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(timeouts.connect)
            .timeout(timeouts.total)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("reqwest client with default TLS configuration");
        let mut scrubber = Scrubber::default();
        scrubber.add(&password);
        Self {
            http,
            base_url,
            user,
            password,
            scrubber,
            method: DEFAULT_HTTP_METHOD,
            sip_server: None,
        }
    }

    pub fn with_http_method(mut self, method: HttpMethod) -> Self {
        self.method = method;
        self
    }

    /// Sets the device hostname that `sip_settings` reports (e.g. `montreal1.voip.ms`).
    pub fn with_sip_server(mut self, hostname: String) -> Self {
        self.sip_server = Some(hostname);
        self
    }

    /// The address VoIP.ms sees for this client (the one to allowlist).
    pub async fn get_ip(&self) -> Result<String, ProviderError> {
        match self
            .call("getIP", &[])
            .await
            .map_err(Failure::into_provider)?
        {
            Reply::Success(v) => wire::parse_ip(&v).ok_or(ProviderError::Malformed),
            Reply::Empty(_) => Err(ProviderError::Malformed),
        }
    }

    pub async fn servers(&self) -> Result<Vec<SipServer>, ProviderError> {
        match self
            .call("getServersInfo", &[])
            .await
            .map_err(Failure::into_provider)?
        {
            Reply::Success(v) => wire::parse_servers(&v).ok_or(ProviderError::Malformed),
            Reply::Empty(_) => Ok(Vec::new()),
        }
    }

    /// SIP sub accounts (`getSubAccounts`); the account passwords in the answer are not read.
    pub async fn sip_accounts(&self) -> Result<Vec<SipAccount>, ProviderError> {
        match self
            .call("getSubAccounts", &[])
            .await
            .map_err(Failure::into_provider)?
        {
            Reply::Success(v) => wire::parse_sub_accounts(&v).ok_or(ProviderError::Malformed),
            Reply::Empty(_) => Ok(Vec::new()),
        }
    }

    /// Point of presence and SIP user of every number (`getDIDsInfo`).
    pub async fn number_routes(&self) -> Result<Vec<NumberRoute>, ProviderError> {
        match self
            .call("getDIDsInfo", &[])
            .await
            .map_err(Failure::into_provider)?
        {
            Reply::Success(v) => wire::parse_routes(&v).ok_or(ProviderError::Malformed),
            Reply::Empty(_) => Ok(Vec::new()),
        }
    }

    /// One request, no status interpretation beyond "an object with a string `status`".
    async fn exec(&self, method: &str, extra: &[(&str, String)]) -> Result<Answer, Failure> {
        let mut params: Vec<(&str, &str)> = vec![
            ("api_username", self.user.as_str()),
            ("api_password", self.password.expose()),
            ("method", method),
        ];
        params.extend(extra.iter().map(|(k, v)| (*k, v.as_str())));
        let req = match self.method {
            HttpMethod::Get => self.http.get(self.base_url.clone()).query(&params),
            HttpMethod::Post => self.http.post(self.base_url.clone()).form(&params),
        };
        let resp = req.send().await.map_err(classify_transport)?;
        let code = resp.status();
        if code == StatusCode::TOO_MANY_REQUESTS {
            return Err(Failure::Provider(ProviderError::RateLimited));
        }
        if !code.is_success() {
            // 5xx, or 3xx/4xx such as a CDN challenge page: no provider answer.
            return Err(Failure::Unclear(ProviderError::Unavailable));
        }
        let mut bytes = Vec::new();
        let mut resp = resp;
        while let Some(chunk) = resp.chunk().await.map_err(classify_transport)? {
            if bytes.len() + chunk.len() > MAX_BODY_BYTES {
                return Err(Failure::Unclear(ProviderError::Malformed));
            }
            bytes.extend_from_slice(&chunk);
        }
        let body: Value = serde_json::from_slice(&bytes)
            .map_err(|_| Failure::Unclear(ProviderError::Malformed))?;
        let status = body
            .get("status")
            .and_then(Value::as_str)
            .ok_or(Failure::Unclear(ProviderError::Malformed))?
            .to_owned();
        Ok(Answer { status, body })
    }

    /// `exec` plus status mapping. `ip_not_enabled` triggers a follow-up `getIP`.
    async fn call(&self, method: &str, extra: &[(&str, String)]) -> Result<Reply, Failure> {
        let Answer { status, body } = self.exec(method, extra).await?;
        match classify_status(&status) {
            Status::Success => Ok(Reply::Success(body)),
            Status::Empty => Ok(Reply::Empty(status)),
            Status::NotAllowedIp => Err(Failure::Provider(ProviderError::NotAllowedIp {
                seen_ip: self.seen_ip().await,
            })),
            Status::Failed(e) => Err(Failure::Provider(e)),
            Status::Other(s) => {
                // Scrub first, then truncate: a secret must not survive as a cut fragment.
                let reason: String = self
                    .scrubber
                    .scrub(&reason_text(&s))
                    .chars()
                    .take(MAX_REASON_CHARS)
                    .collect();
                Err(Failure::Provider(ProviderError::Rejected(reason)))
            }
        }
    }

    async fn seen_ip(&self) -> Option<String> {
        let a = self.exec("getIP", &[]).await.ok()?;
        (a.status == "success").then(|| wire::parse_ip(&a.body))?
    }

    async fn fetch_window(
        &self,
        from: NaiveDate,
        to: NaiveDate,
        kind: Option<Direction>,
        did: Option<&str>,
    ) -> Result<(Vec<ProviderSms>, usize), ProviderError> {
        let mut extra = vec![
            ("from", from.format("%Y-%m-%d").to_string()),
            ("to", to.format("%Y-%m-%d").to_string()),
            // Explicit UTC: the provider's default zone is undocumented.
            ("timezone", "0".to_owned()),
            ("limit", GET_SMS_LIMIT.to_string()),
        ];
        if let Some(d) = kind {
            let t = if d == Direction::Incoming { "1" } else { "0" };
            extra.push(("type", t.to_owned()));
        }
        if let Some(d) = did {
            extra.push(("did", d.to_owned()));
        }
        match self
            .call("getSMS", &extra)
            .await
            .map_err(Failure::into_provider)?
        {
            Reply::Empty(_) => Ok((Vec::new(), 0)),
            Reply::Success(v) => wire::parse_sms(&v).ok_or(ProviderError::Malformed),
        }
    }

    /// Day-granular fetch (UTC dates of `from` and `to`, both included): windows of at most
    /// `MAX_WINDOW_DAYS`; a window that fills `GET_SMS_LIMIT` is bisected by day, then a full
    /// single day is split by direction, and if that is still full the call fails instead of
    /// returning a truncated list. Rows are not filtered to the exact instants.
    async fn fetch(&self, q: FetchQuery) -> Result<Vec<ProviderSms>, ProviderError> {
        let (from, to) = (q.from.date_naive(), q.to.date_naive());
        let did = q.did.as_ref().map(wire::to_wire);
        let mut stack = Vec::new();
        let mut start = from;
        while start <= to {
            let end = start
                .checked_add_days(Days::new(MAX_WINDOW_DAYS as u64 - 1))
                .map_or(to, |e| e.min(to));
            stack.push((start, end, None));
            let Some(next) = end.succ_opt() else { break };
            start = next;
        }
        stack.reverse(); // pop the earliest window first
        let mut out = Vec::new();
        while let Some((f, t, kind)) = stack.pop() {
            let (rows, raw) = self.fetch_window(f, t, kind, did.as_deref()).await?;
            if raw < GET_SMS_LIMIT {
                out.extend(rows);
            } else if f < t {
                let mid = f + (t - f) / 2;
                stack.push((mid.succ_opt().unwrap_or(t), t, kind));
                stack.push((f, mid, kind));
            } else if kind.is_none() {
                stack.push((f, t, Some(Direction::Incoming)));
                stack.push((f, t, Some(Direction::Outgoing)));
            } else {
                return Err(ProviderError::Rejected(format!(
                    "more than {GET_SMS_LIMIT} messages in one day and direction"
                )));
            }
        }
        out.sort_by_key(|s| s.at);
        Ok(out)
    }

    /// `Err` only when the message was definitely not sent (connect failure, 429, JSON-declared
    /// credential, allowlist, limit or maintenance status). Any other failure after the request
    /// was written is `Ok(Unknown)`.
    async fn send(&self, sms: &OutgoingSms) -> Result<SendOutcome, ProviderError> {
        let extra = [
            ("did", wire::to_wire(&sms.own)),
            ("dst", wire::to_wire(&sms.peer)),
            ("message", sms.body.clone()),
        ];
        match self.call("sendSMS", &extra).await {
            Ok(Reply::Success(v)) => Ok(match wire::parse_sent_id(&v) {
                Some(provider_id) => SendOutcome::Sent { provider_id },
                // Accepted but no id to reconcile by: never resend.
                None => SendOutcome::Unknown,
            }),
            Ok(Reply::Empty(status)) => Ok(SendOutcome::Rejected {
                reason: reason_text(&status),
            }),
            Err(Failure::Ambiguous | Failure::Unclear(_)) => Ok(SendOutcome::Unknown),
            Err(Failure::Provider(ProviderError::Rejected(reason))) => {
                Ok(SendOutcome::Rejected { reason })
            }
            Err(Failure::Provider(e)) => Err(e),
        }
    }
}

impl SmsProvider for VoipMsClient {
    /// Read-only `getDIDsInfo` proves credentials and the allowlist; `getIP` adds the address.
    fn check_access(&self) -> ProviderFuture<'_, AccessReport> {
        Box::pin(async move {
            self.call("getDIDsInfo", &[])
                .await
                .map_err(Failure::into_provider)?;
            Ok(AccessReport {
                seen_ip: self.seen_ip().await,
            })
        })
    }

    fn list_numbers(&self) -> ProviderFuture<'_, Vec<ProviderNumber>> {
        Box::pin(async move {
            match self
                .call("getDIDsInfo", &[])
                .await
                .map_err(Failure::into_provider)?
            {
                Reply::Success(v) => wire::parse_dids(&v).ok_or(ProviderError::Malformed),
                Reply::Empty(_) => Ok(Vec::new()),
            }
        })
    }

    /// `Err` means not sent; `Ok(Unknown)` means the message may have been sent (timeout, broken
    /// connection, 5xx/3xx/4xx other than 429, or a 200 without a JSON `status`).
    fn send_sms<'a>(&'a self, sms: &'a OutgoingSms) -> ProviderFuture<'a, SendOutcome> {
        Box::pin(self.send(sms))
    }

    fn fetch_sms(&self, query: FetchQuery) -> ProviderFuture<'_, Vec<ProviderSms>> {
        Box::pin(self.fetch(query))
    }
}

impl SipProvider for VoipMsClient {
    /// TLS on 5061 with mandatory SRTP, to the hostname set with `with_sip_server` and the
    /// number's SIP username (from the DID routing `account:<user>`).
    fn sip_settings<'a>(
        &'a self,
        number: &'a ProviderNumber,
    ) -> ProviderFuture<'a, SipRegistration> {
        Box::pin(async move {
            let host = self
                .sip_server
                .clone()
                .ok_or_else(|| ProviderError::Rejected("no SIP server has been selected".into()))?;
            let username = number
                .sip_username
                .clone()
                .ok_or_else(|| ProviderError::Rejected("this number has no SIP account".into()))?;
            Ok(SipRegistration {
                host,
                port: SIP_TLS_PORT,
                transport: Transport::Tls,
                srtp_mandatory: true,
                username,
            })
        })
    }
}
