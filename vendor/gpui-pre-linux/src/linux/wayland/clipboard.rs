use std::{
    fs::File,
    io::{ErrorKind, Write},
    os::fd::{AsRawFd, BorrowedFd, OwnedFd},
};

use calloop::{LoopHandle, PostAction};
use filedescriptor::Pipe;
use strum::IntoEnumIterator;
use wayland_client::{Connection, protocol::wl_data_offer::WlDataOffer};
use wayland_protocols::wp::primary_selection::zv1::client::zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1;

use crate::linux::platform::{PIPE_READ_TIMEOUT, read_fd_with_timeout};
use gpui::{ClipboardEntry, ClipboardItem, Image, ImageFormat, hash};

/// Text mime types that we'll offer to other programs.
pub(crate) const TEXT_MIME_TYPES: [&str; 3] =
    ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
pub(crate) const FILE_LIST_MIME_TYPE: &str = "text/uri-list";

/// Text mime types that we'll accept from other programs.
pub(crate) const ALLOWED_TEXT_MIME_TYPES: [&str; 2] = ["text/plain;charset=utf-8", "UTF8_STRING"];

pub(crate) struct Clipboard {
    connection: Connection,
    loop_handle: LoopHandle<'static, ()>,
    self_mime: String,

    // Internal clipboard
    contents: Option<ClipboardItem>,
    primary_contents: Option<ClipboardItem>,

    // External clipboard
    cached_read: Option<ClipboardItem>,
    current_offer: Option<DataOffer<WlDataOffer>>,
    cached_primary_read: Option<ClipboardItem>,
    current_primary_offer: Option<DataOffer<ZwpPrimarySelectionOfferV1>>,
}

pub(crate) trait ReceiveData {
    fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>);
}

impl ReceiveData for WlDataOffer {
    fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) {
        self.receive(mime_type, fd);
    }
}

impl ReceiveData for ZwpPrimarySelectionOfferV1 {
    fn receive_data(&self, mime_type: String, fd: BorrowedFd<'_>) {
        self.receive(mime_type, fd);
    }
}

#[derive(Clone, Debug)]
/// Wrapper for `WlDataOffer` and `ZwpPrimarySelectionOfferV1`, used to help track mime types.
pub(crate) struct DataOffer<T: ReceiveData> {
    pub inner: T,
    mime_types: Vec<String>,
}

impl<T: ReceiveData> DataOffer<T> {
    pub fn new(offer: T) -> Self {
        Self {
            inner: offer,
            mime_types: Vec::new(),
        }
    }

    pub fn add_mime_type(&mut self, mime_type: String) {
        self.mime_types.push(mime_type)
    }

    fn has_mime_type(&self, mime_type: &str) -> bool {
        self.mime_types.iter().any(|t| t == mime_type)
    }

    fn read_bytes(&self, connection: &Connection, mime_type: &str) -> anyhow::Result<Vec<u8>> {
        let pipe = Pipe::new().unwrap();
        self.inner.receive_data(mime_type.to_string(), unsafe {
            BorrowedFd::borrow_raw(pipe.write.as_raw_fd())
        });
        let fd = pipe.read;
        drop(pipe.write);

        connection.flush().unwrap();

        read_fd_with_timeout(fd, PIPE_READ_TIMEOUT)
    }

    fn read(&self, connection: &Connection) -> Option<ClipboardItem> {
        self.read_with(|mime_type| self.read_bytes(connection, mime_type))
    }

    /// `read_bytes` asks the owner for one format. The first read that fails ends the whole read:
    /// an owner that does not answer is not asked again for each other format it offers, or a
    /// paste blocks for the timeout times their number.
    fn read_with(
        &self,
        mut read_bytes: impl FnMut(&str) -> anyhow::Result<Vec<u8>>,
    ) -> Option<ClipboardItem> {
        let item = match self.read_text(&mut read_bytes) {
            Ok(None) => self.read_image(&mut read_bytes),
            text => text,
        };
        item.unwrap_or_else(|err| {
            log::error!("error reading clipboard pipe: {err:?}");
            None
        })
    }

    fn read_text(
        &self,
        read_bytes: &mut impl FnMut(&str) -> anyhow::Result<Vec<u8>>,
    ) -> anyhow::Result<Option<ClipboardItem>> {
        let Some(mime_type) = self.mime_types.iter().find(|&mime_type| {
            ALLOWED_TEXT_MIME_TYPES
                .iter()
                .any(|&allowed| allowed == mime_type)
        }) else {
            return Ok(None);
        };
        let bytes = read_bytes(mime_type)?;
        let text_content = match String::from_utf8(bytes) {
            Ok(content) => content,
            Err(e) => {
                log::error!("Failed to convert clipboard content to UTF-8: {}", e);
                return Ok(None);
            }
        };

        // Normalize the text to unix line endings, otherwise
        // copying from eg: firefox inserts a lot of blank
        // lines, and that is super annoying.
        let result = text_content.replace("\r\n", "\n");
        Ok(Some(ClipboardItem::new_string(result)))
    }

    fn read_image(
        &self,
        read_bytes: &mut impl FnMut(&str) -> anyhow::Result<Vec<u8>>,
    ) -> anyhow::Result<Option<ClipboardItem>> {
        let Some(format) =
            ImageFormat::iter().find(|format| self.has_mime_type(format.mime_type()))
        else {
            return Ok(None);
        };
        let bytes = read_bytes(format.mime_type())?;
        let id = hash(&bytes);
        Ok(Some(ClipboardItem {
            entries: vec![ClipboardEntry::Image(Image { format, bytes, id })],
        }))
    }
}

impl Clipboard {
    pub fn new(connection: Connection, loop_handle: LoopHandle<'static, ()>) -> Self {
        Self {
            connection,
            loop_handle,
            self_mime: format!("pid/{}", std::process::id()),

            contents: None,
            primary_contents: None,

            cached_read: None,
            current_offer: None,
            cached_primary_read: None,
            current_primary_offer: None,
        }
    }

    pub fn set(&mut self, item: ClipboardItem) {
        self.contents = Some(item);
    }

    pub fn set_primary(&mut self, item: ClipboardItem) {
        self.primary_contents = Some(item);
    }

    pub fn set_offer(&mut self, data_offer: Option<DataOffer<WlDataOffer>>) {
        self.cached_read = None;
        self.current_offer = data_offer;
    }

    pub fn set_primary_offer(&mut self, data_offer: Option<DataOffer<ZwpPrimarySelectionOfferV1>>) {
        self.cached_primary_read = None;
        self.current_primary_offer = data_offer;
    }

    pub fn self_mime(&self) -> String {
        self.self_mime.clone()
    }

    pub fn send(&self, _mime_type: String, fd: OwnedFd) {
        if let Some(text) = self.contents.as_ref().and_then(|contents| contents.text()) {
            self.send_bytes(fd, text.as_bytes().to_owned());
        }
    }

    pub fn send_primary(&self, _mime_type: String, fd: OwnedFd) {
        if let Some(text) = self
            .primary_contents
            .as_ref()
            .and_then(|contents| contents.text())
        {
            self.send_bytes(fd, text.as_bytes().to_owned());
        }
    }

    pub fn read(&mut self) -> Option<ClipboardItem> {
        let offer = self.current_offer.as_ref()?;
        if let Some(cached) = self.cached_read.clone() {
            return Some(cached);
        }

        if offer.has_mime_type(&self.self_mime) {
            return self.contents.clone();
        }

        let item = offer.read(&self.connection)?;

        self.cached_read = Some(item.clone());
        Some(item)
    }

    pub fn read_primary(&mut self) -> Option<ClipboardItem> {
        let offer = self.current_primary_offer.as_ref()?;
        if let Some(cached) = self.cached_primary_read.clone() {
            return Some(cached);
        }

        if offer.has_mime_type(&self.self_mime) {
            return self.primary_contents.clone();
        }

        let item = offer.read(&self.connection)?;

        self.cached_primary_read = Some(item.clone());
        Some(item)
    }

    pub fn send_bytes(&self, fd: OwnedFd, bytes: Vec<u8>) {
        let mut written = 0;
        self.loop_handle
            .insert_source(
                calloop::generic::Generic::new(
                    File::from(fd),
                    calloop::Interest::WRITE,
                    calloop::Mode::Level,
                ),
                move |_, file, _| {
                    let file = unsafe { file.get_mut() };
                    loop {
                        match file.write(&bytes[written..]) {
                            Ok(n) if written + n == bytes.len() => {
                                written += n;
                                break Ok(PostAction::Remove);
                            }
                            Ok(n) => written += n,
                            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                                break Ok(PostAction::Continue);
                            }
                            Err(_) => break Ok(PostAction::Remove),
                        }
                    }
                },
            )
            .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct NoOffer;

    impl ReceiveData for NoOffer {
        fn receive_data(&self, _: String, _: BorrowedFd<'_>) {}
    }

    fn offer(mime_types: &[&str]) -> DataOffer<NoOffer> {
        let mut offer = DataOffer::new(NoOffer);
        for mime_type in mime_types {
            offer.add_mime_type(mime_type.to_string());
        }
        offer
    }

    #[test]
    fn an_owner_that_does_not_answer_is_asked_for_one_format_only() {
        for mime_types in [
            &["image/png", "image/jpeg", "image/bmp"][..],
            &["text/plain;charset=utf-8", "image/png"][..],
        ] {
            let mut asked = Vec::new();
            let item = offer(mime_types).read_with(|mime_type| {
                asked.push(mime_type.to_string());
                // Nobody writes to it, and nobody closes it.
                let pipe = Pipe::new().unwrap();
                let _open_writer = pipe.write;
                read_fd_with_timeout(pipe.read, Duration::from_millis(20))
            });
            assert_eq!(item, None);
            assert_eq!(asked, mime_types[..1]);
        }
    }

    #[test]
    fn a_picture_is_read_when_there_is_no_text() {
        let read = |mime_types: &[&str]| {
            offer(mime_types).read_with(|mime_type| Ok(mime_type.as_bytes().to_vec()))
        };
        let item = read(&["image/jpeg", "image/png"]).unwrap();
        assert!(matches!(
            item.entries(),
            [ClipboardEntry::Image(image)] if image.format == ImageFormat::Png
        ));
        let item = read(&["image/png", "UTF8_STRING"]).unwrap();
        assert_eq!(item.text().as_deref(), Some("UTF8_STRING"));
        assert_eq!(read(&["text/uri-list"]), None);
    }
}
