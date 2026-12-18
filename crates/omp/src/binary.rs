use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::ProfileDir;

pub const MIN_OMP_VERSION: &str = "19.7.1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl Version {
    /// Parses `1.2.3` (any suffix after the patch number is ignored).
    pub fn parse(s: &str) -> Option<Self> {
        let mut it = s.trim().split('.');
        let num = |p: Option<&str>| -> Option<u64> {
            let p = p?;
            let end = p.find(|c: char| !c.is_ascii_digit()).unwrap_or(p.len());
            p[..end].parse().ok()
        };
        Some(Self {
            major: num(it.next())?,
            minor: num(it.next())?,
            patch: num(it.next())?,
        })
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

#[derive(Debug, Clone)]
pub struct OmpBinary {
    pub path: PathBuf,
    pub version: Version,
}

#[derive(Debug, thiserror::Error)]
pub enum BinaryError {
    #[error("omp binary not found")]
    NotFound,
    #[error("{0} is not an executable file")]
    NotExecutable(PathBuf),
    #[error("omp {found} is too old, need {need} or newer")]
    TooOld { found: String, need: &'static str },
    #[error("could not read the omp version")]
    VersionUnreadable,
}

fn is_executable(p: &Path) -> bool {
    let Ok(md) = std::fs::metadata(p) else {
        return false;
    };
    if !md.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        md.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn exe_name() -> &'static str {
    if cfg!(windows) { "omp.exe" } else { "omp" }
}

/// Finds omp: configured path, then `PATH`, then `~/.local/bin`; verifies
/// that it runs and meets [`MIN_OMP_VERSION`]. `omp --version` runs in the
/// environment of the profile's children ([`ProfileDir::child_env`] of this
/// process's).
pub async fn locate(
    configured: Option<&Path>,
    profile: &ProfileDir,
) -> Result<OmpBinary, BinaryError> {
    let env = profile.child_env(std::env::vars_os());
    find(configured, env).await
}

/// [`locate`] over an explicit parent environment (a test's).
pub async fn locate_with_env(
    configured: Option<&Path>,
    profile: &ProfileDir,
    parent_env: Vec<(OsString, OsString)>,
) -> Result<OmpBinary, BinaryError> {
    find(configured, profile.child_env(parent_env.into_iter())).await
}

/// `env`: what `omp --version` runs with.
async fn find(
    configured: Option<&Path>,
    env: Vec<(OsString, OsString)>,
) -> Result<OmpBinary, BinaryError> {
    let path = if let Some(p) = configured {
        if !p.exists() {
            return Err(BinaryError::NotFound);
        }
        if !is_executable(p) {
            return Err(BinaryError::NotExecutable(p.to_path_buf()));
        }
        p.to_path_buf()
    } else {
        search_default().ok_or(BinaryError::NotFound)?
    };
    let version = read_version(&path, env).await?;
    let min = Version::parse(MIN_OMP_VERSION).expect("valid MIN_OMP_VERSION");
    if version < min {
        return Err(BinaryError::TooOld {
            found: version.to_string(),
            need: MIN_OMP_VERSION,
        });
    }
    Ok(OmpBinary { path, version })
}

fn search_default() -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        dirs.push(PathBuf::from(home).join(".local").join("bin"));
    }
    dirs.into_iter()
        .map(|d| d.join(exe_name()))
        .find(|p| is_executable(p))
}

async fn read_version(path: &Path, env: Vec<(OsString, OsString)>) -> Result<Version, BinaryError> {
    let out = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::process::Command::new(path)
            .arg("--version")
            .env_clear()
            .envs(env)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| BinaryError::VersionUnreadable)?
    .map_err(|_| BinaryError::VersionUnreadable)?;
    if !out.status.success() {
        return Err(BinaryError::VersionUnreadable);
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let v = text.trim().strip_prefix("omp/").unwrap_or(text.trim());
    Version::parse(v).ok_or(BinaryError::VersionUnreadable)
}
