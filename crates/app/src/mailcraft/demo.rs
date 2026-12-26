//! The demo's MailCraft: installed, connected and with three unread messages. Nothing connects.
//! Where the tab can work it shows a real MailCraft with its own invented sample mailbox, in a
//! throwaway home, so that it never meets the user's mail, settings, keyring or notifications.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use mailcraft_link::Capabilities;

use super::engine::Launch;
use super::{Availability, MailCraftModel, Reach};

/// The folders of the throwaway home and the variables that name them.
const FOLDERS: [(&str, &str); 6] = [
    ("HOME", "home"),
    ("XDG_CONFIG_HOME", "config"),
    ("XDG_DATA_HOME", "data"),
    ("XDG_CACHE_HOME", "cache"),
    ("XDG_STATE_HOME", "state"),
    // Also where a program looks for the session bus when no address is given.
    ("XDG_RUNTIME_DIR", "run"),
];

pub fn model() -> MailCraftModel {
    MailCraftModel {
        availability: Availability::Installed {
            version: "0.18.0".to_owned(),
            flatpak: false,
        },
        reach: Reach::Connected(Capabilities {
            compose: true,
            attach_path: true,
            pop_out: true,
            unread: true,
        }),
        unread: Some(3),
    }
}

/// A new throwaway home, only for the user. Whoever made it removes it.
pub fn make_home() -> io::Result<PathBuf> {
    let home = tempfile::Builder::new()
        .prefix("rusty-teams-mailcraft-demo-")
        .tempdir()?;
    for (_, folder) in FOLDERS {
        let folder = home.path().join(folder);
        std::fs::create_dir(&folder)?;
        #[cfg(unix)]
        std::fs::set_permissions(&folder, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    }
    Ok(home.keep())
}

/// The installed MailCraft with its sample mailbox, no control port and nothing of the user's.
pub fn launch(path: PathBuf, mut env: Vec<(OsString, OsString)>, home: &Path) -> Launch {
    env.retain(|(name, _)| {
        let name = name.to_string_lossy();
        name != "DBUS_SESSION_BUS_ADDRESS"
            && !name.starts_with("MAILCRAFT_")
            && !name.starts_with("GNOME_KEYRING_")
            && !FOLDERS.iter().any(|(ours, _)| *ours == name)
    });
    env.extend(
        FOLDERS
            .iter()
            .map(|(name, folder)| (name.into(), home.join(folder).into_os_string())),
    );
    Launch {
        path,
        args: vec!["--sample".into()],
        env,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_demo_has_a_home_of_its_own_and_no_way_to_the_users_session() {
        let home = make_home().unwrap();
        let env = [
            ("PATH", "/usr/bin"),
            ("HOME", "/home/me"),
            ("XDG_CONFIG_HOME", "/home/me/.config"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("XDG_DATA_DIRS", "/usr/share"),
            ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus"),
            ("GNOME_KEYRING_CONTROL", "/run/user/1000/keyring"),
            ("MAILCRAFT_CONTROL_PORT", "7991"),
        ]
        .map(|(name, value)| (name.into(), value.into()))
        .to_vec();
        let launch = launch(PathBuf::from("/usr/bin/mailcraft"), env, &home);
        assert_eq!(launch.args, ["--sample"]);
        let value = |name: &str| {
            launch
                .env
                .iter()
                .filter(|(known, _)| known == name)
                .map(|(_, value)| PathBuf::from(value))
                .collect::<Vec<_>>()
        };
        for (name, _) in FOLDERS {
            let [folder] = &value(name)[..] else {
                panic!("{name} is not there exactly once");
            };
            assert!(folder.starts_with(&home) && folder.is_dir(), "{name}");
        }
        assert_eq!(value("PATH"), [PathBuf::from("/usr/bin")]);
        assert_eq!(value("XDG_DATA_DIRS"), [PathBuf::from("/usr/share")]);
        for gone in [
            "DBUS_SESSION_BUS_ADDRESS",
            "GNOME_KEYRING_CONTROL",
            "MAILCRAFT_CONTROL_PORT",
        ] {
            assert!(value(gone).is_empty(), "{gone}");
        }
        std::fs::remove_dir_all(home).unwrap();
    }
}
