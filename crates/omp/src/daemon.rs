//! Stopping the `omp __omp_worker_daemon` that omp starts, detached, for each
//! config root and leaves running after the RPC child is gone.
//!
//! omp 19.7.1 has no command for it (`omp ps` controls the units the daemon
//! supervises, not the daemon), so the daemon is identified in `/proc` and
//! sent SIGTERM. A process counts as ours only when all of these hold: its
//! executable is the given omp binary, its first argument is
//! `__omp_worker_daemon`, and its environment carries this profile's
//! `PI_CODING_AGENT_DIR` and [`crate::OMP_CONFIG_DIRNAME`]. The terminal
//! omp's daemon runs without them and is never matched.

use crate::{OmpBinary, ProfileDir};
#[cfg(unix)]
use std::time::Duration;

/// The daemon's first argument.
#[cfg(unix)]
pub(crate) const DAEMON_ARG: &str = "__omp_worker_daemon";

/// How long [`stop_daemon`] waits for the daemon to exit after SIGTERM.
#[cfg(unix)]
const STOP_GRACE: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error("could not signal the omp daemon: {0}")]
    Signal(std::io::Error),
    #[error("the omp daemon (pid {0}) did not exit")]
    StillRunning(u32),
}

/// Stops the daemon of this profile's config root. `Ok` when none is running
/// or it exited within a few seconds; a no-op off Unix.
pub async fn stop_daemon(binary: &OmpBinary, profile: &ProfileDir) -> Result<(), DaemonError> {
    #[cfg(unix)]
    {
        let binary = binary.path.clone();
        let agent_dir = profile.agent_dir();
        let pids = tokio::task::spawn_blocking(move || unix::find(&binary, &agent_dir))
            .await
            .unwrap_or_default();
        for pid in &pids {
            unix::terminate(*pid).map_err(DaemonError::Signal)?;
        }
        let deadline = tokio::time::Instant::now() + STOP_GRACE;
        for pid in pids {
            while unix::alive(pid) {
                if tokio::time::Instant::now() >= deadline {
                    return Err(DaemonError::StillRunning(pid));
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (binary, profile);
    Ok(())
}

#[cfg(unix)]
mod unix {
    use super::DAEMON_ARG;
    use crate::OMP_CONFIG_DIRNAME;
    use std::path::Path;

    pub fn find(binary: &Path, agent_dir: &Path) -> Vec<u32> {
        let Ok(binary) = std::fs::canonicalize(binary) else {
            return Vec::new();
        };
        let want_agent = format!("PI_CODING_AGENT_DIR={}", agent_dir.display());
        let want_config = format!("PI_CONFIG_DIR={OMP_CONFIG_DIRNAME}");
        let Ok(procs) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        let me = std::process::id();
        procs
            .flatten()
            .filter_map(|entry| {
                let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
                if pid == me {
                    return None;
                }
                let dir = entry.path();
                if std::fs::canonicalize(dir.join("exe")).ok()? != binary {
                    return None;
                }
                let cmdline = std::fs::read(dir.join("cmdline")).ok()?;
                if cmdline.split(|b| *b == 0).nth(1) != Some(DAEMON_ARG.as_bytes()) {
                    return None;
                }
                let environ = std::fs::read(dir.join("environ")).ok()?;
                let has = |want: &str| environ.split(|b| *b == 0).any(|v| v == want.as_bytes());
                (has(&want_agent) && has(&want_config)).then_some(pid)
            })
            .collect()
    }

    pub fn terminate(pid: u32) -> std::io::Result<()> {
        let status = std::process::Command::new("kill")
            .arg(pid.to_string())
            .status()?;
        // A daemon that exited meanwhile is the goal reached.
        if status.success() || !alive(pid) {
            Ok(())
        } else {
            Err(std::io::Error::other(format!("kill {pid} failed")))
        }
    }

    pub fn alive(pid: u32) -> bool {
        // A zombie is gone for our purposes.
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => {
                stat.rsplit_once(')')
                    .and_then(|(_, rest)| rest.trim_start().chars().next())
                    != Some('Z')
            }
            Err(_) => false,
        }
    }
}
