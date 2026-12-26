//! What makes the helper a process that can outlive Teams: nothing that ends with Teams, or with
//! the terminal it was started in, ends the helper, and the helper keeps nothing of Teams in use.
//!
//! A program loses its desktop the moment this process ends, and MailCraft then writes its mailbox
//! but not the message being written. So a request to end is not obeyed at once: it only says so.

use std::ffi::c_int;
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _, IntoRawFd as _, OwnedFd, RawFd};
use std::os::unix::fs::FileTypeExt as _;
use std::sync::atomic::{AtomicI32, Ordering};

/// The file the signals write to. It stays open for ever: a signal can come at any time.
static TOLD: AtomicI32 = AtomicI32::new(-1);

/// Comes first, before anything else opens a file. `socket` is all that is kept of what Teams gave.
/// The answer becomes readable when somebody wants this process to end.
pub(super) fn stand_alone(socket: &OwnedFd) -> io::Result<OwnedFd> {
    let told = listen_to_signals()?;
    // It fails only for the first process of a group, and Teams does not start this one as that.
    let _ = rustix::process::setsid();
    // The disk with the folder Teams was started in can be ejected.
    std::env::set_current_dir("/")?;
    let ours = [
        socket.as_raw_fd(),
        told.as_raw_fd(),
        TOLD.load(Ordering::Relaxed),
    ];
    let_go_of_files(&ours)?;
    Ok(told)
}

/// A signal is an ordinary event for the loop. Not blocked, as for `signalfd`: the program would
/// inherit that, and nobody could end it any more.
fn listen_to_signals() -> io::Result<OwnedFd> {
    // SAFETY: makes a new file, which is nobody else's.
    let told = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if told < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: as above.
    let told = unsafe { OwnedFd::from_raw_fd(told) };
    TOLD.store(told.try_clone()?.into_raw_fd(), Ordering::Relaxed);
    let handler: extern "C" fn(c_int) = say_so;
    for signal in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
        // SAFETY: the handler does only what a handler may, see there.
        if unsafe { libc::signal(signal, handler as libc::sighandler_t) } == libc::SIG_ERR {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(told)
}

extern "C" fn say_so(_: c_int) {
    let one = 1_u64.to_ne_bytes();
    // SAFETY: `write` may be called in a handler, and whoever was interrupted finds its error as it
    // was. The file is never closed. It never blocks either.
    unsafe {
        let error = *libc::__errno_location();
        libc::write(TOLD.load(Ordering::Relaxed), one.as_ptr().cast(), one.len());
        *libc::__errno_location() = error;
    }
}

/// Closes what Teams had open and did not mean to hand on: libraries forget to say so. A lock, a
/// port or a call's camera would stay taken for as long as the program saves.
fn let_go_of_files(ours: &[RawFd]) -> io::Result<()> {
    // The files of an AppImage are there for as long as somebody can read a certain pipe, and this
    // very program is one of them.
    let from_image = std::env::var_os("APPIMAGE").is_some();
    let open: Vec<RawFd> = fs::read_dir("/proc/self/fd")?
        .filter_map(|file| file.ok()?.file_name().to_str()?.parse().ok())
        .filter(|file| *file > 2 && !ours.contains(file))
        .collect();
    for file in open {
        let kind = fs::metadata(format!("/proc/self/fd/{file}"));
        let is_pipe = kind.is_ok_and(|kind| kind.file_type().is_fifo());
        // SAFETY: this process has not opened anything itself yet but what is in `ours`. The one
        // the list was read with has gone, which gives an error and nothing else.
        unsafe {
            if from_image && is_pipe {
                libc::fcntl(file, libc::F_SETFD, libc::FD_CLOEXEC);
            } else {
                libc::close(file);
            }
        }
    }
    Ok(())
}

/// Whoever reads what Teams prints waits until nobody can print any more.
pub(super) fn let_go_of_output() {
    let Ok(nothing) = File::options().write(true).open("/dev/null") else {
        return;
    };
    for output in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
        // SAFETY: replaces the two files, which nobody owns.
        unsafe { libc::dup2(nothing.as_raw_fd(), output) };
    }
}
