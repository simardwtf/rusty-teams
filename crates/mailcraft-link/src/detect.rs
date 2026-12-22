use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

use crate::MIN_MAILCRAFT_VERSION;
use crate::launch::child_env;

/// The Flatpak application id of MailCraft.
pub const FLATPAK_APP_ID: &str = "io.github.billsecond.mailcraft";

const VERSION_TIMEOUT: Duration = Duration::from_secs(5);
/// Flatpak puts this file at the root of every sandbox.
const FLATPAK_INFO: &str = "/.flatpak-info";

/// Whether this process runs inside a Flatpak sandbox, where the host's MailCraft can be
/// neither found nor started.
pub fn in_flatpak_sandbox() -> bool {
    Path::new(FLATPAK_INFO).exists()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u32, pub u32, pub u32);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Launch {
    Native(PathBuf),
    Flatpak { app_id: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Install {
    pub launch: Launch,
    pub cli: Option<PathBuf>,
    pub version: Version,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum DetectError {
    #[error("MailCraft was not found")]
    NotFound,
    #[error("{0} is not executable")]
    NotExecutable(PathBuf),
    #[error("MailCraft {found:?} is older than {need}")]
    TooOld { found: Version, need: &'static str },
    #[error("could not read the MailCraft version: {0}")]
    VersionUnreadable(String),
}

/// Reads `X.Y.Z` from `mailcraft 0.18.0 (b7136c82)` or `mailcraft-cli 0.18.0`.
pub fn parse_version(stdout: &str) -> Option<Version> {
    let token = stdout.lines().next()?.split_whitespace().nth(1)?;
    let core = token.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    parts
        .next()
        .is_none()
        .then_some(Version(major, minor, patch))
}

/// Finds MailCraft: the configured path, then `PATH`, then Flatpak.
///
/// A configured path that does not work is an error; it never falls back.
pub async fn detect(configured: Option<&Path>) -> Result<Install, DetectError> {
    if let Some(path) = configured {
        return native(path.to_path_buf()).await;
    }
    if let Some(path) = agents::resolve_program("mailcraft") {
        return native(path).await;
    }
    flatpak().await
}

async fn native(path: PathBuf) -> Result<Install, DetectError> {
    if !path.is_file() {
        return Err(DetectError::NotFound);
    }
    if !is_executable(&path) {
        return Err(DetectError::NotExecutable(path));
    }
    let version = check(read_version(path.as_os_str(), &["--version".into()]).await?)?;
    let cli = match sibling_cli(&path).or_else(|| agents::resolve_program("mailcraft-cli")) {
        Some(cli) => usable_cli(cli).await,
        None => None,
    };
    Ok(Install {
        launch: Launch::Native(path),
        cli,
        version,
    })
}

/// A CLI that is missing, too old or does not answer is simply not used.
async fn usable_cli(cli: PathBuf) -> Option<PathBuf> {
    let checked = match read_version(cli.as_os_str(), &["--version".into()]).await {
        Ok(version) => check(version),
        Err(error) => Err(error),
    };
    match checked {
        Ok(_) => Some(cli),
        Err(error) => {
            log::debug!("ignoring {}: {error}", cli.display());
            None
        }
    }
}

async fn flatpak() -> Result<Install, DetectError> {
    let program = agents::resolve_program("flatpak").ok_or(DetectError::NotFound)?;
    let info = run(program.as_os_str(), &["info".into(), FLATPAK_APP_ID.into()]).await;
    if !matches!(info, Ok(output) if output.status.success()) {
        return Err(DetectError::NotFound);
    }
    let args = ["run".into(), FLATPAK_APP_ID.into(), "--version".into()];
    let version = check(read_version(program.as_os_str(), &args).await?)?;
    Ok(Install {
        launch: Launch::Flatpak {
            app_id: FLATPAK_APP_ID.to_owned(),
        },
        cli: None,
        version,
    })
}

fn check(found: Version) -> Result<Version, DetectError> {
    let need = parse_version(&format!("mailcraft {MIN_MAILCRAFT_VERSION}"))
        .expect("MIN_MAILCRAFT_VERSION is a version");
    if found < need {
        return Err(DetectError::TooOld {
            found,
            need: MIN_MAILCRAFT_VERSION,
        });
    }
    Ok(found)
}

fn sibling_cli(desktop: &Path) -> Option<PathBuf> {
    let dir = desktop.parent()?;
    ["mailcraft-cli", "mailcraft-cli.exe"]
        .into_iter()
        .map(|name| dir.join(name))
        .find(|path| path.is_file())
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(_path: &Path) -> bool {
    true
}

async fn run(
    program: &std::ffi::OsStr,
    args: &[OsString],
) -> std::io::Result<std::process::Output> {
    let mut command = Command::new(program);
    command
        .args(args)
        .env_clear()
        .envs(child_env(std::env::vars_os()))
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(VERSION_TIMEOUT, command.output()).await {
        Ok(result) => result,
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "timed out",
        )),
    }
}

async fn read_version(
    program: &std::ffi::OsStr,
    args: &[OsString],
) -> Result<Version, DetectError> {
    let output = run(program, args)
        .await
        .map_err(|error| DetectError::VersionUnreadable(error.to_string()))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        return Err(DetectError::VersionUnreadable(format!(
            "exit status {}",
            output.status
        )));
    }
    parse_version(&stdout)
        .ok_or_else(|| DetectError::VersionUnreadable(stdout.trim().chars().take(80).collect()))
}

#[derive(Clone, Copy)]
enum Platform {
    Linux,
    MacOs,
    Windows,
}

/// Where MailCraft keeps its settings (and its control key file).
///
/// Pure path computation from the environment: nothing is read or created.
pub fn settings_dir(launch: &Launch) -> Option<PathBuf> {
    let platform = if cfg!(target_os = "windows") {
        Platform::Windows
    } else if cfg!(target_os = "macos") {
        Platform::MacOs
    } else {
        Platform::Linux
    };
    settings_dir_with(launch, platform, |name| std::env::var_os(name))
}

fn settings_dir_with(
    launch: &Launch,
    platform: Platform,
    env: impl Fn(&str) -> Option<OsString>,
) -> Option<PathBuf> {
    let var = |name: &str| {
        env(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    match launch {
        Launch::Flatpak { app_id } => Some(
            var("HOME")?
                .join(".var")
                .join("app")
                .join(app_id)
                .join("config")
                .join("mailcraft"),
        ),
        Launch::Native(_) => match platform {
            Platform::Linux => var("XDG_CONFIG_HOME")
                .filter(|dir| dir.is_absolute())
                .or_else(|| var("HOME").map(|home| home.join(".config")))
                .map(|dir| dir.join("mailcraft")),
            Platform::MacOs => Some(
                var("HOME")?
                    .join("Library")
                    .join("Application Support")
                    .join("MailCraft"),
            ),
            Platform::Windows => Some(var("APPDATA")?.join("MailCraft")),
        },
    }
}

/// The control key file MailCraft writes for a control port.
pub fn key_path(settings: &Path, port: u16) -> PathBuf {
    settings.join(format!("control-key.local-{port}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let map: HashMap<String, OsString> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), OsString::from(v)))
            .collect();
        move |name| map.get(name).cloned()
    }

    fn native() -> Launch {
        Launch::Native(PathBuf::from("/x/mailcraft"))
    }

    #[test]
    fn settings_dir_per_platform() {
        let e = env(&[
            ("HOME", "/h"),
            ("XDG_CONFIG_HOME", "/x"),
            ("APPDATA", "C:\\A"),
        ]);
        assert_eq!(
            settings_dir_with(&native(), Platform::Linux, &e),
            Some("/x/mailcraft".into())
        );
        assert_eq!(
            settings_dir_with(&native(), Platform::Linux, env(&[("HOME", "/h")])),
            Some("/h/.config/mailcraft".into())
        );
        assert_eq!(
            settings_dir_with(
                &native(),
                Platform::Linux,
                env(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "rel")])
            ),
            Some("/h/.config/mailcraft".into())
        );
        assert_eq!(
            settings_dir_with(&native(), Platform::MacOs, &e),
            Some("/h/Library/Application Support/MailCraft".into())
        );
        assert_eq!(
            settings_dir_with(&native(), Platform::Windows, &e),
            Some(PathBuf::from("C:\\A").join("MailCraft"))
        );
        assert_eq!(
            settings_dir_with(&native(), Platform::Linux, env(&[])),
            None
        );
    }

    #[test]
    fn flatpak_settings_dir_ignores_xdg() {
        let launch = Launch::Flatpak {
            app_id: FLATPAK_APP_ID.into(),
        };
        assert_eq!(
            settings_dir_with(
                &launch,
                Platform::Linux,
                env(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "/x")])
            ),
            Some("/h/.var/app/io.github.billsecond.mailcraft/config/mailcraft".into())
        );
    }

    #[test]
    fn key_path_names_the_port() {
        assert_eq!(
            key_path(Path::new("/s"), 7991),
            PathBuf::from("/s/control-key.local-7991")
        );
    }
}
