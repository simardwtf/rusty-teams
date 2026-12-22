//! First-run setup state for the phone rail. Pure functions over view-level inputs; the app
//! layer maps the real SIP and provider states into these types.

use phone_core::ProviderError;

/// Oldest baresip release the phone rail supports (Linux package `baresip-core`).
pub const MIN_BARESIP_VERSION: &str = "1.1.0";

/// Whether a usable baresip was found. Detection happens elsewhere (Task 14).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BaresipStatus {
    Missing,
    TooOld { found: String, need: String },
    Found,
}

/// SIP registration as the view sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegState {
    NotConfigured,
    Registering,
    Registered,
    Failed(String),
    /// The server's TLS certificate did not verify. Never retried with verification off.
    CertificateRejected,
}

/// The `NotRegistered` reason for [`RegState::CertificateRejected`] (a locale key).
pub const CERTIFICATE_REJECTED_REASON: &str = "phone.setup.certificate_rejected";

/// How to install baresip: a locale key for the instructions plus the data they interpolate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hint {
    /// Locale key of the platform text.
    pub key: &'static str,
    /// Package or formula name to install.
    pub package: &'static str,
    pub min_version: &'static str,
    /// The installed version when it is too old.
    pub found: Option<String>,
}

impl Hint {
    /// Linux: distro package `baresip-core`; macOS (Homebrew) and Windows are best effort.
    pub fn for_status(status: &BaresipStatus) -> Self {
        let (key, package) = if cfg!(target_os = "linux") {
            ("phone.setup.install.linux", "baresip-core")
        } else if cfg!(target_os = "macos") {
            ("phone.setup.install.macos", "baresip")
        } else {
            ("phone.setup.install.other", "baresip")
        };
        Self {
            key,
            package,
            min_version: MIN_BARESIP_VERSION,
            found: match status {
                BaresipStatus::TooOld { found, .. } => Some(found.clone()),
                _ => None,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupStep {
    Credentials,
    /// Add this address to the provider allowlist; empty when the provider did not report it.
    AllowlistIp(String),
    InstallBaresip(Hint),
    /// Registration pending or failed; the text is the failure, empty when there is none.
    NotRegistered(String),
    Ready,
}

/// The first unmet step: Credentials > AllowlistIp > InstallBaresip > NotRegistered > Ready.
/// `access` is the last provider access result; a credentials failure sends the user back to
/// the credentials step, other provider errors do not block setup.
pub fn setup_step(
    creds: bool,
    access: Option<&ProviderError>,
    baresip: BaresipStatus,
    registration: RegState,
) -> SetupStep {
    if !creds {
        return SetupStep::Credentials;
    }
    match access {
        Some(ProviderError::BadCredentials) => return SetupStep::Credentials,
        Some(ProviderError::NotAllowedIp { seen_ip }) => {
            return SetupStep::AllowlistIp(seen_ip.clone().unwrap_or_default());
        }
        _ => {}
    }
    if baresip != BaresipStatus::Found {
        return SetupStep::InstallBaresip(Hint::for_status(&baresip));
    }
    match registration {
        RegState::Registered => SetupStep::Ready,
        RegState::NotConfigured | RegState::Registering => SetupStep::NotRegistered(String::new()),
        RegState::Failed(why) => SetupStep::NotRegistered(why),
        RegState::CertificateRejected => {
            SetupStep::NotRegistered(CERTIFICATE_REJECTED_REASON.to_owned())
        }
    }
}

/// SMS needs only credentials and an allowed address, not baresip or a registration.
pub fn sms_ready(creds: bool, access: Option<&ProviderError>) -> bool {
    creds
        && !matches!(
            access,
            Some(ProviderError::BadCredentials | ProviderError::NotAllowedIp { .. })
        )
}
