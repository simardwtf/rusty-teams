//! Locating the user's baresip and reading its version. baresip is detected, never bundled.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Oldest baresip with `ctrl_tcp` JSON events and working `srtp-mand` over TLS (spike, Task 3).
pub const MIN_BARESIP_VERSION: &str = "1.1.0";

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const BINARY_NAME: &str = "baresip";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BinaryError {
    #[error("baresip was not found")]
    NotFound,
    #[error("{0} is not an executable file")]
    NotExecutable(PathBuf),
    #[error("baresip {found} is older than the required {need}")]
    TooOld { found: String, need: String },
    #[error("could not read the baresip version")]
    VersionUnreadable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaresipBinary {
    pub path: PathBuf,
    pub version: String,
}

/// Finds baresip: the configured path (exclusively, when given), then `PATH`, then
/// `~/.local/bin`; and checks its version.
pub fn locate(configured: Option<&Path>) -> Result<BaresipBinary, BinaryError> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        dirs.push(PathBuf::from(home).join(".local").join("bin"));
    }
    locate_in(configured, &dirs)
}

/// [`locate`] with an explicit search path.
pub fn locate_in(
    configured: Option<&Path>,
    search_dirs: &[PathBuf],
) -> Result<BaresipBinary, BinaryError> {
    let path = match configured {
        Some(p) => {
            if !p.exists() {
                return Err(BinaryError::NotFound);
            }
            p.to_path_buf()
        }
        None => search_dirs
            .iter()
            // An empty or relative entry would resolve against the working directory.
            .filter(|d| d.is_absolute())
            .flat_map(|d| candidates(d))
            .find(|c| is_executable_file(c))
            .ok_or(BinaryError::NotFound)?,
    };
    if !is_executable_file(&path) {
        return Err(BinaryError::NotExecutable(path));
    }
    let version = probe_version(&path)?;
    if compare_versions(&version, MIN_BARESIP_VERSION).ok_or(BinaryError::VersionUnreadable)?
        == std::cmp::Ordering::Less
    {
        return Err(BinaryError::TooOld {
            found: version,
            need: MIN_BARESIP_VERSION.to_owned(),
        });
    }
    Ok(BaresipBinary { path, version })
}

fn candidates(dir: &Path) -> Vec<PathBuf> {
    if cfg!(windows) {
        vec![dir.join(format!("{BINARY_NAME}.exe"))]
    } else {
        vec![dir.join(BINARY_NAME)]
    }
}

#[cfg(unix)]
fn is_executable_file(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable_file(p: &Path) -> bool {
    p.is_file()
}

/// Runs `<bin> -h` with an empty `HOME` (so baresip cannot touch `~/.baresip`) and parses the
/// `baresip vX.Y.Z` banner from either stream. The exit status is ignored: `-h` exits non-zero.
fn probe_version(bin: &Path) -> Result<String, BinaryError> {
    let home = tempfile::tempdir().map_err(|_| BinaryError::VersionUnreadable)?;
    let mut cmd = Command::new(bin);
    cmd.arg("-h")
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("TEAMS_") {
            cmd.env_remove(k);
        }
    }
    let mut child = spawn_retrying(&mut cmd)?;
    let readers: Vec<_> = [
        child
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
        child
            .stderr
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
    ]
    .into_iter()
    .flatten()
    .map(|mut s| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            // Cap what we keep; the banner is on the first line.
            let _ = s.by_ref().take(64 * 1024).read_to_end(&mut buf);
            buf
        })
    })
    .collect();

    let deadline = Instant::now() + PROBE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(BinaryError::VersionUnreadable);
            }
        }
    }
    let text: String = readers
        .into_iter()
        .filter_map(|h| h.join().ok())
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .collect::<Vec<_>>()
        .join("\n");
    parse_version(&text).ok_or(BinaryError::VersionUnreadable)
}

fn spawn_retrying(cmd: &mut Command) -> Result<std::process::Child, BinaryError> {
    let mut attempts = 0;
    loop {
        match cmd.spawn() {
            Ok(c) => return Ok(c),
            // A freshly written script can still be open for writing in another thread.
            #[cfg(unix)]
            Err(e) if e.raw_os_error() == Some(26) && attempts < 20 => {
                attempts += 1;
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                return Err(BinaryError::NotExecutable(PathBuf::from(cmd.get_program())));
            }
            Err(_) => return Err(BinaryError::VersionUnreadable),
        }
    }
}

/// Extracts `X.Y.Z` from a `baresip vX.Y.Z …` line.
fn parse_version(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let rest = line.trim_start().strip_prefix("baresip v")?;
        let v: String = rest
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        let v = v.trim_end_matches('.');
        parse_triplet(v).map(|_| v.to_owned())
    })
}

fn parse_triplet(v: &str) -> Option<[u64; 3]> {
    let mut it = v.split('.');
    let mut out = [0u64; 3];
    for slot in &mut out {
        match it.next() {
            Some(p) => *slot = p.parse().ok()?,
            None => break,
        }
    }
    if it.next().is_some() {
        return None;
    }
    Some(out)
}

fn compare_versions(a: &str, b: &str) -> Option<std::cmp::Ordering> {
    Some(parse_triplet(a)?.cmp(&parse_triplet(b)?))
}
