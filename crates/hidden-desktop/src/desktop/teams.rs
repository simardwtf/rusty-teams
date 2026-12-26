//! The hidden desktop's end of the connection to Teams.
//!
//! Teams may be busy: what the socket has no room for waits here, and the desktop goes on.

use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsFd as _, OwnedFd};

use rustix::net::{Shutdown, shutdown};
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{Interest, LoopHandle, Mode, PostAction, RegistrationToken};

use super::Desktop;
use crate::wire::{Order, Packet, Report};

pub(super) struct Teams {
    socket: OwnedFd,
    events: LoopHandle<'static, Desktop>,
    /// Wakes the loop when the socket has room again. It always has, so this is off while nothing
    /// waits.
    room: RegistrationToken,
    waiting: VecDeque<Packet>,
    /// It has gone, or was told the last word.
    gone: bool,
}

impl Teams {
    /// From now on [`Desktop::obey`] gets what Teams says.
    pub(super) fn listen(
        socket: OwnedFd,
        events: &LoopHandle<'static, Desktop>,
    ) -> io::Result<Teams> {
        let reading = Generic::new(socket.try_clone()?, Interest::READ, Mode::Level);
        let read = events.insert_source(reading, |_, socket, desktop| {
            loop {
                match Packet::receive(socket.as_fd()) {
                    Ok(Some(packet)) => {
                        if let Some(order) = Order::unpack(packet) {
                            desktop.obey(order);
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        return Ok(PostAction::Continue);
                    }
                    // Nothing comes after this.
                    Ok(None) | Err(_) => {
                        desktop.teams_has_gone();
                        return Ok(PostAction::Remove);
                    }
                }
            }
        });
        read.map_err(|error| io::Error::from(error.error))?;
        let room = Generic::new(socket.try_clone()?, Interest::WRITE, Mode::Level);
        let room = events.insert_source(room, |_, _, desktop| {
            desktop.teams.pass_on();
            Ok(PostAction::Continue)
        });
        let room = room.map_err(|error| io::Error::from(error.error))?;
        events.disable(&room)?;
        Ok(Teams {
            socket,
            events: events.clone(),
            room,
            waiting: VecDeque::new(),
            gone: false,
        })
    }

    pub(super) fn say(&mut self, report: Report) {
        if self.gone {
            return;
        }
        match report.pack() {
            Ok(packet) => {
                self.waiting.push_back(packet);
                self.pass_on();
            }
            Err(error) => log::warn!("something was not said to Teams: {}", error.kind()),
        }
    }

    /// From now on this is a desktop without Teams, which gets this word and then the end of the
    /// connection.
    pub(super) fn say_last(&mut self, report: Report) {
        self.say(report);
        self.gone = true;
        self.pass_on();
    }

    /// Puts into the socket what fits.
    fn pass_on(&mut self) {
        while let Some(packet) = self.waiting.front() {
            match packet.send(self.socket.as_fd()) {
                Ok(()) => {
                    self.waiting.pop_front();
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    // It can only fail when the loop is ending.
                    let _ = self.events.enable(&self.room);
                    return;
                }
                Err(_) => {
                    // The end of the connection is noticed where it is read.
                    self.has_gone();
                }
            }
        }
        let _ = self.events.disable(&self.room);
        if self.gone {
            // An error means that Teams was faster.
            let _ = shutdown(&self.socket, Shutdown::Both);
        }
    }

    /// Nothing is said any more.
    pub(super) fn has_gone(&mut self) {
        self.gone = true;
        self.waiting.clear();
    }

    pub(super) fn is_gone(&self) -> bool {
        self.gone
    }

    /// Whether everything has been said.
    pub(super) fn has_heard(&self) -> bool {
        self.waiting.is_empty()
    }
}
