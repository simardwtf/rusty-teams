//! OS keyring for the custom models configured in the app's omp profile.
//! Standard provider sign-in is handled separately by `omp login`.

use std::io;

use omp::{CustomProvider, ProfileDir, SecretString, models};

const SERVICE: &str = "rusty-teams-omp";

#[derive(Debug)]
pub struct KeyringUnavailable;

impl std::fmt::Display for KeyringUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the OS keyring is unavailable")
    }
}

impl std::error::Error for KeyringUnavailable {}

fn entry(profile: &ProfileDir, provider: &str) -> Result<keyring::Entry, KeyringUnavailable> {
    // The profile root ends in the app account's stable id.
    let id = profile
        .root()
        .file_name()
        .and_then(|id| id.to_str())
        .ok_or(KeyringUnavailable)?;
    keyring::Entry::new(SERVICE, &format!("{id}/{provider}")).map_err(|_| KeyringUnavailable)
}

/// Run on the blocking pool. A keyring failure does not publish a new
/// models file or leak backend details into the app's error messages.
pub fn save(
    profile: &ProfileDir,
    provider: &CustomProvider,
    key: Option<SecretString>,
) -> io::Result<()> {
    match key {
        None => models::write_custom_provider(profile, provider),
        Some(key) => {
            models::write_custom_provider_with_key(profile, provider, key.expose(), |value| {
                let _turn = store::keyring_lock();
                entry(profile, &provider.name)
                    .and_then(|entry| entry.set_password(value).map_err(|_| KeyringUnavailable))
                    .map_err(io::Error::other)
            })
        }
    }
}

/// Run on the blocking pool. No entry or an inaccessible keyring means no
/// variable is injected; omp can still start with other providers.
pub fn load(profile: &ProfileDir, provider: &str) -> Option<String> {
    let _turn = store::keyring_lock();
    entry(profile, provider).ok()?.get_password().ok()
}
