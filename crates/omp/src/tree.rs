//! What an omp child leaves running, and ending it with the child.
//!
//! omp runs each command of its bash tool in a session of its own, and a
//! command it puts in the background outlives omp. Measured on omp 19.8.2: a
//! foreground `/usr/bin/sleep 300` (own session, parent omp) kept running when
//! omp was killed, and `/usr/bin/sleep 300 &` kept running after omp exited
//! normally. So a child's processes are found two ways:
//!
//! - on Unix the child leads a process group of its own, and `killpg` reaches
//!   whatever stayed in that group (the child itself while it runs);
//! - on Linux every process the child starts inherits [`MARK_VAR`], with a
//!   value of this child alone, and `/proc` finds the processes that still
//!   carry it, whatever session or group they moved to.
//!
//! omp's daemon (`omp __omp_worker_daemon`) carries the mark of the child that
//! started it but serves every child of the profile: it and the processes
//! below it are left alone (the host stops it when it shuts down, see
//! [`crate::stop_daemon`]). A process that clears its environment escapes the
//! mark. Elsewhere (Windows) nothing is done here: the child alone is killed.
//!
//! The same two facts tell a command the user's work still needs from a
//! helper ([`Tree::runs_commands`]). Measured on omp 19.8.9: a
//! `/usr/bin/sleep 300 &` of the bash tool is a child of omp in a session and
//! process group of its own, while a stdio MCP server and a language server
//! are children of the daemon. So a marked process outside the child's
//! process group, and not below the daemon, is a command.

use std::ffi::OsString;

/// The variable that marks a child's processes.
pub(crate) const MARK_VAR: &str = "RUSTY_TEAMS_OMP_TREE";

/// One child's processes.
pub(crate) struct Tree {
    /// `MARK_VAR=<value>`, as `/proc/<pid>/environ` holds it.
    mark: String,
    /// The child's pid, which is its process group's id.
    leader: Option<u32>,
}

impl Tree {
    /// A tree with a mark of its own; [`Tree::lead`] names the child.
    pub(crate) fn new() -> Self {
        Self {
            mark: format!("{MARK_VAR}={}", uuid::Uuid::new_v4().simple()),
            leader: None,
        }
    }

    /// The variable the child starts with, so everything below it carries it.
    pub(crate) fn env(&self) -> (OsString, OsString) {
        let value = &self.mark[MARK_VAR.len() + 1..];
        (OsString::from(MARK_VAR), OsString::from(value))
    }

    /// The child started as `pid`, the leader of a process group of its own.
    pub(crate) fn lead(&mut self, pid: Option<u32>) {
        self.leader = pid;
    }

    /// SIGKILL to the child's process group: the child, while it runs, and
    /// whatever stayed in its group.
    pub(crate) fn kill_group(&self) {
        #[cfg(unix)]
        if let Some(group) = self.leader.and_then(|pid| i32::try_from(pid).ok())
            && group > 1
        {
            // SAFETY: killpg takes no pointers; a group that is gone gives ESRCH.
            unsafe {
                libc::killpg(group, libc::SIGKILL);
            }
        }
        #[cfg(not(unix))]
        let _ = self.leader;
    }

    /// Whether a command the child started still runs: a process that
    /// carries the mark outside the child's own process group, the daemon
    /// and what runs below it aside. Linux only (elsewhere: never). Blocks
    /// while it reads `/proc`.
    pub(crate) fn runs_commands(&self) -> bool {
        #[cfg(target_os = "linux")]
        if let Some(leader) = self.leader {
            return linux::marked(&self.mark)
                .into_iter()
                .any(|pid| linux::group(pid).is_some_and(|group| group != leader));
        }
        false
    }

    /// Ends what is left of the tree once the child is gone: its process
    /// group, then (Linux) every process that carries the mark, outside the
    /// daemon. Blocks while it reads `/proc`.
    pub(crate) fn end(&self) {
        self.kill_group();
        #[cfg(target_os = "linux")]
        linux::end_marked(&self.mark);
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::time::Duration;

    use crate::daemon::DAEMON_ARG;

    /// Passes over `/proc`: a process that forks while it is being killed
    /// leaves a child the next pass finds.
    const PASSES: usize = 5;
    /// Deepest a process's ancestry is followed in search of the daemon.
    const ANCESTRY: usize = 64;

    pub(super) fn end_marked(mark: &str) {
        for _ in 0..PASSES {
            let found = marked(mark);
            if found.is_empty() {
                return;
            }
            for pid in found {
                if let Ok(pid) = i32::try_from(pid) {
                    // SAFETY: kill takes no pointers; a process that is gone gives ESRCH.
                    unsafe {
                        libc::kill(pid, libc::SIGKILL);
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Running processes that carry `mark`, except the daemon and what runs
    /// below it. A zombie's environment reads empty, so a killed process is
    /// not found again.
    pub(super) fn marked(mark: &str) -> Vec<u32> {
        let me = std::process::id();
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
            .filter(|pid| *pid > 1 && *pid != me)
            .filter(|pid| carries(*pid, mark))
            .filter(|pid| !below_daemon(*pid, me))
            .collect()
    }

    fn carries(pid: u32, mark: &str) -> bool {
        std::fs::read(format!("/proc/{pid}/environ"))
            .is_ok_and(|env| env.split(|b| *b == 0).any(|var| var == mark.as_bytes()))
    }

    /// Whether `pid` is an omp daemon or runs below one.
    fn below_daemon(pid: u32, me: u32) -> bool {
        let mut at = pid;
        for _ in 0..ANCESTRY {
            if is_daemon(at) {
                return true;
            }
            match parent(at) {
                Some(up) if up > 1 && up != me => at = up,
                _ => return false,
            }
        }
        false
    }

    fn is_daemon(pid: u32) -> bool {
        std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|cmdline| {
            cmdline
                .split(|b| *b == 0)
                .any(|arg| arg == DAEMON_ARG.as_bytes())
        })
    }

    fn parent(pid: u32) -> Option<u32> {
        stat_field(pid, 1)
    }

    /// The id of `pid`'s process group.
    pub(super) fn group(pid: u32) -> Option<u32> {
        stat_field(pid, 2)
    }

    /// Field `index` of `/proc/<pid>/stat`, counted after the command name
    /// (0 is the state, 1 the parent, 2 the process group).
    fn stat_field(pid: u32, index: usize) -> Option<u32> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let (_, rest) = stat.rsplit_once(')')?;
        rest.split_whitespace().nth(index)?.parse().ok()
    }
}
