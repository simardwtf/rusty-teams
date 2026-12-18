//! OS keyring storage for the phone rail secrets (API password, SIP passwords).
//!
//! Entries live under service `rusty-teams.phone`: `<account_id>.api` and
//! `<account_id>.sip.<username>`. Errors never carry a secret value.

use std::fmt;

use phone_core::{Scrubber, Secret};

use crate::caldav_credentials::redact_secret_text;

const SERVICE: &str = "rusty-teams.phone";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredError {
    Missing,
    Keyring(String),
}

impl fmt::Display for CredError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str("no stored phone credential"),
            Self::Keyring(e) => write!(f, "keyring error: {e}"),
        }
    }
}

impl std::error::Error for CredError {}

impl From<keyring::Error> for CredError {
    fn from(e: keyring::Error) -> Self {
        match e {
            keyring::Error::NoEntry => Self::Missing,
            other => Self::Keyring(other.to_string()),
        }
    }
}

fn api_entry_name(account: &str) -> String {
    format!("{account}.api")
}

fn sip_entry_name(account: &str, username: &str) -> String {
    format!("{account}.sip.{username}")
}

fn set(service: &str, name: &str, pw: &Secret) -> Result<(), CredError> {
    // Sync callers never wait; the async wrappers below hold the turn.
    let _turn = store::try_keyring_lock();
    let entry = keyring::Entry::new(service, name)?;
    entry.set_password(pw.expose())?;
    Ok(())
}

fn get(service: &str, name: &str) -> Result<Secret, CredError> {
    let _turn = store::try_keyring_lock();
    let entry = keyring::Entry::new(service, name)?;
    Ok(Secret::new(entry.get_password()?))
}

fn delete(service: &str, name: &str) -> Result<(), CredError> {
    let _turn = store::try_keyring_lock();
    let entry = keyring::Entry::new(service, name)?;
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

pub fn store_api_password(account: &str, pw: &Secret) -> Result<(), CredError> {
    set(SERVICE, &api_entry_name(account), pw)
}

pub fn load_api_password(account: &str) -> Result<Secret, CredError> {
    get(SERVICE, &api_entry_name(account))
}

pub fn store_sip_password(account: &str, username: &str, pw: &Secret) -> Result<(), CredError> {
    set(SERVICE, &sip_entry_name(account, username), pw)
}

pub fn load_sip_password(account: &str, username: &str) -> Result<Secret, CredError> {
    get(SERVICE, &sip_entry_name(account, username))
}

/// Removes the API password and every listed SIP password; absent entries are fine.
/// Attempts all deletions and reports the first failure.
pub fn delete_account_secrets(account: &str, sip_usernames: &[String]) -> Result<(), CredError> {
    delete_account_secrets_in(SERVICE, account, sip_usernames)
}

fn delete_account_secrets_in(
    service: &str,
    account: &str,
    sip_usernames: &[String],
) -> Result<(), CredError> {
    let mut first = delete(service, &api_entry_name(account));
    for u in sip_usernames {
        let r = delete(service, &sip_entry_name(account, u));
        if first.is_ok() {
            first = r;
        }
    }
    first
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, CredError> + Send + 'static,
) -> Result<T, CredError> {
    tokio::task::spawn_blocking(move || {
        let _turn = store::keyring_lock();
        f()
    })
    .await
    .map_err(|e| CredError::Keyring(e.to_string()))?
}

pub async fn store_api_password_async(account: String, pw: Secret) -> Result<(), CredError> {
    blocking(move || store_api_password(&account, &pw)).await
}

pub async fn load_api_password_async(account: String) -> Result<Secret, CredError> {
    blocking(move || load_api_password(&account)).await
}

pub async fn store_sip_password_async(
    account: String,
    username: String,
    pw: Secret,
) -> Result<(), CredError> {
    blocking(move || store_sip_password(&account, &username, &pw)).await
}

pub async fn load_sip_password_async(
    account: String,
    username: String,
) -> Result<Secret, CredError> {
    blocking(move || load_sip_password(&account, &username)).await
}

pub async fn delete_account_secrets_async(
    account: String,
    sip_usernames: Vec<String>,
) -> Result<(), CredError> {
    blocking(move || delete_account_secrets(&account, &sip_usernames)).await
}

/// Builds a scrubber holding the account's API password and the given SIP passwords.
/// Missing entries are skipped; a keyring failure leaves the scrubber without them.
pub fn scrubber_for(account: &str, sip_usernames: &[String]) -> Scrubber {
    let mut s = Scrubber::default();
    if let Ok(pw) = load_api_password(account) {
        s.add(&pw);
    }
    for u in sip_usernames {
        if let Ok(pw) = load_sip_password(account, u) {
            s.add(&pw);
        }
    }
    s
}

/// Diagnostic-safe text: URL userinfo masked, then every registered secret and
/// `api_password=` parameter scrubbed.
pub fn redact(text: &str, scrubber: &Scrubber) -> String {
    scrubber.scrub(&redact_secret_text(text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use phone_core::{ProviderError, SendOutcome};

    #[test]
    fn entry_names_follow_the_scheme() {
        assert_eq!(SERVICE, "rusty-teams.phone");
        assert_eq!(api_entry_name("acc1"), "acc1.api");
        assert_eq!(
            sip_entry_name("acc1", "123456_main"),
            "acc1.sip.123456_main"
        );
    }

    #[test]
    fn keyring_round_trip() {
        if std::env::var("PHONE_KEYRING_TEST").as_deref() != Ok("1") {
            return;
        }
        let svc = "rusty-teams.phone.test";
        let account = "test-account";
        let users = vec!["sub1".to_owned()];
        let _ = delete_account_secrets_in(svc, account, &users);
        let api = Secret::new("api-pw-fixture".into());
        let sip = Secret::new("sip-pw-fixture".into());
        let result = (|| {
            set(svc, &api_entry_name(account), &api)?;
            set(svc, &sip_entry_name(account, "sub1"), &sip)?;
            assert_eq!(
                get(svc, &api_entry_name(account)).unwrap().expose(),
                "api-pw-fixture"
            );
            assert_eq!(
                get(svc, &sip_entry_name(account, "sub1")).unwrap().expose(),
                "sip-pw-fixture"
            );
            Ok::<_, CredError>(())
        })();
        delete_account_secrets_in(svc, account, &users).unwrap();
        assert!(matches!(
            get(svc, &api_entry_name(account)),
            Err(CredError::Missing)
        ));
        result.unwrap();
    }

    #[test]
    fn missing_entry_is_missing_not_error_text_with_value() {
        let e: CredError = keyring::Error::NoEntry.into();
        assert_eq!(e, CredError::Missing);
        assert!(!e.to_string().is_empty());
        let other: CredError = keyring::Error::Invalid("attr".into(), "reason".into()).into();
        assert!(matches!(other, CredError::Keyring(_)));
    }

    fn scrubber(api: &str, sip: &str) -> Scrubber {
        let mut s = Scrubber::default();
        s.add(&Secret::new(api.into()));
        s.add(&Secret::new(sip.into()));
        s
    }

    #[test]
    fn redact_removes_api_and_sip_passwords_and_userinfo() {
        let s = scrubber("ApiPw#9z", "SipPw!7q");
        let out = redact(
            "GET https://joe:UserinfoPw@api.example/?api_password=ApiPw#9z&x=1 sip SipPw!7q ApiPw#9z",
            &s,
        );
        for secret in ["ApiPw#9z", "SipPw!7q", "UserinfoPw"] {
            assert!(!out.contains(secret), "{out}");
        }
        assert!(out.contains("***"));
    }

    #[test]
    fn all_phone_error_types_display_without_secrets() {
        const API: &str = "planted-api-secret-1";
        const SIP: &str = "planted-sip-secret-2";
        let s = scrubber(API, SIP);
        let texts: Vec<String> = vec![
            ProviderError::Rejected(format!("bad {API}")).to_string(),
            ProviderError::NotAllowedIp {
                seen_ip: Some(format!("192.0.2.1 {SIP}")),
            }
            .to_string(),
            ProviderError::BadCredentials.to_string(),
            ProviderError::RateLimited.to_string(),
            ProviderError::Unavailable.to_string(),
            ProviderError::Malformed.to_string(),
            ProviderError::NotAllowedIp { seen_ip: None }.to_string(),
            format!(
                "{:?}",
                SendOutcome::Rejected {
                    reason: format!("no {SIP}")
                }
            ),
            format!("{:?}", ProviderError::Rejected(format!("x {API}"))),
            phone_store::Error::Corrupt(format!("number {SIP}")).to_string(),
            phone_store::Error::Io {
                path: format!("/tmp/{API}/phone.db"),
                source: std::io::Error::other(format!("denied {SIP}")),
            }
            .to_string(),
            phone_store::Error::SchemaTooNew {
                found: 9,
                supported: 1,
            }
            .to_string(),
            CredError::Missing.to_string(),
            CredError::Keyring(format!("backend said {API}")).to_string(),
        ];
        for t in texts {
            let out = redact(&t, &s);
            assert!(!out.contains(API) && !out.contains(SIP), "{out}");
        }
        // Constructed without any secret: Display must never contain one.
        assert!(!CredError::Missing.to_string().contains(API));
    }
}
