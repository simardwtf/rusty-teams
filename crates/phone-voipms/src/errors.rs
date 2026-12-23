//! Failure classification. Nothing here ever formats a URL, query, body or `reqwest::Error`.

use phone_core::ProviderError;

/// Why a request did not produce a usable provider answer.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    /// A definite outcome. For a send, nothing was accepted by the provider.
    Provider(ProviderError),
    /// The request may have reached the provider (timeout or broken connection after the
    /// request was written). For reads this is `Unavailable`; for a send it is `Unknown`.
    Ambiguous,
    /// A response arrived but is not a clear provider JSON status (5xx, 3xx, 4xx other than
    /// 429, non-JSON, oversized, no string `status`). Reads report the inner error; a send
    /// may have been processed, so it is `Unknown`.
    Unclear(ProviderError),
}

impl Failure {
    pub(crate) fn into_provider(self) -> ProviderError {
        match self {
            Self::Provider(e) | Self::Unclear(e) => e,
            Self::Ambiguous => ProviderError::Unavailable,
        }
    }
}

/// Rebuilds a transport error from its kind only. The original error (whose `Display`
/// embeds the URL, and with GET the API password) is dropped here and never formatted.
pub(crate) fn classify_transport(e: reqwest::Error) -> Failure {
    if e.is_connect() {
        // Nothing was written: the connection never came up.
        Failure::Provider(ProviderError::Unavailable)
    } else if e.is_decode() {
        Failure::Provider(ProviderError::Malformed)
    } else if e.is_builder() || e.is_redirect() {
        Failure::Provider(ProviderError::Unavailable)
    } else {
        // timeout, request, body: the request may have left.
        Failure::Ambiguous
    }
}

/// Classes of the `status` field of an HTTP 200 answer.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Status {
    Success,
    /// `no_sms`, `no_did`, `no_cdr`, `no_subaccount`: an empty result, not an error.
    Empty,
    NotAllowedIp,
    Failed(ProviderError),
    /// Anything else, with the status string (still to be scrubbed).
    Other(String),
}

pub(crate) fn classify_status(status: &str) -> Status {
    use ProviderError::{BadCredentials, RateLimited, Unavailable};
    match status {
        "success" => Status::Success,
        "no_sms" | "no_did" | "no_cdr" | "no_subaccount" => Status::Empty,
        "ip_not_enabled" => Status::NotAllowedIp,
        // `api_not_enabled` has no dedicated variant in phone-core; it needs the same
        // user action class as bad credentials (fix the account, no retry loop).
        "invalid_credentials" | "missing_credentials" | "api_not_enabled" => {
            Status::Failed(BadCredentials)
        }
        "limit_reached" => Status::Failed(RateLimited),
        "method_maintenance" | "provider_outofservice" | "unavailable_info" | "tls_error" => {
            Status::Failed(Unavailable)
        }
        other => Status::Other(other.to_owned()),
    }
}

/// Human-readable reason for a status that is neither success nor a mapped class.
/// Unknown statuses are returned as received.
pub(crate) fn reason_text(status: &str) -> String {
    match status {
        "sms_toolong" => {
            return format!(
                "the message exceeds {} characters",
                phone_core::SMS_MAX_CHARS
            );
        }
        "sms_failed" => "the provider could not send the message",
        "invalid_did" => "the sending number is not a valid number on this account",
        "invalid_dst" => "the destination number is not valid",
        "non_sufficient_funds" => "the account balance is too low",
        "invalid_date" => "invalid date",
        "invalid_daterange" => "the date range exceeds 92 days",
        "invalid_timezone" => "invalid time zone",
        other => other,
    }
    .to_owned()
}
