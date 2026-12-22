//! Copying a secret (a vault password) to the Linux clipboard so password
//! managers' conventions are honoured and it disappears after a short time.
//!
//! The offer carries `x-kde-passwordManagerHint: secret`, which clipboard
//! managers use to skip history. The text itself is never logged and the
//! clear timer keeps only a SHA-256 of it.

use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

/// How long a copied secret stays on the clipboard before it is cleared.
pub const SECRET_CLIPBOARD_TTL: Duration = Duration::from_secs(30);

const TEXT_MIME: &str = "text/plain;charset=utf-8";
const HINT_MIME: &str = "x-kde-passwordManagerHint";
const HINT_VALUE: &[u8] = b"secret";

/// Outcome of [`copy_secret`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protection {
    /// Copied with the password-manager hint set.
    Marked,
    /// The marked copy could not be made; nothing was copied.
    Unavailable,
}

/// The (MIME type, bytes) pairs offered for a secret copy.
fn offered_sources(text: &str) -> [(&'static str, Vec<u8>); 2] {
    [
        (TEXT_MIME, text.as_bytes().to_vec()),
        (HINT_MIME, HINT_VALUE.to_vec()),
    ]
}

/// SHA-256 of the copied text; what [`ClearTimer`] remembers.
pub fn text_digest(text: &str) -> [u8; 32] {
    Sha256::digest(text.as_bytes()).into()
}

/// Copy `text` to the clipboard marked as a secret. Never falls back to an
/// unmarked copy.
#[cfg(target_os = "linux")]
pub fn copy_secret(text: &str) -> Protection {
    use wl_clipboard_rs::copy::{MimeSource, MimeType, Options, Source};

    let sources = offered_sources(text)
        .into_iter()
        .map(|(mime, bytes)| MimeSource {
            source: Source::Bytes(bytes.into()),
            mime_type: MimeType::Specific(mime.to_owned()),
        })
        .collect();
    match Options::new().copy_multi(sources) {
        Ok(()) => Protection::Marked,
        Err(error) => {
            log::warn!("secret clipboard copy failed: {error}");
            Protection::Unavailable
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub fn copy_secret(_text: &str) -> Protection {
    Protection::Unavailable
}

/// Decides when, and whether, to clear a copied secret.
#[derive(Clone, Debug)]
pub struct ClearTimer {
    digest: [u8; 32],
    started: Instant,
}

impl ClearTimer {
    /// Start the timer for a copy whose text hashes to `text_digest`.
    pub fn new(text_digest: [u8; 32]) -> Self {
        Self {
            digest: text_digest,
            started: Instant::now(),
        }
    }

    /// True once the TTL has elapsed.
    pub fn due(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started) >= SECRET_CLIPBOARD_TTL
    }

    /// True when the clipboard still holds the copied secret. Anything else
    /// (another copy, empty, non-text) is left alone.
    pub fn should_clear(&self, current: Option<&str>) -> bool {
        current.is_some_and(|text| text_digest(text) == self.digest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_offer_carries_the_password_manager_hint() {
        let offer = offered_sources("hunter2");
        assert_eq!(offer[0], (TEXT_MIME, b"hunter2".to_vec()));
        assert_eq!(offer[1], ("x-kde-passwordManagerHint", b"secret".to_vec()));
    }

    #[test]
    fn clears_after_the_ttl_only_while_the_text_is_unchanged() {
        let timer = ClearTimer::new(text_digest("hunter2"));
        let start = timer.started;
        assert!(!timer.due(start + SECRET_CLIPBOARD_TTL - Duration::from_secs(1)));
        assert!(timer.due(start + SECRET_CLIPBOARD_TTL));
        assert!(timer.should_clear(Some("hunter2")));
    }

    #[test]
    fn another_copy_in_between_is_left_alone() {
        let timer = ClearTimer::new(text_digest("hunter2"));
        assert!(!timer.should_clear(Some("something else")));
        assert!(!timer.should_clear(None));
    }

    #[test]
    fn the_timer_keeps_no_plain_text() {
        let timer = ClearTimer::new(text_digest("hunter2"));
        assert_eq!(timer.digest, <[u8; 32]>::from(Sha256::digest(b"hunter2")));
        assert!(!format!("{timer:?}").contains("hunter2"));
    }
}
