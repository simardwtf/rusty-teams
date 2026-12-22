use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use crate::detect::{Install, Launch};

/// The environment a spawned MailCraft gets: the parent's, minus `TEAMS_*`.
pub fn child_env(parent: impl Iterator<Item = (OsString, OsString)>) -> Vec<(OsString, OsString)> {
    parent
        .filter(|(key, _)| !key.to_string_lossy().starts_with("TEAMS_"))
        .collect()
}

fn program(launch: &Launch) -> PathBuf {
    match launch {
        Launch::Native(path) => path.clone(),
        Launch::Flatpak { .. } => PathBuf::from("flatpak"),
    }
}

fn prefix(launch: &Launch) -> Vec<OsString> {
    match launch {
        Launch::Native(_) => Vec::new(),
        Launch::Flatpak { app_id } => vec!["run".into(), app_id.into()],
    }
}

/// The arguments for starting MailCraft, with the control port when asked.
pub(crate) fn argv(install: &Install, control_port: Option<u16>) -> Vec<OsString> {
    let mut args = prefix(&install.launch);
    if let Some(port) = control_port {
        args.push("--control".into());
        args.push(port.to_string().into());
    }
    args
}

/// The link after the control port when asked: a fresh start keeps the channel, and a running
/// MailCraft that takes the link over drops the flag.
fn mailto_argv(install: &Install, link: &str, control_port: Option<u16>) -> Vec<OsString> {
    let mut args = argv(install, control_port);
    args.push(link.into());
    args
}

/// Starts MailCraft detached from this process.
pub fn launch(install: &Install, control_port: Option<u16>) -> io::Result<()> {
    spawn(&install.launch, &argv(install, control_port))
}

/// Hands a `mailto:` link to MailCraft (a running window takes it over), with the control port
/// when asked.
pub fn open_mailto(install: &Install, link: &str, control_port: Option<u16>) -> io::Result<()> {
    spawn(&install.launch, &mailto_argv(install, link, control_port))
}

pub(crate) fn spawn(launch: &Launch, args: &[OsString]) -> io::Result<()> {
    let mut command = Command::new(program(launch));
    command
        .args(args)
        .env_clear()
        .envs(child_env(std::env::vars_os()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    detach(&mut command);
    let mut child = command.spawn()?;
    std::thread::spawn(move || {
        if let Err(error) = child.wait() {
            log::debug!("mailcraft child wait failed: {error}");
        }
    });
    Ok(())
}

#[cfg(unix)]
fn detach(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(windows)]
fn detach(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
}

#[cfg(not(any(unix, windows)))]
fn detach(_command: &mut Command) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detect::Version;

    fn os(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs.iter().map(|(k, v)| (k.into(), v.into())).collect()
    }

    fn native() -> Install {
        Install {
            launch: Launch::Native(PathBuf::from("/opt/mc/mailcraft")),
            cli: None,
            version: Version(0, 18, 0),
        }
    }

    fn flatpak() -> Install {
        Install {
            launch: Launch::Flatpak {
                app_id: "org.example.App".into(),
            },
            cli: None,
            version: Version(0, 18, 0),
        }
    }

    #[test]
    fn child_env_drops_teams_vars_keeps_path_and_home() {
        let kept = child_env(
            os(&[
                ("PATH", "/bin"),
                ("HOME", "/h"),
                ("TEAMS_TOKEN", "x"),
                ("TEAMS_DB", "y"),
                ("NOT_TEAMS_X", "z"),
            ])
            .into_iter(),
        );
        assert_eq!(
            kept,
            os(&[("PATH", "/bin"), ("HOME", "/h"), ("NOT_TEAMS_X", "z")])
        );
    }

    #[test]
    fn control_flag_is_added_only_when_asked() {
        assert!(argv(&native(), None).is_empty());
        assert_eq!(
            argv(&native(), Some(7991)),
            vec![OsString::from("--control"), "7991".into()]
        );
        assert_eq!(
            argv(&flatpak(), None),
            vec![OsString::from("run"), "org.example.App".into()]
        );
        assert_eq!(
            argv(&flatpak(), Some(1234)),
            vec![
                OsString::from("run"),
                "org.example.App".into(),
                "--control".into(),
                "1234".into()
            ]
        );
    }

    #[test]
    fn mailto_is_the_only_argument() {
        assert_eq!(
            mailto_argv(&native(), "mailto:?subject=a", None),
            vec![OsString::from("mailto:?subject=a")]
        );
        assert_eq!(
            mailto_argv(&flatpak(), "mailto:?subject=a", None),
            vec![
                OsString::from("run"),
                "org.example.App".into(),
                "mailto:?subject=a".into()
            ]
        );
    }

    /// With "Start MailCraft with its control channel" on, a fresh start from the link keeps the
    /// channel; a running MailCraft that takes the link over drops the flag.
    #[test]
    fn mailto_carries_the_control_port_when_asked() {
        assert_eq!(
            mailto_argv(&native(), "mailto:?subject=a", Some(7991)),
            vec![
                OsString::from("--control"),
                "7991".into(),
                "mailto:?subject=a".into()
            ]
        );
        assert_eq!(
            mailto_argv(&flatpak(), "mailto:?subject=a", Some(1234)),
            vec![
                OsString::from("run"),
                "org.example.App".into(),
                "--control".into(),
                "1234".into(),
                "mailto:?subject=a".into()
            ]
        );
    }
}
