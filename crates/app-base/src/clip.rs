//! The desktop's clipboard as a whole, in the forms a desktop program understands: text, HTML and
//! a picture. GPUI reads text or a picture and writes text only on Wayland; HTML comes through
//! `arboard`, and all of them together go out over the compositor's data-control protocol.
//!
//! Nothing here logs what the clipboard holds.

use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use gpui_kit::{App, ClipboardEntry, ClipboardItem, Image, ImageFormat};
use sha2::{Digest, Sha256};
use surface::Clip;

use crate::image_clipboard::ClipboardImage;

/// How long GPUI waits for the program that owns the clipboard (`PIPE_READ_TIMEOUT` on Wayland,
/// `LONG_TIMEOUT_DUR` on X11), and so the longest a read may take here.
const OWNER_WAIT: Duration = Duration::from_secs(4);
/// GPUI gives nothing both for an empty clipboard and for an owner that did not answer; only the
/// time it took tells them apart. A little less than the wait, for a clock that rounds.
const SILENCE: Duration = Duration::from_millis(3900);

/// What the clipboard holds. `None` when the program that owns it did not answer; an empty
/// clipboard, and one that holds nothing of these kinds, is an empty [`Clip`].
///
/// Blocks for as long as the owner takes, at most [`OWNER_WAIT`]; on X11 GPUI waits that long for
/// each format it asks for.
pub fn read(cx: &mut App) -> Option<Clip> {
    let started = Instant::now();
    let item = cx.read_from_clipboard();
    let took = started.elapsed();
    if item.is_none() && took >= SILENCE {
        return None;
    }
    let mut clip = item.map(of_item).unwrap_or_default();
    // No test may reach the desktop's clipboard; GPUI's is a stand-in there.
    if !cx.is_test() {
        clip.html = html_within(OWNER_WAIT.saturating_sub(took));
    }
    Some(clip)
}

/// Whether the clipboard is marked as a secret, as password managers do. It can be told only
/// where the platform says what is offered without reading it; elsewhere this is false.
#[cfg(target_os = "linux")]
pub fn is_marked_secret(cx: &App) -> bool {
    !cx.is_test() && cx.compositor_name() == "Wayland" && crate::secret_clipboard::offer_is_marked()
}

#[cfg(not(target_os = "linux"))]
pub fn is_marked_secret(_: &App) -> bool {
    false
}

/// The clipboard's HTML. It waits for the owner without a limit, so not on the UI thread; there it
/// would also keep GPUI from answering when GPUI is the owner.
pub fn html() -> Option<String> {
    arboard::Clipboard::new().ok()?.get().html().ok()
}

/// [`html`] with a limit. A read that hangs keeps its thread, so while one does no other starts:
/// its owner costs one wait, not one for each look at the clipboard.
fn html_within(limit: Duration) -> Option<String> {
    static READING: AtomicBool = AtomicBool::new(false);
    if READING.swap(true, Ordering::AcqRel) {
        return None;
    }
    let (sender, receiver) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("clipboard-html".into())
        .spawn(move || {
            let html = html();
            READING.store(false, Ordering::Release);
            sender.send(html).ok();
        });
    if let Err(error) = spawned {
        log::warn!("the clipboard's HTML was not read: {error}");
        READING.store(false, Ordering::Release);
        return None;
    }
    receiver.recv_timeout(limit).ok().flatten()
}

fn of_item(item: ClipboardItem) -> Clip {
    let text = item.text();
    let png = item.into_entries().find_map(|entry| match entry {
        ClipboardEntry::Image(image) => to_png(image),
        _ => None,
    });
    Clip {
        text,
        html: None,
        png,
    }
}

/// `None` for a format this app cannot decode (SVG, TIFF, PNM).
fn to_png(image: Image) -> Option<Vec<u8>> {
    if image.format == ImageFormat::Png {
        return Some(image.bytes);
    }
    ClipboardImage::from_bytes(&image.bytes).map(ClipboardImage::into_png)
}

/// Puts `clip` on the clipboard as an ordinary copy: neither marked secret nor cleared later.
/// Where only one form can go out, that is the text.
pub fn write(clip: Clip, cx: &mut App) {
    if !cx.is_test() && offer(&clip, cx) {
        return;
    }
    match (clip.text, clip.png) {
        (Some(text), _) => cx.write_to_clipboard(ClipboardItem::new_string(text)),
        (None, Some(png)) => {
            if let Some(image) = ClipboardImage::from_bytes(&png) {
                image.write(cx);
            }
        }
        (None, None) => {}
    }
}

/// All forms at once over data control. False where the compositor does not have it.
#[cfg(target_os = "linux")]
fn offer(clip: &Clip, cx: &App) -> bool {
    use wl_clipboard_rs::copy::{MimeSource, MimeType, Options, Source};

    if cx.compositor_name() != "Wayland" {
        return false;
    }
    let sources: Vec<_> = offered_sources(clip)
        .into_iter()
        .map(|(mime, bytes)| MimeSource {
            source: Source::Bytes(bytes.into()),
            mime_type: MimeType::Specific(mime.to_owned()),
        })
        .collect();
    if sources.is_empty() {
        return false;
    }
    let mut options = Options::new();
    // Plain text goes out under its older names too; without any, the HTML would.
    options.omit_additional_text_mime_types(clip.text.is_none());
    match options.copy_multi(sources) {
        Ok(()) => true,
        Err(error) => {
            log::warn!("Wayland copy failed: {error}");
            false
        }
    }
}

/// The (MIME type, bytes) pairs offered for a copy. The text is first: its older names are taken
/// from the first text there is, and HTML counts as one.
#[cfg(target_os = "linux")]
fn offered_sources(clip: &Clip) -> Vec<(&'static str, &[u8])> {
    [
        (
            "text/plain;charset=utf-8",
            clip.text.as_deref().map(str::as_bytes),
        ),
        ("text/html", clip.html.as_deref().map(str::as_bytes)),
        ("image/png", clip.png.as_deref()),
    ]
    .into_iter()
    .filter_map(|(mime, bytes)| Some((mime, bytes?)))
    .collect()
}

/// HTML and its text together; anything else is GPUI's to write.
#[cfg(not(target_os = "linux"))]
fn offer(clip: &Clip, _: &App) -> bool {
    let Some(html) = clip.html.as_deref() else {
        return false;
    };
    let copied = arboard::Clipboard::new()
        .and_then(|mut clipboard| clipboard.set().html(html, clip.text.as_deref()));
    if let Err(error) = &copied {
        log::warn!("HTML copy failed: {error}");
    }
    copied.is_ok()
}

/// What a [`Clip`] held, without keeping any of it: a digest of each part.
#[derive(Clone, PartialEq, Eq)]
pub struct ClipDigest([Option<[u8; 32]>; 3]);

impl ClipDigest {
    pub fn of(clip: &Clip) -> ClipDigest {
        let digest = |bytes: &[u8]| -> [u8; 32] { Sha256::digest(bytes).into() };
        ClipDigest([
            // GPUI reads text with Unix line ends, whatever was copied.
            clip.text
                .as_deref()
                .map(|text| digest(unix_lines(text).as_bytes())),
            clip.html.as_deref().map(|html| digest(html.as_bytes())),
            clip.png.as_deref().map(digest),
        ])
    }

    pub fn is_empty(&self) -> bool {
        self.0.iter().all(Option::is_none)
    }

    /// Whether every part held is also in `whole`: a copy can come back with less in it, never
    /// with something else.
    pub fn is_part_of(&self, whole: &ClipDigest) -> bool {
        self.0
            .iter()
            .zip(&whole.0)
            .all(|(part, whole)| part.is_none() || part == whole)
    }
}

impl std::fmt::Debug for ClipDigest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClipDigest").finish_non_exhaustive()
    }
}

fn unix_lines(text: &str) -> Cow<'_, str> {
    if text.contains("\r\n") {
        text.replace("\r\n", "\n").into()
    } else {
        text.into()
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use gpui_kit::TestAppContext;
    use image::{DynamicImage, ImageFormat as Encoding, Rgba, RgbaImage};

    use super::*;

    fn picture(encoding: Encoding) -> Vec<u8> {
        let mut bytes = Vec::new();
        DynamicImage::ImageRgba8(RgbaImage::from_pixel(2, 2, Rgba([9, 8, 7, 255])))
            .to_rgb8()
            .write_to(&mut Cursor::new(&mut bytes), encoding)
            .unwrap();
        bytes
    }

    fn clip(text: Option<&str>, html: Option<&str>, png: Option<&[u8]>) -> Clip {
        Clip {
            text: text.map(str::to_owned),
            html: html.map(str::to_owned),
            png: png.map(<[u8]>::to_vec),
        }
    }

    #[gpui_kit::test]
    fn an_empty_clipboard_is_an_answer(cx: &mut TestAppContext) {
        assert_eq!(cx.update(read), Some(Clip::default()));
    }

    #[gpui_kit::test]
    fn text_and_a_picture_come_back_as_they_were_copied(cx: &mut TestAppContext) {
        let png = picture(Encoding::Png);
        for copied in [clip(Some("a\nb"), None, None), clip(None, None, Some(&png))] {
            cx.update(|cx| write(copied.clone(), cx));
            assert!(
                cx.update(read) == Some(copied),
                "another clip than the copied one"
            );
        }
    }

    #[gpui_kit::test]
    fn a_picture_in_another_format_becomes_png(cx: &mut TestAppContext) {
        let copied = Image::from_bytes(ImageFormat::Jpeg, picture(Encoding::Jpeg));
        cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_image(&copied)));
        let png = cx.update(read).unwrap().png.expect("a picture");
        assert_eq!(image::guess_format(&png).unwrap(), Encoding::Png);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_copy_offers_what_there_is_with_the_text_first() {
        assert_eq!(
            offered_sources(&clip(Some("a"), Some("<b>a</b>"), Some(b"png"))),
            [
                ("text/plain;charset=utf-8", &b"a"[..]),
                ("text/html", b"<b>a</b>"),
                ("image/png", b"png"),
            ]
        );
        assert_eq!(
            offered_sources(&clip(None, None, Some(b"png"))),
            [("image/png", &b"png"[..])]
        );
        assert!(offered_sources(&Clip::default()).is_empty());
    }

    #[test]
    fn a_digest_knows_a_copy_that_came_back_with_less_in_it() {
        let copied = ClipDigest::of(&clip(Some("a\r\nb"), Some("<b>a</b>"), Some(b"png")));
        for back in [
            clip(Some("a\nb"), None, None),
            clip(Some("a\nb"), Some("<b>a</b>"), None),
            clip(None, None, Some(b"png")),
        ] {
            assert!(ClipDigest::of(&back).is_part_of(&copied));
        }
        for other in [
            clip(Some("else"), None, None),
            clip(Some("a\nb"), Some("<i>a</i>"), None),
        ] {
            assert!(!ClipDigest::of(&other).is_part_of(&copied));
        }
        let text_only = ClipDigest::of(&clip(Some("a"), None, None));
        let with_html = ClipDigest::of(&clip(Some("a"), Some("<b>a</b>"), None));
        assert!(!with_html.is_part_of(&text_only), "more than was copied");
        assert!(ClipDigest::of(&Clip::default()).is_empty());
        assert!(!text_only.is_empty());
    }

    #[test]
    fn a_digest_prints_nothing_of_what_it_stands_for() {
        let shown = format!("{:?}", ClipDigest::of(&clip(Some("hunter2"), None, None)));
        assert_eq!(shown, "ClipDigest { .. }");
    }
}
