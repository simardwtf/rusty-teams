//! MailCraft beside Teams: what Teams knows about the separately installed MailCraft (found,
//! reachable, unread) and the user's MailCraft settings, kept in the local store.

use std::path::PathBuf;
use std::rc::Rc;

use gpui_kit::{App, Task};
use mailcraft_link::{
    Capabilities, DEFAULT_CONTROL_PORT, DetectError, Install, Launch, MAX_ATTACHMENT_BYTES, Version,
};
use store::Store;

const PATH_KEY: &str = "mailcraft.path";
const PORT_KEY: &str = "mailcraft.port";
const LAUNCH_WITH_CONTROL_KEY: &str = "mailcraft.launch_with_control";
const BADGE_KEY: &str = "mailcraft.badge";
const RAIL_KEY: &str = "mailcraft.rail";
const INSIDE_KEY: &str = "mailcraft.inside";

/// A file to email: its name (also the draft's subject), its size when known, and where it is.
pub struct EmailFile {
    pub name: String,
    pub size: Option<u64>,
    pub source: FileSource,
}

pub type FileFetch = Rc<dyn Fn(PathBuf, &mut App) -> Task<Result<PathBuf, String>>>;

pub enum FileSource {
    /// A file on this machine: handed over where it is, never copied, moved or removed.
    Local(PathBuf),
    /// Downloads the file to the given path (or to a free name beside it) and returns the path
    /// it wrote.
    Fetch(FileFetch),
}

/// When the rail shows the MailCraft launcher.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RailMode {
    /// While MailCraft is installed (never in the Flatpak build of Teams).
    #[default]
    Auto,
    Always,
    Never,
}

impl RailMode {
    pub const ALL: [RailMode; 3] = [RailMode::Auto, RailMode::Always, RailMode::Never];

    fn key(self) -> &'static str {
        match self {
            RailMode::Auto => "auto",
            RailMode::Always => "always",
            RailMode::Never => "never",
        }
    }

    fn parse(text: &str) -> Option<RailMode> {
        RailMode::ALL.into_iter().find(|mode| mode.key() == text)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailCraftSettings {
    /// The `mailcraft` program. `None` finds it on `PATH`, in `~/.local/bin` or as a Flatpak.
    pub path: Option<PathBuf>,
    /// The control port MailCraft is started with and the unread count is read from.
    pub port: u16,
    pub launch_with_control: bool,
    pub badge: bool,
    pub rail: RailMode,
    /// MailCraft opens in a tab of the Teams window, where that can work.
    pub inside: bool,
}

impl Default for MailCraftSettings {
    fn default() -> Self {
        MailCraftSettings {
            path: None,
            port: DEFAULT_CONTROL_PORT,
            launch_with_control: true,
            badge: true,
            rail: RailMode::Auto,
            inside: true,
        }
    }
}

impl MailCraftSettings {
    /// A missing or invalid value reads as its default.
    pub fn load(store: &Store) -> Self {
        let read = |key: &str| store.meta(key).ok().flatten();
        let defaults = MailCraftSettings::default();
        let switch = |key: &str, default: bool| match read(key).as_deref() {
            Some("1") => true,
            Some("0") => false,
            _ => default,
        };
        MailCraftSettings {
            path: read(PATH_KEY)
                .map(|text| text.trim().to_owned())
                .filter(|text| !text.is_empty())
                .map(PathBuf::from),
            port: read(PORT_KEY)
                .and_then(|text| text.trim().parse::<u16>().ok())
                .filter(|port| *port != 0)
                .unwrap_or(defaults.port),
            launch_with_control: switch(LAUNCH_WITH_CONTROL_KEY, defaults.launch_with_control),
            badge: switch(BADGE_KEY, defaults.badge),
            rail: read(RAIL_KEY)
                .and_then(|text| RailMode::parse(text.trim()))
                .unwrap_or(defaults.rail),
            inside: switch(INSIDE_KEY, defaults.inside),
        }
    }

    /// Whether MailCraft's place was ever saved; until then the computer decides it.
    pub fn inside_chosen(store: &Store) -> bool {
        matches!(
            store.meta(INSIDE_KEY).ok().flatten().as_deref(),
            Some("0" | "1")
        )
    }

    pub fn save(&self, store: &Store) {
        let switch = |on: bool| if on { "1" } else { "0" }.to_owned();
        let path = self
            .path
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        let values = [
            (PATH_KEY, path),
            (PORT_KEY, self.port.to_string()),
            (LAUNCH_WITH_CONTROL_KEY, switch(self.launch_with_control)),
            (BADGE_KEY, switch(self.badge)),
            (RAIL_KEY, self.rail.key().to_owned()),
            (INSIDE_KEY, switch(self.inside)),
        ];
        for (key, value) in values {
            if let Err(error) = store.set_meta(key, &value) {
                log::warn!("could not save {key}: {error}");
            }
        }
    }
}

/// Whether a usable MailCraft is installed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Availability {
    /// Detection has not answered yet.
    #[default]
    Unknown,
    Missing,
    TooOld {
        found: String,
    },
    Installed {
        version: String,
        /// A Flatpak MailCraft cannot read Teams' staging folder.
        flatpak: bool,
    },
    /// Teams runs in a Flatpak sandbox, which neither sees nor starts the host's MailCraft: this
    /// build of Teams cannot use MailCraft at all.
    Unavailable,
}

impl Availability {
    /// A binary that cannot be run or whose version cannot be read counts as missing.
    pub fn from_detection(result: &Result<Install, DetectError>) -> Self {
        match result {
            Ok(install) => Availability::Installed {
                version: version_text(install.version),
                flatpak: matches!(install.launch, Launch::Flatpak { .. }),
            },
            Err(DetectError::TooOld { found, .. }) => Availability::TooOld {
                found: version_text(*found),
            },
            Err(_) => Availability::Missing,
        }
    }
}

pub fn version_text(Version(major, minor, patch): Version) -> String {
    format!("{major}.{minor}.{patch}")
}

/// What answers on the control port.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Reach {
    /// No key file for the port: MailCraft runs without its control channel, or not at all.
    #[default]
    NotRunning,
    /// A start with the control channel wrote no key file, so a MailCraft that runs without
    /// the channel took it over.
    NoControl,
    /// Something that is not MailCraft answers on the port.
    PortTaken,
    Connected(Capabilities),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MailCraftModel {
    pub availability: Availability,
    pub reach: Reach,
    /// Unread messages in the Inbox folders of the user's own accounts, read while the
    /// control channel answers and the badge is on.
    pub unread: Option<u32>,
}

/// How "Email this file" can work right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmailLevel {
    /// MailCraft is missing or too old: the setup card.
    Setup,
    /// A draft with the file attached, through the control channel.
    Attach,
    /// A new message without the file, which is saved to Downloads.
    Mailto,
    /// Not offered: detection has not answered yet, or this build of Teams cannot use MailCraft
    /// (the Flatpak build).
    None,
}

/// What "Email this file" does with one file now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmailStep {
    /// MailCraft is missing or too old: the setup card.
    Setup,
    /// Larger than MailCraft takes: nothing is downloaded.
    TooLarge,
    /// A draft with the file attached through the control channel. `launch_first`: no key file
    /// yet, so MailCraft is started with its channel first.
    Attach { launch_first: bool },
    /// A new message without the file, which is saved to Downloads.
    Mailto,
}

/// The step for a file of `size` bytes (`None`: not known before the download). `key_present`:
/// MailCraft's control key file exists for the port. Detection that has not answered yet offers
/// no action at all (`EmailLevel::None`), nor does an unavailable MailCraft, so neither gets here.
pub fn email_step(
    model: &MailCraftModel,
    settings: &MailCraftSettings,
    key_present: bool,
    size: Option<u64>,
) -> EmailStep {
    let Availability::Installed { flatpak, .. } = &model.availability else {
        return EmailStep::Setup;
    };
    if size.is_some_and(|size| size > MAX_ATTACHMENT_BYTES) {
        return EmailStep::TooLarge;
    }
    // A Flatpak MailCraft cannot read Teams' staging folder.
    if *flatpak {
        return EmailStep::Mailto;
    }
    match (model.reach, key_present) {
        (Reach::PortTaken, _) => EmailStep::Mailto,
        (Reach::Connected(capabilities), true) => {
            if capabilities.compose && capabilities.attach_path {
                EmailStep::Attach {
                    launch_first: false,
                }
            } else {
                EmailStep::Mailto
            }
        }
        // A key file the poller has not read yet: the attach path asks MailCraft itself.
        (_, true) => EmailStep::Attach {
            launch_first: false,
        },
        // A start with the channel was taken over by a MailCraft that runs without it.
        (Reach::NoControl, false) => EmailStep::Mailto,
        (_, false) if settings.launch_with_control => EmailStep::Attach { launch_first: true },
        (_, false) => EmailStep::Mailto,
    }
}

impl MailCraftModel {
    fn installed(&self) -> bool {
        matches!(self.availability, Availability::Installed { .. })
    }

    pub fn show_launcher(&self, mode: RailMode) -> bool {
        match mode {
            RailMode::Auto => self.installed(),
            RailMode::Always => true,
            RailMode::Never => false,
        }
    }

    /// The count on the launcher. An empty Inbox shows no pill, like the rail's other items.
    pub fn badge(&self, settings: &MailCraftSettings) -> Option<u32> {
        let connected = matches!(self.reach, Reach::Connected(_));
        (settings.badge && self.installed() && connected)
            .then_some(self.unread)
            .flatten()
            .filter(|count| *count > 0)
    }

    pub fn tooltip_key(&self) -> &'static str {
        match (&self.availability, self.reach, self.unread) {
            (Availability::Missing, _, _) => "mailcraft.tooltip_missing",
            (Availability::TooOld { .. }, _, _) => "mailcraft.tooltip_too_old",
            (Availability::Unavailable, _, _) => "mailcraft.unavailable_flatpak_teams",
            (Availability::Installed { .. }, Reach::Connected(_), Some(_)) => {
                "mailcraft.tooltip_unread"
            }
            (Availability::Installed { .. }, Reach::Connected(_), None)
            | (Availability::Unknown, _, _) => "mailcraft.tooltip_open",
            (Availability::Installed { .. }, _, _) => "mailcraft.tooltip_no_count",
        }
    }

    pub fn email_level(&self) -> EmailLevel {
        match &self.availability {
            Availability::Unknown | Availability::Unavailable => EmailLevel::None,
            Availability::Missing | Availability::TooOld { .. } => EmailLevel::Setup,
            Availability::Installed { flatpak, .. } => match self.reach {
                Reach::Connected(capabilities)
                    if !flatpak && capabilities.compose && capabilities.attach_path =>
                {
                    EmailLevel::Attach
                }
                _ => EmailLevel::Mailto,
            },
        }
    }
}
