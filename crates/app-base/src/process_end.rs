//! Ends a process that is not a child of this one, without ever hitting another that got its
//! number: the handle is taken first, what the process is gets checked next, and the end goes to
//! the handle.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

/// One process, whatever becomes of its number.
pub struct ProcessHandle(OwnedFd);

impl ProcessHandle {
    pub fn open(pid: u32) -> io::Result<ProcessHandle> {
        // SAFETY: pidfd_open(2) returns a new descriptor that nothing else owns, or -1.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a fresh, valid descriptor.
        Ok(ProcessHandle(unsafe {
            OwnedFd::from_raw_fd(fd as libc::c_int)
        }))
    }

    /// Ends it at once: it saves nothing any more.
    pub fn end(&self) -> io::Result<()> {
        // SAFETY: pidfd_send_signal(2) on a descriptor we own; no siginfo.
        let sent = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.0.as_raw_fd(),
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        if sent < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Command, Stdio};

    use super::ProcessHandle;

    #[test]
    fn the_end_reaches_the_process_and_no_later_one() {
        let mut child = Command::new("cat").stdin(Stdio::piped()).spawn().unwrap();
        let handle = ProcessHandle::open(child.id()).unwrap();
        handle.end().unwrap();
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
        // Its number may belong to somebody else by now; the handle does not.
        assert!(handle.end().is_err());
    }
}
