use std::fmt;
use std::future::Future;
use std::pin::Pin;

use chrono::{DateTime, Utc};

use crate::number::PhoneNumber;

/// Boxed future so provider traits stay object safe (`Arc<dyn SmsProvider>`).
pub type ProviderFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, ProviderError>> + Send + 'a>>;

/// Provider failure. Carries no secrets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderError {
    /// Credentials fine, caller address not on the provider allowlist.
    NotAllowedIp {
        seen_ip: Option<String>,
    },
    BadCredentials,
    RateLimited,
    Unavailable,
    Rejected(String),
    Malformed,
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAllowedIp { seen_ip: Some(ip) } => {
                write!(f, "this address ({ip}) is not on the provider allowlist")
            }
            Self::NotAllowedIp { seen_ip: None } => {
                f.write_str("this address is not on the provider allowlist")
            }
            Self::BadCredentials => f.write_str("the provider rejected the credentials"),
            Self::RateLimited => f.write_str("the provider is rate limiting requests"),
            Self::Unavailable => f.write_str("the provider is unavailable"),
            Self::Rejected(r) => write!(f, "the provider rejected the request: {r}"),
            Self::Malformed => f.write_str("the provider answered with an unexpected response"),
        }
    }
}

impl std::error::Error for ProviderError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendOutcome {
    Sent {
        provider_id: String,
    },
    Rejected {
        reason: String,
    },
    /// Ambiguous failure after the request left; never auto-retried.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessReport {
    /// Address the provider sees for this client, when it reports one.
    pub seen_ip: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderNumber {
    pub e164: PhoneNumber,
    pub provider_ref: String,
    pub sms_enabled: bool,
    pub sip_username: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutgoingSms {
    pub own: PhoneNumber,
    pub peer: PhoneNumber,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchQuery {
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub did: Option<PhoneNumber>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Incoming,
    Outgoing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderSms {
    pub provider_id: String,
    pub direction: Direction,
    pub own: PhoneNumber,
    pub peer: PhoneNumber,
    pub body: String,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Tls,
}

/// SIP registration data. The password comes from the keyring, never from here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SipRegistration {
    pub host: String,
    pub port: u16,
    pub transport: Transport,
    pub srtp_mandatory: bool,
    pub username: String,
}

pub trait SmsProvider: Send + Sync {
    fn check_access(&self) -> ProviderFuture<'_, AccessReport>;
    fn list_numbers(&self) -> ProviderFuture<'_, Vec<ProviderNumber>>;
    fn send_sms<'a>(&'a self, sms: &'a OutgoingSms) -> ProviderFuture<'a, SendOutcome>;
    fn fetch_sms(&self, query: FetchQuery) -> ProviderFuture<'_, Vec<ProviderSms>>;
}

pub trait SipProvider: Send + Sync {
    fn sip_settings<'a>(
        &'a self,
        number: &'a ProviderNumber,
    ) -> ProviderFuture<'a, SipRegistration>;
}
