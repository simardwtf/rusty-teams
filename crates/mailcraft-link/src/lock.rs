//! Who has the mailbox open, read from outside.
//!
//! MailCraft holds a lock on `<mailbox>.lock` for as long as it works on the mailbox, and so does
//! `mailcraft-cli mcp`. Here that lock is only looked at, in the kernel's list of locks: taking it,
//! even for an instant, could make a MailCraft that starts just then give up.

use std::io;
use std::path::{Path, PathBuf};

use crate::detect::{Launch, settings_dir};

/// In the environment of every program a Rusty Teams runs on a hidden desktop
/// (`hidden_desktop::MARKER`).
pub const MARKER: &str = "RUSTY_TEAMS_HIDDEN_DESKTOP";
const MAILBOX_FILE: &str = "mailbox.mailcraft";
/// The most links MailCraft follows to a mailbox that is not there yet.
const MAX_LINKS: usize = 32;

/// What has the mailbox open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holder {
    /// A MailCraft in a window of its own.
    MailCraft,
    /// A MailCraft that a Rusty Teams started on a hidden desktop, also after that desktop ended.
    Ours,
    /// Another program, such as `mailcraft-cli`.
    Other,
}

/// The mailbox MailCraft opens when it is started without one.
pub fn mailbox_path(launch: &Launch) -> Option<PathBuf> {
    settings_dir(launch).map(|folder| folder.join(MAILBOX_FILE))
}

/// The process that holds the mailbox's lock, `None` while it is free. 0 when the lock is held but
/// the system does not say by whom.
///
/// An error means that nobody can tell, not that the mailbox is free.
pub fn holder(mailbox: &Path) -> io::Result<Option<u32>> {
    imp::holder(&lock_file(mailbox))
}

/// What kind of program the process is. One that cannot be looked at is [`Holder::Other`].
pub fn who(pid: u32) -> Holder {
    if !imp::is_mailcraft(pid) {
        Holder::Other
    } else if imp::is_marked(pid) {
        Holder::Ours
    } else {
        Holder::MailCraft
    }
}

/// When the process started, in the system's own count: a process id that is used again has
/// another one.
pub fn started(pid: u32) -> Option<u64> {
    imp::started(pid)
}

/// `<mailbox>.lock` beside the file the mailbox path stands for, as MailCraft resolves it.
fn lock_file(mailbox: &Path) -> PathBuf {
    let real = resolved(mailbox);
    let mut name = real.file_name().unwrap_or_default().to_os_string();
    name.push(".lock");
    real.with_file_name(name)
}

fn resolved(mailbox: &Path) -> PathBuf {
    let linked = |path: &Path| {
        std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
    };
    if !linked(mailbox) {
        return mailbox.to_path_buf();
    }
    if let Ok(real) = std::fs::canonicalize(mailbox) {
        return real;
    }
    // A link to a mailbox that is not made yet: the lock is where it will be.
    let mut at = mailbox.to_path_buf();
    for _ in 0..MAX_LINKS {
        let Ok(to) = std::fs::read_link(&at) else {
            return at;
        };
        at = match at.parent() {
            Some(folder) => folder.join(to),
            None => to,
        };
    }
    mailbox.to_path_buf()
}

#[cfg(target_os = "linux")]
mod imp {
    use std::fs::Metadata;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    use super::MARKER;

    /// The name of MailCraft's program.
    const PROGRAM: &str = "mailcraft";

    pub fn holder(lock: &Path) -> io::Result<Option<u32>> {
        let file = match std::fs::metadata(lock) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        // The kernel gives the list out in pieces, and a lock let go of between two of them can
        // make it leave another one out. So only two looks without a holder mean free.
        for _ in 0..2 {
            let locks = std::fs::read_to_string("/proc/locks")?;
            if let Some(pid) = locks.lines().find_map(|line| holder_in(line, &file)) {
                return Ok(Some(pid));
            }
        }
        Ok(None)
    }

    /// The process in one line of the list when it holds `file`:
    /// `5: FLOCK  ADVISORY  WRITE 2362454 fc:01:19555116 0 EOF`.
    fn holder_in(line: &str, file: &Metadata) -> Option<u32> {
        let mut fields = line.split_whitespace().skip(1);
        // A process that waits for a lock has an arrow here.
        if fields.next()? != "FLOCK" {
            return None;
        }
        let pid = fields.nth(2)?;
        let mut place = fields.next()?.split(':');
        let major = u64::from_str_radix(place.next()?, 16).ok()?;
        let minor = u64::from_str_radix(place.next()?, 16).ok()?;
        let inode: u64 = place.next()?.parse().ok()?;
        if inode != file.ino() {
            return None;
        }
        // No number, or a negative one: held by a process the system does not name.
        let pid = pid.parse().unwrap_or(0);
        // Btrfs and overlays name another device here than for the file itself: then the holder's
        // own open files tell.
        ((major, minor) == device(file.dev()) || has_open(pid, file)).then_some(pid)
    }

    fn device(number: u64) -> (u64, u64) {
        (
            ((number >> 8) & 0xfff) | ((number >> 32) & !0xfff),
            (number & 0xff) | ((number >> 12) & !0xff),
        )
    }

    fn has_open(pid: u32, file: &Metadata) -> bool {
        std::fs::read_dir(format!("/proc/{pid}/fd")).is_ok_and(|open| {
            open.flatten()
                .filter_map(|entry| std::fs::metadata(entry.path()).ok())
                .any(|open| (open.dev(), open.ino()) == (file.dev(), file.ino()))
        })
    }

    pub fn is_mailcraft(pid: u32) -> bool {
        // The program's file, also after an update replaced it, or the name the process goes by.
        let program = std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|path| {
            path.file_name().is_some_and(|name| {
                let name = name.to_string_lossy();
                name.strip_suffix(" (deleted)").unwrap_or(&name) == PROGRAM
            })
        });
        program
            || std::fs::read_to_string(format!("/proc/{pid}/comm"))
                .is_ok_and(|name| name.trim_end() == PROGRAM)
    }

    pub fn is_marked(pid: u32) -> bool {
        let marker = [MARKER.as_bytes(), b"="].concat();
        std::fs::read(format!("/proc/{pid}/environ")).is_ok_and(|environment| {
            environment
                .split(|byte| *byte == 0)
                .any(|variable| variable.starts_with(&marker))
        })
    }

    pub fn started(pid: u32) -> Option<u64> {
        let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
        // The name, in brackets, can hold anything; what follows its end are plain fields.
        let end = stat.iter().rposition(|byte| *byte == b')')?;
        std::ffi::OsStr::from_bytes(&stat[end + 1..])
            .to_str()?
            .split_whitespace()
            .nth(19)?
            .parse()
            .ok()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_line_names_the_holder_and_never_one_who_waits() {
            let file = std::fs::metadata("/proc/self/exe").unwrap();
            let (major, minor) = device(file.dev());
            let place = format!("{major:02x}:{minor:02x}:{}", file.ino());
            let line = |start: &str| format!("{start} {place} 0 EOF");
            for (start, expected) in [
                ("5: FLOCK  ADVISORY  WRITE 42", Some(42)),
                ("5: FLOCK  ADVISORY  WRITE -1", Some(0)),
                ("5: -> FLOCK  ADVISORY  WRITE 43", None),
                ("5: POSIX  ADVISORY  WRITE 42", None),
            ] {
                assert_eq!(holder_in(&line(start), &file), expected, "{start}");
            }
            // The same number on another device is another file, unless the holder has it open.
            let elsewhere = format!(" fff:01:{} 0 EOF", file.ino());
            let held_by = |pid: u32| format!("5: FLOCK ADVISORY WRITE {pid}{elsewhere}");
            assert_eq!(holder_in(&held_by(0), &file), None);
            let _open = std::fs::File::open("/proc/self/exe").unwrap();
            let me = std::process::id();
            assert_eq!(holder_in(&held_by(me), &file), Some(me));
            assert_eq!(holder_in("nonsense", &file), None);
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use std::io;
    use std::path::Path;

    pub fn holder(_: &Path) -> io::Result<Option<u32>> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub fn is_mailcraft(_: u32) -> bool {
        false
    }

    pub fn is_marked(_: u32) -> bool {
        false
    }

    pub fn started(_: u32) -> Option<u64> {
        None
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::fs::File;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Child, Command, Stdio};

    use super::*;

    fn mailbox() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let mailbox = dir.path().join(MAILBOX_FILE);
        (dir, mailbox)
    }

    fn lock_beside(mailbox: &Path) -> File {
        let mut name = mailbox.file_name().unwrap().to_os_string();
        name.push(".lock");
        File::create(mailbox.with_file_name(name)).unwrap()
    }

    #[test]
    fn a_held_lock_names_its_process() {
        let (_dir, mailbox) = mailbox();
        let lock = lock_beside(&mailbox);
        lock.try_lock().unwrap();
        assert_eq!(holder(&mailbox).unwrap(), Some(std::process::id()));
        // The lock of another mailbox says nothing about this one.
        let (_other_dir, other) = self::mailbox();
        let _free = lock_beside(&other);
        assert_eq!(holder(&other).unwrap(), None);
    }

    #[test]
    fn a_free_or_missing_lock_is_none() {
        let (dir, mailbox) = mailbox();
        assert_eq!(holder(&mailbox).unwrap(), None);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        let lock = lock_beside(&mailbox);
        assert_eq!(holder(&mailbox).unwrap(), None);
        lock.try_lock().unwrap();
        lock.unlock().unwrap();
        assert_eq!(holder(&mailbox).unwrap(), None);
        assert_eq!(holder(&dir.path().join("gone/mailbox")).unwrap(), None);
    }

    #[test]
    fn looking_never_takes_the_lock() {
        let (_dir, mailbox) = mailbox();
        let lock = lock_beside(&mailbox);
        let looking = std::thread::spawn({
            let mailbox = mailbox.clone();
            move || {
                for _ in 0..200 {
                    holder(&mailbox).unwrap();
                }
            }
        });
        while !looking.is_finished() {
            lock.try_lock().expect("somebody else had the lock");
            lock.unlock().unwrap();
        }
        looking.join().unwrap();
    }

    #[test]
    fn a_linked_mailbox_uses_the_lock_beside_the_real_file() {
        let (dir, link) = mailbox();
        let folder = dir.path().join("elsewhere");
        std::fs::create_dir(&folder).unwrap();
        let real = folder.join("mail.mailcraft");
        std::os::unix::fs::symlink("elsewhere/mail.mailcraft", &link).unwrap();
        let lock = lock_beside(&real);
        lock.try_lock().unwrap();
        // Before the mailbox is made, and after.
        assert_eq!(holder(&link).unwrap(), Some(std::process::id()));
        File::create(&real).unwrap();
        assert_eq!(holder(&link).unwrap(), Some(std::process::id()));
        lock.unlock().unwrap();
        let beside_the_link = lock_beside(&link);
        beside_the_link.try_lock().unwrap();
        assert_eq!(holder(&link).unwrap(), None);
    }

    struct Running(Child);

    impl Drop for Running {
        fn drop(&mut self) {
            self.0.kill().ok();
            self.0.wait().ok();
        }
    }

    /// A script of this name that waits for its input to end.
    fn program(name: &str, marked: bool) -> (tempfile::TempDir, Running) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, "#!/bin/sh\necho up\nread line\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut command = Command::new(&path);
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        command.env_remove(MARKER);
        if marked {
            command.env(MARKER, "1");
        }
        let mut child = command.spawn().unwrap();
        let mut said = [0; 3];
        io::Read::read_exact(child.stdout.as_mut().unwrap(), &mut said).unwrap();
        (dir, Running(child))
    }

    #[test]
    fn who_holds_it_is_told_by_name_and_marker() {
        for (name, marked, expected) in [
            ("mailcraft", false, Holder::MailCraft),
            ("mailcraft", true, Holder::Ours),
            ("mailcraft-cli", false, Holder::Other),
            // What MailCraft starts inherits the marker and is still not MailCraft.
            ("mailcraft-cli", true, Holder::Other),
        ] {
            let (_dir, running) = program(name, marked);
            assert_eq!(who(running.0.id()), expected, "{name}, marked: {marked}");
        }
        assert_eq!(who(0), Holder::Other);
    }

    #[test]
    fn a_process_has_one_start_time_and_a_dead_one_none() {
        let (_dir, mut running) = program("mailcraft", false);
        let pid = running.0.id();
        let first = started(pid);
        assert!(first.is_some());
        assert_eq!(started(pid), first);
        running.0.kill().unwrap();
        running.0.wait().unwrap();
        assert_eq!(started(pid), None);
    }
}
