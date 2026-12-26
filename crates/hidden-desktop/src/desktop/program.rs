//! The program's process, and which other processes belong to it.

use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Command, Stdio};

use rustix::process::{Pid, PidfdFlags, WaitOptions, WaitStatus, pidfd_open, wait};
use surface::Ended;

use crate::Program;
use crate::outside::Outside;

pub(super) struct Running {
    pid: u32,
    /// Readable when it has ended.
    pub(super) end: OwnedFd,
}

impl Running {
    /// Starts the program with the environment `outside` has made for it.
    pub(super) fn start(program: &Program, outside: &Outside) -> io::Result<Running> {
        let child = Command::new(&program.path)
            .args(&program.args)
            .env_clear()
            .envs(outside.env())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // Not where Teams was started: that folder may be on a disk the user wants to eject.
            .current_dir(home(program))
            // It gets no signal that is meant for this process.
            .process_group(0)
            .spawn()?;
        let pid = Pid::from_child(&child);
        Ok(Running {
            pid: child.id(),
            // It stays a zombie until `reap`, so this is still about the same process.
            end: pidfd_open(pid, PidfdFlags::empty())?,
        })
    }

    pub(super) fn pid(&self) -> u32 {
        self.pid
    }

    /// Takes note of every child that has ended: the program, or what it left behind, which is
    /// this process's since [`adopt`]. Says how the program ended, once.
    pub(super) fn reap(&self) -> Option<Ended> {
        let mut ended = None;
        while let Ok(Some((pid, status))) = wait(WaitOptions::NOHANG) {
            if pid.as_raw_nonzero().get() as u32 == self.pid {
                ended = Some(how(status));
            }
        }
        ended
    }
}

/// The folder a program is started in from the menu of a desktop.
fn home(program: &Program) -> &Path {
    let mut env = program.env.iter().rev();
    let home = env.find(|(name, _)| name == "HOME");
    let home = home.map(|(_, home)| Path::new(home));
    home.filter(|home| home.is_dir()).unwrap_or(Path::new("/"))
}

fn how(status: WaitStatus) -> Ended {
    if status.exit_status() == Some(0) {
        Ended::Closed
    } else {
        Ended::Crashed
    }
}

/// From now on a process whose parent has ended becomes this one's child, not the system's: so it
/// still counts as a part of the program.
pub(super) fn adopt() -> io::Result<()> {
    // Any process id: that turns it on.
    let itself = rustix::process::getpid();
    Ok(rustix::process::set_child_subreaper(Some(itself))?)
}

/// Whether a process was started by this one, however many others are in between.
pub(super) fn is_ours(pid: u32) -> bool {
    let ourselves = std::process::id();
    let mut pid = pid;
    // Longer chains are nobody's: a process that ends meanwhile could make a circle.
    for _ in 0..64 {
        match parent(pid) {
            Some(parent) if parent == ourselves => return true,
            Some(parent) if parent > 1 => pid = parent,
            _ => return false,
        }
    }
    false
}

fn parent(pid: u32) -> Option<u32> {
    parent_in(&std::fs::read(format!("/proc/{pid}/stat")).ok()?)
}

/// The name of the program comes before it and can hold anything, also brackets and spaces.
fn parent_in(stat: &[u8]) -> Option<u32> {
    let end = stat.iter().rposition(|byte| *byte == b')')?;
    let rest = str::from_utf8(&stat[end + 1..]).ok()?;
    rest.split_ascii_whitespace().nth(1)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_cannot_pretend_to_have_another_parent() {
        assert_eq!(parent_in(b"12 (cat) S 7 12 1 0"), Some(7));
        assert_eq!(parent_in(b"12 (a) S 1 (b) R 9 12 1 0"), Some(9));
        assert_eq!(parent_in(b"12 (\xff\xfe) Z 9 12"), Some(9));
        for broken in [&b""[..], b"12 (cat", b"12 (cat) S", b"12 (cat) S x"] {
            assert_eq!(parent_in(broken), None);
        }
    }

    #[test]
    fn only_what_this_process_started_is_ours() {
        let mut child = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        let ours = is_ours(child.id());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(ours);
        assert!(!is_ours(child.id()), "it has gone");
        assert!(!is_ours(std::process::id()));
        assert!(!is_ours(parent(std::process::id()).unwrap()));
        assert!(!is_ours(1) && !is_ours(0));
    }
}
