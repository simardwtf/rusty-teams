//! What the puppet does with clipboards and dropped files: over its window as most programs, and
//! with data-control, which needs no window, as MailCraft does for everything but plain text.
//!
//! What is copied is written as a word of a command, `TYPE=CONTENT`, see [`content`].

use std::fs::File;
use std::io::{Read as _, Write as _};
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::Mutex;

use wayland_client::protocol::wl_data_device_manager::DndAction;
use wayland_client::protocol::{
    wl_data_device, wl_data_device_manager, wl_data_offer, wl_data_source, wl_seat,
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, delegate_noop, event_created_child,
};
use wayland_protocols::wp::primary_selection::zv1::client::{
    zwp_primary_selection_device_manager_v1, zwp_primary_selection_device_v1,
    zwp_primary_selection_offer_v1, zwp_primary_selection_source_v1,
};
use wl_clipboard_rs::{copy, paste};

use super::puppet::{Puppet, say_to};

const FILES: &str = "text/uri-list";

/// `*N` is N letters, `!` never comes, everything else is itself.
pub fn content(word: &str) -> Option<Vec<u8>> {
    match word.strip_prefix('*') {
        Some(length) => Some(letters(length.parse().expect("a length"))),
        None if word == "!" => None,
        None => Some(word.into()),
    }
}

pub fn letters(length: usize) -> Vec<u8> {
    (b'a'..=b'z').cycle().take(length).collect()
}

/// The word [`content`] understands, for what is long; everything else in quotes.
fn described(bytes: &[u8]) -> String {
    if bytes.len() > 200 && bytes == letters(bytes.len()) {
        return format!("*{}", bytes.len());
    }
    format!("{:?}", String::from_utf8_lossy(bytes))
}

type Types = Mutex<Vec<String>>;

/// What was copied: types and contents.
type Copy = Vec<(String, Option<Vec<u8>>)>;

fn parse(words: &[&str]) -> Copy {
    let parts = words.iter().map(|word| {
        // A type can have one of its own.
        let (kind, word) = word.rsplit_once('=').expect("TYPE=CONTENT");
        (kind.to_owned(), content(word))
    });
    parts.collect()
}

pub struct Clipboards {
    manager: wl_data_device_manager::WlDataDeviceManager,
    device: wl_data_device::WlDataDevice,
    primary: zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1,
    primary_device: zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1,
    offer: Option<wl_data_offer::WlDataOffer>,
    /// The last one there was, also after it was taken back.
    old_offer: Option<wl_data_offer::WlDataOffer>,
    marked: Option<zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1>,
    dragged: Option<wl_data_offer::WlDataOffer>,
    /// What to answer to files over a window; `None` is nothing at all.
    takes_files: Option<bool>,
}

impl Clipboards {
    pub fn new(
        manager: wl_data_device_manager::WlDataDeviceManager,
        primary: zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1,
        seat: &wl_seat::WlSeat,
        handle: &QueueHandle<Puppet>,
    ) -> Clipboards {
        Clipboards {
            device: manager.get_data_device(seat, handle, ()),
            primary_device: primary.get_device(seat, handle, ()),
            manager,
            primary,
            offer: None,
            old_offer: None,
            marked: None,
            dragged: None,
            takes_files: Some(true),
        }
    }
}

impl Puppet {
    /// Whether it was a command about clipboards or files.
    pub(super) fn obey_clipboard(&mut self, words: &[&str], handle: &QueueHandle<Puppet>) -> bool {
        let kind = words.get(1).copied().unwrap_or_default().to_owned();
        let clipboards = &mut self.clipboards;
        match words[0] {
            // copy TYPE=CONTENT..., over the window
            "copy" => {
                let parts = parse(&words[1..]);
                let types: Vec<_> = parts.iter().map(|part| part.0.clone()).collect();
                let source = clipboards.manager.create_data_source(handle, parts);
                types.into_iter().for_each(|kind| source.offer(kind));
                clipboards.device.set_selection(Some(&source), 0);
            }
            "uncopy" => clipboards.device.set_selection(None, 0),
            "mark" => {
                let parts = parse(&words[1..]);
                let types: Vec<_> = parts.iter().map(|part| part.0.clone()).collect();
                let source = clipboards.primary.create_source(handle, parts);
                types.into_iter().for_each(|kind| source.offer(kind));
                clipboards.primary_device.set_selection(Some(&source), 0);
            }
            // Also a type that was not offered.
            "paste" | "paste-old" | "hold" => {
                let offer = match words[0] {
                    "paste-old" => clipboards.old_offer.as_ref(),
                    _ => clipboards.offer.as_ref(),
                };
                let (reader, writer) = std::io::pipe().expect("a pipe");
                offer
                    .expect("something to paste")
                    .receive(kind.clone(), writer.as_fd());
                if words[0] == "hold" {
                    // Open for ever, and nobody reads.
                    std::mem::forget(reader);
                } else {
                    self.read(kind, reader);
                }
            }
            "paste-marked" => {
                let (reader, writer) = std::io::pipe().expect("a pipe");
                let offer = clipboards.marked.as_ref();
                offer
                    .expect("something marked")
                    .receive(kind.clone(), writer.as_fd());
                self.read(kind, reader);
            }
            // drops yes|no|silent
            "drops" => {
                clipboards.takes_files = match kind.as_str() {
                    "yes" => Some(true),
                    "no" => Some(false),
                    _ => None,
                }
            }
            "control-copy" => {
                let mut options = copy::Options::new();
                options.omit_additional_text_mime_types(true);
                let parts = parse(&words[1..]).into_iter();
                let parts = parts.map(|(kind, content)| copy::MimeSource {
                    source: copy::Source::Bytes(content.expect("content").into()),
                    mime_type: copy::MimeType::Specific(kind),
                });
                options.copy_multi(parts.collect()).expect("data-control");
            }
            "control-types" => {
                let types =
                    paste::get_mime_types(paste::ClipboardType::Regular, paste::Seat::Unspecified);
                match types {
                    Ok(types) => {
                        let mut types: Vec<_> = types.into_iter().collect();
                        types.sort();
                        self.say(format_args!("control: {}", types.join(" ")));
                    }
                    Err(paste::Error::ClipboardEmpty) => self.say("control: nothing"),
                    Err(error) => panic!("data-control: {error}"),
                }
            }
            "control-paste" => {
                // It may come from the window.
                let test: UnixStream = self.test.try_clone().expect("the socket");
                std::thread::spawn(move || {
                    let (mut reader, _) = paste::get_contents(
                        paste::ClipboardType::Regular,
                        paste::Seat::Unspecified,
                        paste::MimeType::Specific(&kind),
                    )
                    .expect("data-control");
                    let mut bytes = Vec::new();
                    reader.read_to_end(&mut bytes).expect("the pipe");
                    say_to(
                        &test,
                        format_args!("control pasted {kind} {}", described(&bytes)),
                    );
                });
            }
            _ => return false,
        }
        true
    }

    /// Says what comes out of the pipe, from a thread: it may come from the puppet itself.
    fn read(&self, kind: String, mut from: std::io::PipeReader) {
        let test: UnixStream = self.test.try_clone().expect("the socket");
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            from.read_to_end(&mut bytes).expect("the pipe");
            say_to(&test, format_args!("pasted {kind} {}", described(&bytes)));
        });
    }
}

/// Writes what somebody pastes, from a thread as well.
fn give(parts: &Copy, kind: &str, to: OwnedFd) {
    let part = parts.iter().find(|part| part.0 == kind);
    match part.expect("what was offered").1.clone() {
        Some(bytes) => {
            std::thread::spawn(move || {
                // Whoever wanted it may have had enough.
                let _ = File::from(to).write_all(&bytes);
            });
        }
        // Open for ever, and nothing comes.
        None => std::mem::forget(to),
    }
}

fn types_of<O: Proxy + 'static>(offer: Option<&O>) -> String {
    let types = offer.and_then(|offer| offer.data::<Types>());
    types.map_or("nothing".to_owned(), |types| {
        types.lock().expect("one thread").join(" ")
    })
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for Puppet {
    fn event(
        puppet: &mut Self,
        _: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        (): &(),
        connection: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::Selection { id } => {
                puppet.say(format_args!("clipboard: {}", types_of(id.as_ref())));
                let old = std::mem::replace(&mut puppet.clipboards.offer, id);
                if old.is_some() {
                    puppet.clipboards.old_offer = old;
                }
            }
            wl_data_device::Event::Enter {
                serial,
                surface,
                x,
                y,
                id,
            } => {
                let name = Puppet::name(&surface);
                let types = types_of(id.as_ref());
                puppet.say(format_args!("{name} dragged {x} {y} {types}"));
                if let (Some(offer), Some(takes)) = (&id, puppet.clipboards.takes_files) {
                    let (kind, action) = if takes {
                        (Some(FILES.to_owned()), DndAction::Copy)
                    } else {
                        (None, DndAction::None)
                    };
                    offer.accept(serial, kind);
                    offer.set_actions(action, action);
                }
                puppet.clipboards.dragged = id;
            }
            wl_data_device::Event::Leave => {
                puppet.say("drag left");
                puppet.clipboards.dragged = None;
            }
            wl_data_device::Event::Drop => {
                let offer = puppet.clipboards.dragged.take().expect("a drag");
                let (mut reader, writer) = std::io::pipe().expect("a pipe");
                offer.receive(FILES.to_owned(), writer.as_fd());
                connection.flush().expect("the desktop");
                drop(writer);
                let mut list = Vec::new();
                reader.read_to_end(&mut list).expect("the pipe");
                offer.finish();
                offer.destroy();
                puppet.say(format_args!("dropped {}", described(&list)));
            }
            _ => {}
        }
    }

    event_created_child!(Puppet, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, Types::default()),
    ]);
}

impl Dispatch<wl_data_offer::WlDataOffer, Types> for Puppet {
    fn event(
        _: &mut Self,
        _: &wl_data_offer::WlDataOffer,
        event: wl_data_offer::Event,
        types: &Types,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_offer::Event::Offer { mime_type } = event {
            types.lock().expect("one thread").push(mime_type);
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, Copy> for Puppet {
    fn event(
        puppet: &mut Self,
        source: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        parts: &Copy,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Send { mime_type, fd } => give(parts, &mime_type, fd),
            wl_data_source::Event::Cancelled => {
                source.destroy();
                puppet.say("copy cancelled");
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1, ()> for Puppet {
    fn event(
        puppet: &mut Self,
        _: &zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1,
        event: zwp_primary_selection_device_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_primary_selection_device_v1::Event::Selection { id } = event {
            puppet.say(format_args!("marked: {}", types_of(id.as_ref())));
            puppet.clipboards.marked = id;
        }
    }

    event_created_child!(Puppet, zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1, [
        zwp_primary_selection_device_v1::EVT_DATA_OFFER_OPCODE =>
            (zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1, Types::default()),
    ]);
}

impl Dispatch<zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1, Types> for Puppet {
    fn event(
        _: &mut Self,
        _: &zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1,
        event: zwp_primary_selection_offer_v1::Event,
        types: &Types,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_primary_selection_offer_v1::Event::Offer { mime_type } = event {
            types.lock().expect("one thread").push(mime_type);
        }
    }
}

impl Dispatch<zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1, Copy> for Puppet {
    fn event(
        _: &mut Self,
        source: &zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1,
        event: zwp_primary_selection_source_v1::Event,
        parts: &Copy,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_primary_selection_source_v1::Event::Send { mime_type, fd } => {
                give(parts, &mime_type, fd);
            }
            zwp_primary_selection_source_v1::Event::Cancelled => source.destroy(),
            _ => {}
        }
    }
}

delegate_noop!(Puppet: wl_data_device_manager::WlDataDeviceManager);
delegate_noop!(Puppet: zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1);
