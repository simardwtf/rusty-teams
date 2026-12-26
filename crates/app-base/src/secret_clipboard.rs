//! Copying a secret (a vault password) to the Linux clipboard so password
//! managers' conventions are honoured and it disappears after a short time.
//!
//! The offer carries `x-kde-passwordManagerHint: secret`, which clipboard
//! managers use to skip history. The text itself is never logged and the
//! clear timer keeps only a SHA-256 of it.

use std::sync::{Mutex, PoisonError};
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

/// The newest secret this app put on the clipboard, marked or not, until it is cleared.
#[derive(Default)]
struct Copied(Mutex<Option<CopiedSecret>>);

struct CopiedSecret {
    /// As [`ClearTimer`] knows it.
    digest: [u8; 32],
    /// As GPUI reads it back: with Unix line ends.
    read_back: [u8; 32],
}

static COPIED: Copied = Copied(Mutex::new(None));

impl Copied {
    fn remember(&self, text: &str) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(CopiedSecret {
            digest: text_digest(text),
            read_back: text_digest(&text.replace("\r\n", "\n")),
        });
    }

    fn is(&self, text: &str) -> bool {
        let copied = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        copied.as_ref().is_some_and(|copied| {
            let found = text_digest(text);
            found == copied.digest || found == copied.read_back
        })
    }

    fn forget(&self, timer: &ClearTimer) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take_if(|copied| copied.digest == timer.digest);
    }
}

/// Remembers a secret this app put on the clipboard without the mark. [`copy_secret`] remembers
/// its own.
pub fn remember_copied(text: &str) {
    COPIED.remember(text);
}

/// Whether `text` is the secret this app copied last and has not cleared yet.
pub fn is_copied_secret(text: &str) -> bool {
    COPIED.is(text)
}

/// The secret `timer` was started for is no longer on the clipboard.
pub fn forget_copied(timer: &ClearTimer) {
    COPIED.forget(timer);
}

/// Whether what the clipboard offers is marked as a secret. Only the offer is looked at, which
/// the compositor knows: its owner is not asked, and a password given out once is not used up.
#[cfg(target_os = "linux")]
pub fn offer_is_marked() -> bool {
    use wl_clipboard_rs::paste::{ClipboardType, Seat, get_mime_types};

    get_mime_types(ClipboardType::Regular, Seat::Unspecified)
        .is_ok_and(|offered| offered.contains(HINT_MIME))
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
        Ok(()) => {
            remember_copied(text);
            Protection::Marked
        }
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

/// Outcome of [`clear_secret_if_unchanged`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClearOutcome {
    /// The clipboard still held the secret and was cleared.
    Cleared,
    /// The clipboard was empty or holds something else; untouched.
    LeftAlone,
    /// The clipboard could not be read or cleared.
    Unavailable,
}

/// Read the clipboard text, and clear it only if it is still the secret.
/// `read` gives `Ok(None)` for an empty clipboard.
fn decide_clear(
    timer: &ClearTimer,
    read: impl FnOnce() -> Result<Option<String>, ()>,
    clear: impl FnOnce() -> Result<(), ()>,
) -> ClearOutcome {
    match read() {
        Err(()) => ClearOutcome::Unavailable,
        Ok(current) if !timer.should_clear(current.as_deref()) => ClearOutcome::LeftAlone,
        Ok(_) => match clear() {
            Ok(()) => ClearOutcome::Cleared,
            Err(()) => ClearOutcome::Unavailable,
        },
    }
}

/// Clear the clipboard if it still holds the secret `timer` was started for.
/// Needs no window focus.
#[cfg(target_os = "linux")]
pub fn clear_secret_if_unchanged(timer: &ClearTimer) -> ClearOutcome {
    use std::io::Read;
    use wl_clipboard_rs::{copy, paste};

    let read = || match paste::get_contents(
        paste::ClipboardType::Regular,
        paste::Seat::Unspecified,
        paste::MimeType::Specific(TEXT_MIME),
    ) {
        Ok((mut pipe, _)) => {
            let mut bytes = Vec::new();
            pipe.read_to_end(&mut bytes).map_err(|_| ())?;
            Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
        }
        Err(paste::Error::ClipboardEmpty | paste::Error::NoSeats | paste::Error::NoMimeType) => {
            Ok(None)
        }
        Err(_) => Err(()),
    };
    let clear = || copy::clear(copy::ClipboardType::Regular, copy::Seat::All).map_err(|_| ());
    let outcome = decide_clear(timer, read, clear);
    if outcome != ClearOutcome::Unavailable {
        forget_copied(timer);
    }
    outcome
}

#[cfg(not(target_os = "linux"))]
pub fn clear_secret_if_unchanged(_timer: &ClearTimer) -> ClearOutcome {
    ClearOutcome::Unavailable
}

/// Decides when, and whether, to clear a copied secret.
#[derive(Clone)]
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

impl std::fmt::Debug for ClearTimer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClearTimer").finish_non_exhaustive()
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

    fn timer() -> ClearTimer {
        ClearTimer::new(text_digest("hunter2"))
    }

    #[test]
    fn the_unchanged_secret_is_cleared() {
        let mut cleared = false;
        let outcome = decide_clear(
            &timer(),
            || Ok(Some("hunter2".to_owned())),
            || {
                cleared = true;
                Ok(())
            },
        );
        assert_eq!(outcome, ClearOutcome::Cleared);
        assert!(cleared);
    }

    #[test]
    fn a_changed_or_empty_clipboard_is_never_cleared() {
        for read in [Some("other".to_owned()), None] {
            let outcome = decide_clear(&timer(), || Ok(read.clone()), || panic!("must not clear"));
            assert_eq!(outcome, ClearOutcome::LeftAlone);
        }
    }

    #[test]
    fn read_or_clear_errors_are_unavailable() {
        assert_eq!(
            decide_clear(&timer(), || Err(()), || panic!("must not clear")),
            ClearOutcome::Unavailable
        );
        assert_eq!(
            decide_clear(&timer(), || Ok(Some("hunter2".to_owned())), || Err(())),
            ClearOutcome::Unavailable
        );
    }

    #[test]
    fn a_copied_secret_is_known_until_it_is_cleared() {
        let copied = Copied::default();
        assert!(!copied.is("hunter2"));
        copied.remember("hunter2");
        assert!(copied.is("hunter2"));
        assert!(!copied.is("something else"));
        // A newer one replaces it, and the older one's timer does not touch that.
        copied.remember("two\r\nlines");
        assert!(!copied.is("hunter2"));
        copied.forget(&timer());
        assert!(copied.is("two\nlines"), "as it is read back");
        copied.forget(&ClearTimer::new(text_digest("two\r\nlines")));
        assert!(!copied.is("two\nlines"));
    }

    #[test]
    fn debug_shows_no_digest_bytes() {
        let shown = format!("{:?}", timer());
        assert!(!shown.contains("digest"));
        assert!(!shown.contains(&format!("{:?}", text_digest("hunter2"))));
    }
}
