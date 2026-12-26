//! What Teams and the hidden desktop say to each other.
//!
//! They hold the two ends of a pair of sockets that keeps messages whole. A message is a few
//! numbers and short texts. What can be long, a picture, a clipboard or an environment, goes beside it
//! as a file in memory that nobody can shorten any more.
//!
//! Neither side believes the other: a message that makes no sense is dropped, and every length is
//! checked before anything is read. Neither side waits either: a full socket is told to the caller.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, IoSlice, IoSliceMut, Write as _};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::PathBuf;
use std::time::Duration;

use rustix::buffer::spare_capacity;
use rustix::cmsg_space;
use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, fcntl_get_seals, memfd_create};
use rustix::io::pread;
use rustix::net::{
    AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags,
    SendAncillaryBuffer, SendAncillaryMessage, SendFlags, SocketFlags, SocketType, recvmsg,
    sendmsg, socketpair,
};
use surface::{Button, Clip, Cursor, Ended, Frame, Input, Modifiers, Secret, Size};

use crate::{Program, StartError};

/// Longer than any message. What is longer than [`SHORT`] is not in it but in a file.
const LONGEST_MESSAGE: usize = 4096;
const SHORT: usize = 1024;
const MOST_FILES: usize = 4;
/// As long as anything but a picture may be.
const LONGEST: usize = 64 * 1024 * 1024;
/// As long as text or HTML of a clipboard may be, and as large as its picture.
pub(crate) const LONGEST_TEXT: usize = 8 * 1024 * 1024;
pub(crate) const LONGEST_PNG: usize = 32 * 1024 * 1024;
/// The largest side of a picture, in pixels. Graphics cards draw no larger ones.
pub(crate) const LARGEST_SIDE: u32 = 16 * 1024;

/// The two ends of the connection.
pub(crate) fn pair() -> io::Result<(OwnedFd, OwnedFd)> {
    Ok(socketpair(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )?)
}

/// How long a program is waited for that was asked to close, see [`crate::CLOSE_WAIT`].
#[derive(Clone, Copy)]
pub(crate) struct Waits {
    /// How often it is looked at how much the program has written.
    pub(crate) minute: Duration,
    pub(crate) wait: Duration,
    pub(crate) limit: Duration,
}

/// What Teams says to the hidden desktop.
pub(crate) enum Order {
    /// The first one, and only once.
    Start {
        program: Program,
        size: Size,
    },
    Resize(Size),
    Input(Input),
    Visible(bool),
    /// Ask the program to close.
    Close,
    /// The picture in this buffer has been copied.
    Copied(u32),
    /// Act as if the graphics were lost, for good or not. For tests, see
    /// [`crate::run_child_for_tests`].
    Lose {
        for_good: bool,
    },
    /// Wait this long for a program that was asked to close. For tests, too.
    Hurry(Waits),
}

/// What the hidden desktop says to Teams.
pub(crate) enum Report {
    /// The program runs and has this process id. Or [`Report::Failed`], and nothing after it.
    Started(u32),
    Failed(StartError),
    Picture(Picture),
    Cursor(Cursor),
    Attention,
    OpenUrl(String),
    /// The program copied this.
    Copied(Clip),
    /// The program copied this and says that it is a password or the like.
    Secret(Secret),
    /// The last one.
    Gone(Ended),
}

/// A picture in shared memory. The hidden desktop leaves it alone until [`Order::Copied`].
pub(crate) struct Picture {
    pub(crate) buffer: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) scale: f32,
    pub(crate) memory: OwnedFd,
}

impl Picture {
    /// Copies it out of the shared memory. This takes a few milliseconds for a large one.
    pub(crate) fn frame(&self) -> io::Result<Frame> {
        let length = picture_length(self.width, self.height).ok_or(io::ErrorKind::InvalidData)?;
        let bgra = read(self.memory.as_fd(), length)?;
        if bgra.len() != length {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Frame {
            width: self.width,
            height: self.height,
            scale: self.scale,
            bgra,
        })
    }
}

/// How many bytes a picture has; `None` for a size no picture can have.
pub(crate) fn picture_length(width: u32, height: u32) -> Option<usize> {
    let side = 1..=LARGEST_SIDE;
    (side.contains(&width) && side.contains(&height)).then(|| width as usize * height as usize * 4)
}

/// A new file in memory of this length that can never get shorter or longer: whoever maps it
/// cannot be hit by that.
pub(crate) fn memory(length: usize) -> io::Result<OwnedFd> {
    let file = new_memory()?;
    file.set_len(length as u64)?;
    fcntl_add_seals(&file, SealFlags::SHRINK | SealFlags::GROW | SealFlags::SEAL)?;
    Ok(file.into())
}

fn new_memory() -> io::Result<File> {
    // The name shows only in `/proc/<pid>/maps`.
    let flags = MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING;
    Ok(memfd_create("rusty-teams", flags)?.into())
}

/// These bytes as a file that nobody can change any more.
fn sealed(bytes: &[u8]) -> io::Result<OwnedFd> {
    let mut file = new_memory()?;
    file.write_all(bytes)?;
    fcntl_add_seals(
        &file,
        SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE | SealFlags::SEAL,
    )?;
    Ok(file.into())
}

/// The whole content of a file from the other side. Only a file in memory has seals, so reading one
/// never waits, as a pipe or a file on a slow disk could.
fn read(file: BorrowedFd<'_>, longest: usize) -> io::Result<Vec<u8>> {
    if !fcntl_get_seals(file)?.contains(SealFlags::SHRINK) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let length = rustix::fs::fstat(file)?.st_size as usize;
    if length > longest {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    let mut bytes = Vec::with_capacity(length);
    while bytes.len() < length {
        let at = bytes.len() as u64;
        if pread(file, spare_capacity(&mut bytes), at)? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    }
    Ok(bytes)
}

/// One message as it goes over the socket.
pub(crate) struct Packet {
    bytes: Vec<u8>,
    files: Vec<OwnedFd>,
}

impl Packet {
    fn new(kind: u8) -> Packet {
        Packet {
            bytes: vec![kind],
            files: Vec::new(),
        }
    }

    fn byte(mut self, value: u8) -> Packet {
        self.bytes.push(value);
        self
    }

    fn number(mut self, value: u32) -> Packet {
        self.bytes.extend_from_slice(&value.to_ne_bytes());
        self
    }

    fn real(self, value: f32) -> Packet {
        self.number(value.to_bits())
    }

    fn size(self, size: Size) -> Packet {
        self.number(size.width).number(size.height).real(size.scale)
    }

    fn modifiers(self, held: Modifiers) -> Packet {
        let bits = [held.shift, held.ctrl, held.alt, held.meta];
        self.byte(
            bits.iter()
                .rev()
                .fold(0, |byte, bit| byte << 1 | u8::from(*bit)),
        )
    }

    /// Bytes of any length: short ones here, long ones in a file of their own.
    fn content(mut self, bytes: &[u8]) -> io::Result<Packet> {
        if bytes.len() > SHORT {
            self.files.push(sealed(bytes)?);
            return Ok(self.byte(1));
        }
        self = self.byte(0).number(bytes.len() as u32);
        self.bytes.extend_from_slice(bytes);
        Ok(self)
    }

    /// What a clipboard holds. A part that is too long is left out.
    fn clip(self, clip: &Clip) -> io::Result<Packet> {
        let text = clip.text.as_deref().map(str::as_bytes);
        let html = clip.html.as_deref().map(str::as_bytes);
        self.part(text, LONGEST_TEXT)?
            .part(html, LONGEST_TEXT)?
            .part(clip.png.as_deref(), LONGEST_PNG)
    }

    fn part(self, bytes: Option<&[u8]>, longest: usize) -> io::Result<Packet> {
        match bytes.filter(|bytes| bytes.len() <= longest) {
            Some(bytes) => self.byte(1).content(bytes),
            None => Ok(self.byte(0)),
        }
    }

    fn file(mut self, file: OwnedFd) -> Packet {
        self.files.push(file);
        self
    }

    /// Puts the message into the socket, or says `WouldBlock` when that is full.
    pub(crate) fn send(&self, socket: BorrowedFd<'_>) -> io::Result<()> {
        let files: Vec<BorrowedFd<'_>> = self.files.iter().map(AsFd::as_fd).collect();
        let mut space = [MaybeUninit::uninit(); cmsg_space!(ScmRights(MOST_FILES))];
        let mut beside = SendAncillaryBuffer::new(&mut space);
        if !files.is_empty() {
            beside.push(SendAncillaryMessage::ScmRights(&files));
        }
        // Without `NOSIGNAL` a Teams that has gone would end the hidden desktop.
        sendmsg(
            socket,
            &[IoSlice::new(&self.bytes)],
            &mut beside,
            SendFlags::NOSIGNAL,
        )?;
        Ok(())
    }

    /// The next message, `None` when the other side has gone, `WouldBlock` when there is none now.
    pub(crate) fn receive(socket: BorrowedFd<'_>) -> io::Result<Option<Packet>> {
        let mut bytes = [0; LONGEST_MESSAGE];
        let mut space = [MaybeUninit::uninit(); cmsg_space!(ScmRights(MOST_FILES))];
        let mut beside = RecvAncillaryBuffer::new(&mut space);
        let received = recvmsg(
            socket,
            &mut [IoSliceMut::new(&mut bytes)],
            &mut beside,
            RecvFlags::CMSG_CLOEXEC,
        )?;
        let mut files = Vec::new();
        for message in beside.drain() {
            if let RecvAncillaryMessage::ScmRights(received) = message {
                files.extend(received);
            }
        }
        if received.bytes == 0 {
            return Ok(None);
        }
        // Cut off: nothing we say is that long. It counts as a message that says nothing.
        let whole = !received
            .flags
            .intersects(ReturnFlags::TRUNC | ReturnFlags::CTRUNC);
        let length = if whole { received.bytes } else { 0 };
        Ok(Some(Packet {
            bytes: bytes[..length].to_vec(),
            files,
        }))
    }

    fn open(&mut self) -> Reader<'_> {
        Reader {
            bytes: &self.bytes,
            files: self.files.drain(..),
        }
    }
}

/// Takes a message apart. Everything is `None` once something is missing or wrong.
struct Reader<'a> {
    bytes: &'a [u8],
    files: std::vec::Drain<'a, OwnedFd>,
}

impl Reader<'_> {
    fn byte(&mut self) -> Option<u8> {
        let (byte, rest) = self.bytes.split_first()?;
        self.bytes = rest;
        Some(*byte)
    }

    fn flag(&mut self) -> Option<bool> {
        match self.byte()? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }

    fn number(&mut self) -> Option<u32> {
        let (number, rest) = self.bytes.split_first_chunk()?;
        self.bytes = rest;
        Some(u32::from_ne_bytes(*number))
    }

    fn real(&mut self) -> Option<f32> {
        Some(f32::from_bits(self.number()?)).filter(|value| value.is_finite())
    }

    fn size(&mut self) -> Option<Size> {
        Some(Size {
            width: self.number()?,
            height: self.number()?,
            scale: self.real()?,
        })
    }

    fn modifiers(&mut self) -> Option<Modifiers> {
        let byte = self.byte()?;
        Some(Modifiers {
            shift: byte & 1 != 0,
            ctrl: byte & 2 != 0,
            alt: byte & 4 != 0,
            meta: byte & 8 != 0,
        })
    }

    fn content(&mut self) -> Option<Vec<u8>> {
        self.content_up_to(LONGEST)
    }

    fn content_up_to(&mut self, longest: usize) -> Option<Vec<u8>> {
        if self.flag()? {
            return read(self.file()?.as_fd(), longest).ok();
        }
        let length = self.number()? as usize;
        let (bytes, rest) = self.bytes.split_at_checked(length)?;
        self.bytes = rest;
        Some(bytes.to_vec())
    }

    fn text(&mut self) -> Option<String> {
        String::from_utf8(self.content()?).ok()
    }

    fn clip(&mut self) -> Option<Clip> {
        let text = |bytes: Option<Vec<u8>>| bytes.map(String::from_utf8).transpose().ok();
        Some(Clip {
            text: text(self.part(LONGEST_TEXT)?)?,
            html: text(self.part(LONGEST_TEXT)?)?,
            png: self.part(LONGEST_PNG)?,
        })
    }

    /// `Some(None)` for a part that is not there.
    fn part(&mut self, longest: usize) -> Option<Option<Vec<u8>>> {
        if self.flag()? {
            return self.content_up_to(longest).map(Some);
        }
        Some(None)
    }

    fn file(&mut self) -> Option<OwnedFd> {
        self.files.next()
    }
}

impl Order {
    /// `None` for input that means nothing to a desktop program.
    pub(crate) fn pack(&self) -> io::Result<Option<Packet>> {
        Ok(Some(match self {
            Order::Start { program, size } => Packet::new(0)
                .size(*size)
                .number(program.args.len() as u32)
                .content(&pack_program(program))?,
            Order::Resize(size) => Packet::new(1).size(*size),
            Order::Visible(visible) => Packet::new(2).byte(u8::from(*visible)),
            Order::Close => Packet::new(3),
            Order::Copied(buffer) => Packet::new(4).number(*buffer),
            Order::Lose { for_good } => Packet::new(5).byte(u8::from(*for_good)),
            Order::Hurry(Waits {
                minute,
                wait,
                limit,
            }) => [minute, wait, limit]
                .into_iter()
                .fold(Packet::new(6), |packet, time| {
                    packet.number(time.as_millis() as u32)
                }),
            Order::Input(input) => return pack_input(input),
        }))
    }

    pub(crate) fn unpack(mut packet: Packet) -> Option<Order> {
        let mut from = packet.open();
        Some(match from.byte()? {
            0 => {
                let size = from.size()?;
                let args = from.number()? as usize;
                Order::Start {
                    program: unpack_program(&from.content()?, args)?,
                    size,
                }
            }
            1 => Order::Resize(from.size()?),
            2 => Order::Visible(from.flag()?),
            3 => Order::Close,
            4 => Order::Copied(from.number()?),
            5 => Order::Lose {
                for_good: from.flag()?,
            },
            6 => {
                let mut time = || Some(Duration::from_millis(from.number()?.into()));
                Order::Hurry(Waits {
                    minute: time()?,
                    wait: time()?,
                    limit: time()?,
                })
            }
            kind => Order::Input(unpack_input(kind, &mut from)?),
        })
    }
}

fn pack_input(input: &Input) -> io::Result<Option<Packet>> {
    let at = |kind, x: &f32, y: &f32| Packet::new(kind).real(*x).real(*y);
    Ok(Some(match input {
        Input::Move { x, y, modifiers } => at(10, x, y).modifiers(*modifiers),
        Input::Button {
            x,
            y,
            button,
            down,
            modifiers,
        } => at(11, x, y)
            .byte(match button {
                Button::Left => 0,
                Button::Middle => 1,
                Button::Right => 2,
            })
            .byte(u8::from(*down))
            .modifiers(*modifiers),
        Input::Leave => Packet::new(12),
        Input::Scroll {
            x,
            y,
            dx,
            dy,
            modifiers,
        } => at(13, x, y).real(*dx).real(*dy).modifiers(*modifiers),
        Input::Key {
            name,
            modifiers,
            down,
        } => Packet::new(14)
            .modifiers(*modifiers)
            .byte(u8::from(*down))
            .content(name.as_bytes())?,
        Input::Text(text) => Packet::new(15).content(text.as_bytes())?,
        Input::Focused => Packet::new(16),
        Input::FocusLost => Packet::new(17),
        Input::Modifiers(modifiers) => Packet::new(18).modifiers(*modifiers),
        Input::Clipboard(clip) => Packet::new(19).clip(clip)?,
        Input::Drop { x, y, paths } => at(20, x, y).content(&pack_paths(paths))?,
        // Composed text arrives as `Text` when it is done, and pasting is a key.
        Input::Preedit(_) | Input::Paste(_) => return Ok(None),
    }))
}

fn unpack_input(kind: u8, from: &mut Reader<'_>) -> Option<Input> {
    Some(match kind {
        10 => Input::Move {
            x: from.real()?,
            y: from.real()?,
            modifiers: from.modifiers()?,
        },
        11 => Input::Button {
            x: from.real()?,
            y: from.real()?,
            button: match from.byte()? {
                0 => Button::Left,
                1 => Button::Middle,
                2 => Button::Right,
                _ => return None,
            },
            down: from.flag()?,
            modifiers: from.modifiers()?,
        },
        12 => Input::Leave,
        13 => Input::Scroll {
            x: from.real()?,
            y: from.real()?,
            dx: from.real()?,
            dy: from.real()?,
            modifiers: from.modifiers()?,
        },
        14 => Input::Key {
            modifiers: from.modifiers()?,
            down: from.flag()?,
            name: from.text()?,
        },
        15 => Input::Text(from.text()?),
        16 => Input::Focused,
        17 => Input::FocusLost,
        18 => Input::Modifiers(from.modifiers()?),
        19 => Input::Clipboard(from.clip()?),
        20 => Input::Drop {
            x: from.real()?,
            y: from.real()?,
            paths: unpack_paths(&from.content()?),
        },
        _ => return None,
    })
}

/// Each with a zero after it: the one byte no path has.
fn pack_paths(paths: &[PathBuf]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for path in paths {
        bytes.extend_from_slice(path.as_os_str().as_bytes());
        bytes.push(0);
    }
    bytes
}

fn unpack_paths(bytes: &[u8]) -> Vec<PathBuf> {
    let paths = bytes.split_inclusive(|byte| *byte == 0);
    let whole = paths.filter_map(|path| path.strip_suffix(&[0]));
    whole.map(|path| OsStr::from_bytes(path).into()).collect()
}

/// The path, the arguments, and the names and values of the environment, each with its length.
fn pack_program(program: &Program) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut add = |part: &OsStr| {
        bytes.extend_from_slice(&(part.len() as u32).to_ne_bytes());
        bytes.extend_from_slice(part.as_bytes());
    };
    add(program.path.as_os_str());
    program.args.iter().for_each(|arg| add(arg));
    for (name, value) in &program.env {
        add(name);
        add(value);
    }
    bytes
}

fn unpack_program(mut bytes: &[u8], args: usize) -> Option<Program> {
    let mut parts = Vec::new();
    while !bytes.is_empty() {
        let (length, rest) = bytes.split_first_chunk()?;
        let (part, rest) = rest.split_at_checked(u32::from_ne_bytes(*length) as usize)?;
        parts.push(OsString::from_vec(part.to_vec()));
        bytes = rest;
    }
    let mut parts = parts.into_iter();
    let path = parts.next()?.into();
    let args: Vec<OsString> = parts.by_ref().take(args).collect();
    let mut env = Vec::with_capacity(parts.len() / 2);
    while let Some(name) = parts.next() {
        env.push((name, parts.next()?));
    }
    Some(Program { path, args, env })
}

const CURSORS: [Cursor; 14] = [
    Cursor::Default,
    Cursor::Pointer,
    Cursor::Text,
    Cursor::Crosshair,
    Cursor::Grab,
    Cursor::Grabbing,
    Cursor::ResizeColumn,
    Cursor::ResizeRow,
    Cursor::ResizeHorizontal,
    Cursor::ResizeVertical,
    Cursor::ResizeNwse,
    Cursor::ResizeNesw,
    Cursor::NotAllowed,
    Cursor::None,
];

impl Report {
    pub(crate) fn pack(self) -> io::Result<Packet> {
        Ok(match self {
            Report::Started(pid) => Packet::new(0).number(pid),
            Report::Failed(error) => {
                let (kind, error) = match error {
                    StartError::NoGraphics => (0, 0),
                    StartError::Program(error) => (1, number_of(error)),
                    StartError::Helper(error) => (2, number_of(error)),
                };
                Packet::new(1).byte(kind).number(error)
            }
            Report::Picture(picture) => Packet::new(2)
                .number(picture.buffer)
                .number(picture.width)
                .number(picture.height)
                .real(picture.scale)
                .file(picture.memory),
            Report::Cursor(cursor) => {
                let known = CURSORS.iter().position(|known| *known == cursor);
                Packet::new(3).byte(known.unwrap_or_default() as u8)
            }
            Report::Attention => Packet::new(4),
            Report::OpenUrl(address) => Packet::new(5).content(address.as_bytes())?,
            Report::Gone(ended) => Packet::new(6).byte(match ended {
                Ended::Closed => 0,
                Ended::Crashed => 1,
                _ => 2,
            }),
            Report::Copied(clip) => Packet::new(7).clip(&clip)?,
            Report::Secret(text) => Packet::new(8).content(text.expose().as_bytes())?,
        })
    }

    pub(crate) fn unpack(mut packet: Packet) -> Option<Report> {
        let mut from = packet.open();
        Some(match from.byte()? {
            0 => Report::Started(from.number()?),
            1 => {
                let kind = from.byte()?;
                let error = io::Error::from_raw_os_error(from.number()? as i32).kind();
                Report::Failed(match kind {
                    0 => StartError::NoGraphics,
                    1 => StartError::Program(error),
                    _ => StartError::Helper(error),
                })
            }
            2 => Report::Picture(Picture {
                buffer: from.number()?,
                width: from.number()?,
                height: from.number()?,
                scale: from.real()?,
                memory: from.file()?,
            }),
            3 => Report::Cursor(*CURSORS.get(from.byte()? as usize)?),
            4 => Report::Attention,
            5 => Report::OpenUrl(from.text()?),
            6 => Report::Gone(match from.byte()? {
                0 => Ended::Closed,
                1 => Ended::Crashed,
                _ => Ended::Stopped,
            }),
            7 => Report::Copied(from.clip()?),
            8 => Report::Secret(Secret::new(from.text()?)),
            _ => return None,
        })
    }
}

/// An error kind has no number of its own that both sides could agree on, but errors of the system
/// do, and each kind that can happen here has one.
fn number_of(kind: io::ErrorKind) -> u32 {
    let known = (1..=133).find(|number| io::Error::from_raw_os_error(*number).kind() == kind);
    known.unwrap_or(libc::EIO) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Over a real pair of sockets and back.
    fn sent(packet: &Packet) -> Packet {
        let (here, there) = pair().unwrap();
        packet.send(here.as_fd()).unwrap();
        Packet::receive(there.as_fd()).unwrap().unwrap()
    }

    fn order(order: &Order) -> Option<Order> {
        Order::unpack(sent(&order.pack().unwrap().unwrap()))
    }

    fn report(report: Report) -> Option<Report> {
        Report::unpack(sent(&report.pack().unwrap()))
    }

    #[test]
    fn input_arrives_as_it_was_sent() {
        let modifiers = Modifiers {
            shift: true,
            alt: true,
            ..Modifiers::default()
        };
        let (x, y) = (1.5, -20.25);
        let long = "é".repeat(100_000);
        for input in [
            Input::Move { x, y, modifiers },
            Input::Button {
                x,
                y,
                button: Button::Right,
                down: true,
                modifiers,
            },
            Input::Leave,
            Input::Scroll {
                x,
                y,
                dx: 0.,
                dy: -60.,
                modifiers,
            },
            Input::Key {
                name: "Enter".into(),
                modifiers,
                down: false,
            },
            Input::Text("a👍".into()),
            Input::Text(long),
            Input::Focused,
            Input::FocusLost,
            Input::Modifiers(modifiers),
            Input::Clipboard(Clip::default()),
            Input::Clipboard(Clip {
                text: Some("é".into()),
                html: None,
                png: Some(vec![0xff; 100_000]),
            }),
            Input::Drop {
                x,
                y,
                paths: vec![
                    "/with space/and\nline".into(),
                    OsString::from_vec(vec![b'/', 0xff]).into(),
                ],
            },
        ] {
            match order(&Order::Input(input.clone())) {
                Some(Order::Input(arrived)) => assert!(arrived == input, "{input:?}"),
                _ => panic!("{input:?} did not arrive"),
            }
        }
    }

    #[test]
    fn a_program_arrives_whole_whatever_is_in_it() {
        let odd = OsString::from_vec(vec![0xff, b' ', b'\n', b'=']);
        let program = Program {
            path: "/opt/some where/program".into(),
            args: vec!["--sample".into(), "".into(), odd.clone()],
            env: (0..3000)
                .map(|number| (format!("NAME_{number}").into(), odd.clone()))
                .collect(),
        };
        let size = Size {
            width: 1600,
            height: 1000,
            scale: 1.25,
        };
        let start = Order::Start {
            program: program.clone(),
            size,
        };
        match order(&start) {
            Some(Order::Start {
                program: arrived,
                size: arrived_size,
            }) => {
                assert!(arrived == program);
                assert_eq!(arrived_size, size);
            }
            _ => panic!("it did not arrive"),
        }
    }

    #[test]
    fn a_picture_is_read_from_its_memory() {
        let pixels: Vec<u8> = (0..4 * 3 * 2).collect();
        let picture = |width, height, memory| {
            let picture = Picture {
                buffer: 7,
                width,
                height,
                scale: 1.5,
                memory,
            };
            match report(Report::Picture(picture)) {
                Some(Report::Picture(arrived)) => arrived,
                _ => panic!("it did not arrive"),
            }
        };
        let arrived = picture(3, 2, sealed(&pixels).unwrap());
        assert_eq!(arrived.buffer, 7);
        let frame = arrived.frame().unwrap();
        assert_eq!((frame.width, frame.height, frame.scale), (3, 2, 1.5));
        assert!(frame.bgra == pixels);

        // A size that the memory does not have, sizes nobody can mean, and memory that could
        // shrink while it is read.
        for (width, height) in [(3, 3), (2, 2), (0, 5), (u32::MAX, u32::MAX)] {
            let wrong = picture(width, height, sealed(&pixels).unwrap());
            assert!(wrong.frame().is_err(), "{width}x{height}");
        }
        let mut open = new_memory().unwrap();
        open.write_all(&pixels).unwrap();
        assert!(picture(3, 2, open.into()).frame().is_err());
    }

    #[test]
    fn what_the_desktop_says_arrives() {
        let address = format!("https://example.org/{}", "x".repeat(8000));
        assert!(matches!(
            report(Report::OpenUrl(address.clone())),
            Some(Report::OpenUrl(arrived)) if arrived == address
        ));
        for cursor in CURSORS {
            assert!(matches!(
                report(Report::Cursor(cursor)),
                Some(Report::Cursor(arrived)) if arrived == cursor
            ));
        }
        for error in [
            StartError::NoGraphics,
            StartError::Program(io::ErrorKind::NotFound),
            StartError::Program(io::ErrorKind::PermissionDenied),
            StartError::Helper(io::ErrorKind::OutOfMemory),
        ] {
            assert!(matches!(
                report(Report::Failed(error)),
                Some(Report::Failed(arrived)) if arrived == error
            ));
        }
        for ended in [Ended::Closed, Ended::Crashed, Ended::Stopped] {
            assert!(matches!(
                report(Report::Gone(ended.clone())),
                Some(Report::Gone(arrived)) if arrived == ended
            ));
        }
    }

    #[test]
    fn a_copy_arrives_without_what_is_too_long() {
        let clip = Clip {
            text: Some("x".repeat(LONGEST_TEXT)),
            html: Some("x".repeat(LONGEST_TEXT + 1)),
            png: Some(vec![1; LONGEST_PNG]),
        };
        match report(Report::Copied(clip.clone())) {
            Some(Report::Copied(arrived)) => {
                assert!(arrived == Clip { html: None, ..clip });
            }
            _ => panic!("it did not arrive"),
        }
        let password = Secret::new("hunter2".into());
        assert!(matches!(
            report(Report::Secret(password.clone())),
            Some(Report::Secret(arrived)) if arrived == password
        ));

        // From somebody who does not keep to that, or could still change it.
        let part = |file: OwnedFd| {
            let packet = Packet::new(7).byte(1).byte(1).file(file).byte(0).byte(0);
            Report::unpack(sent(&packet))
        };
        assert!(part(sealed(b"text").unwrap()).is_some());
        assert!(part(sealed(&vec![b'x'; LONGEST_TEXT + 1]).unwrap()).is_none());
        let mut open = new_memory().unwrap();
        open.write_all(b"text").unwrap();
        assert!(part(open.into()).is_none());
    }

    #[test]
    fn a_message_that_makes_no_sense_is_dropped() {
        let start = Order::Start {
            program: Program {
                path: "/p".into(),
                args: vec!["a".into()],
                env: vec![("N".into(), "v".into())],
            },
            size: Size {
                width: 1,
                height: 1,
                scale: 1.,
            },
        };
        let whole = start.pack().unwrap().unwrap().bytes;
        for length in 0..whole.len() {
            let cut = Packet {
                bytes: whole[..length].to_vec(),
                files: Vec::new(),
            };
            assert!(Order::unpack(cut).is_none(), "{length} bytes");
        }
        // Every kind there is and is not, with too little and with nonsense after it.
        for kind in 0..=u8::MAX {
            for filling in [0, 1, 0x7f, 0xff] {
                for length in [0, 1, 7, 40] {
                    let packet = || Packet {
                        bytes: [vec![kind], vec![filling; length]].concat(),
                        files: Vec::new(),
                    };
                    Order::unpack(packet());
                    Report::unpack(packet());
                }
            }
        }
        let nowhere = Packet::new(10).real(f32::NAN).real(1.).byte(0);
        assert!(Order::unpack(nowhere).is_none());
        // Too long to be one of ours.
        let long = Packet {
            bytes: vec![3; LONGEST_MESSAGE + 1],
            files: Vec::new(),
        };
        assert!(Order::unpack(sent(&long)).is_none());
    }

    #[test]
    fn nobody_waits_and_an_end_is_noticed() {
        let (here, there) = pair().unwrap();
        let nothing = Packet::receive(there.as_fd()).err().map(|e| e.kind());
        assert_eq!(nothing, Some(io::ErrorKind::WouldBlock));
        let full = (0..1_000_000)
            .find_map(|_| Packet::new(3).send(here.as_fd()).err())
            .expect("a socket nobody reads fills up");
        assert_eq!(full.kind(), io::ErrorKind::WouldBlock);
        drop(here);
        // What was said before the end still arrives.
        assert!(Packet::receive(there.as_fd()).unwrap().is_some());
        while Packet::receive(there.as_fd()).unwrap().is_some() {}
        assert!(Packet::new(3).send(there.as_fd()).is_err());
    }
}
