//! The phone settings the Settings page edits, kept in `phone_settings`. The key constants
//! here are the single source for every reader of those keys.

use std::path::PathBuf;

use std::path::Path;

use phone_sip::{PrivateProfile, ProfileConfig, valid_audio_module};
use phone_store::PhoneStore;

pub use super::sync::{BACKFILL_DAYS, MAX_BACKFILL_DAYS};

/// SIP device hostname calls register to (an entry of the provider's server list).
pub const SIP_SERVER: &str = "sip_server";
/// The VoIP.ms sub account (SIP user) calls register as.
pub const SUB_ACCOUNT: &str = "sub_account";
/// The default number, E.164.
pub const DEFAULT_NUMBER: &str = "default_number";
/// The user's baresip binary; blank searches as usual.
pub const BARESIP_PATH: &str = "baresip_path";
/// Show the SMS text in toasts. Absent means off: SMS often carry one-time codes.
pub const PREVIEW_TEXT: &str = "preview_text";
/// First-sync backfill in days.
pub const BACKFILL_DAYS_KEY: &str = "backfill_days";
/// The global "pause sending" switch.
pub const PAUSE_SENDING: &str = "pause_sending";
/// baresip audio module (`pulse`, `alsa`, ...); blank is the system default.
pub const AUDIO_MODULE: &str = "audio_module";
/// Microphone device string; blank is the system default.
pub const AUDIO_DEVICE_IN: &str = "audio_device_in";
/// Speaker device string; blank is the system default.
pub const AUDIO_DEVICE_OUT: &str = "audio_device_out";
pub const RINGTONE: &str = "ringtone";

/// What an incoming phone call sounds like.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ringtone {
    /// baresip's own ring sound.
    Baresip,
    Silent,
}

impl Ringtone {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Baresip => "baresip",
            Self::Silent => "silent",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "baresip" => Some(Self::Baresip),
            "silent" => Some(Self::Silent),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhoneSettings {
    /// First-sync backfill in days, `1..=90`. A change applies the next time a first sync
    /// runs (a newly connected account); an account already synced is not re-fetched.
    pub backfill_days: u16,
    pub preview_text: bool,
    pub baresip_path: Option<PathBuf>,
    pub audio_module: String,
    pub audio_device_in: String,
    pub audio_device_out: String,
    pub ringtone: Ringtone,
    pub sip_server: Option<String>,
    pub sub_account: Option<String>,
    pub default_number: Option<String>,
    pub pause_sending: bool,
}

impl Default for PhoneSettings {
    fn default() -> Self {
        Self {
            backfill_days: BACKFILL_DAYS,
            preview_text: false,
            baresip_path: None,
            audio_module: String::new(),
            audio_device_in: String::new(),
            audio_device_out: String::new(),
            ringtone: Ringtone::Baresip,
            sip_server: None,
            sub_account: None,
            default_number: None,
            pause_sending: false,
        }
    }
}

fn text(value: Option<String>) -> String {
    value.map(|v| v.trim().to_owned()).unwrap_or_default()
}

fn flag(value: Option<String>) -> bool {
    value.as_deref() == Some("true")
}

fn non_blank(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}

fn trimmed(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

impl PhoneSettings {
    /// Reads every key; absent or unreadable values take the default.
    pub fn load(store: &PhoneStore) -> phone_store::Result<Self> {
        let defaults = Self::default();
        let backfill = store
            .get_setting(BACKFILL_DAYS_KEY)?
            .and_then(|v| v.trim().parse::<u16>().ok())
            .map_or(defaults.backfill_days, clamp_backfill);
        Ok(Self {
            backfill_days: backfill,
            preview_text: flag(store.get_setting(PREVIEW_TEXT)?),
            baresip_path: non_blank(text(store.get_setting(BARESIP_PATH)?)).map(PathBuf::from),
            audio_module: text(store.get_setting(AUDIO_MODULE)?),
            audio_device_in: text(store.get_setting(AUDIO_DEVICE_IN)?),
            audio_device_out: text(store.get_setting(AUDIO_DEVICE_OUT)?),
            ringtone: store
                .get_setting(RINGTONE)?
                .and_then(|v| Ringtone::parse(v.trim()))
                .unwrap_or(defaults.ringtone),
            sip_server: non_blank(text(store.get_setting(SIP_SERVER)?)),
            sub_account: non_blank(text(store.get_setting(SUB_ACCOUNT)?)),
            default_number: non_blank(text(store.get_setting(DEFAULT_NUMBER)?)),
            pause_sending: flag(store.get_setting(PAUSE_SENDING)?),
        })
    }

    /// The values as `save` stores them: backfill clamped, text trimmed.
    pub fn normalized(&self) -> Self {
        Self {
            backfill_days: clamp_backfill(self.backfill_days),
            baresip_path: self
                .baresip_path
                .as_ref()
                .filter(|path| !path.to_string_lossy().trim().is_empty())
                .map(|path| PathBuf::from(path.to_string_lossy().trim())),
            audio_module: self.audio_module.trim().to_owned(),
            audio_device_in: self.audio_device_in.trim().to_owned(),
            audio_device_out: self.audio_device_out.trim().to_owned(),
            sip_server: trimmed(&self.sip_server),
            sub_account: trimmed(&self.sub_account),
            default_number: trimmed(&self.default_number),
            ..self.clone()
        }
    }

    pub fn save(&self, store: &PhoneStore) -> phone_store::Result<()> {
        let s = self.normalized();
        let flag = |on: bool| if on { "true" } else { "false" };
        store.set_setting(BACKFILL_DAYS_KEY, &s.backfill_days.to_string())?;
        store.set_setting(PREVIEW_TEXT, flag(s.preview_text))?;
        store.set_setting(
            BARESIP_PATH,
            &s.baresip_path
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default(),
        )?;
        store.set_setting(AUDIO_MODULE, &s.audio_module)?;
        store.set_setting(AUDIO_DEVICE_IN, &s.audio_device_in)?;
        store.set_setting(AUDIO_DEVICE_OUT, &s.audio_device_out)?;
        store.set_setting(RINGTONE, s.ringtone.as_str())?;
        store.set_setting(SIP_SERVER, s.sip_server.as_deref().unwrap_or(""))?;
        store.set_setting(SUB_ACCOUNT, s.sub_account.as_deref().unwrap_or(""))?;
        store.set_setting(DEFAULT_NUMBER, s.default_number.as_deref().unwrap_or(""))?;
        store.set_setting(PAUSE_SENDING, flag(s.pause_sending))
    }

    /// Whether `other` differs in something the call engine reads at start: the engine
    /// restarts for those, not for backfill, toast preview or pausing.
    pub fn engine_differs(&self, other: &Self) -> bool {
        let (a, b) = (self.normalized(), other.normalized());
        a.sip_server != b.sip_server
            || a.sub_account != b.sub_account
            || a.default_number != b.default_number
            || a.baresip_path != b.baresip_path
            || a.audio_module != b.audio_module
            || a.audio_device_in != b.audio_device_in
            || a.audio_device_out != b.audio_device_out
            || a.ringtone != b.ringtone
    }

    /// Blank (the system default) or a module name baresip can load; never a path.
    pub fn audio_module_valid(&self) -> bool {
        let module = self.audio_module.trim();
        module.is_empty() || valid_audio_module(module)
    }

    /// Writes the private baresip profile in `root` for these settings, the control channel on
    /// `ctrl_port`. The call engine starts from exactly this.
    pub fn write_profile(&self, root: &Path, ctrl_port: u16) -> std::io::Result<PrivateProfile> {
        PrivateProfile::create(root, &self.profile_config(ctrl_port))
    }

    /// The baresip profile `config` for these settings, listening on `ctrl_port`. An audio
    /// module that is not a module name keeps the default.
    pub fn profile_config(&self, ctrl_port: u16) -> ProfileConfig {
        let mut config = ProfileConfig::new(ctrl_port);
        let module = self.audio_module.trim();
        if !module.is_empty() && valid_audio_module(module) {
            config.audio_module = if module.ends_with(".so") {
                module.to_owned()
            } else {
                format!("{module}.so")
            };
        }
        let device = |value: &str| non_blank(value.trim().to_owned());
        // baresip's player is the speaker, its source the microphone.
        config.audio_player = device(&self.audio_device_out);
        config.audio_source = device(&self.audio_device_in);
        config.silent_ring = self.ringtone == Ringtone::Silent;
        config
    }
}

fn clamp_backfill(days: u16) -> u16 {
    days.clamp(1, MAX_BACKFILL_DAYS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_spec() {
        let store = PhoneStore::open_in_memory().unwrap();
        let s = PhoneSettings::default();
        assert_eq!(s.backfill_days, 30);
        assert!(!s.preview_text, "preview text is off by default");
        assert!(!s.pause_sending);
        assert_eq!(s.ringtone, Ringtone::Baresip);
        assert_eq!(s.baresip_path, None);
        assert_eq!(s.sip_server, None);
        assert!(s.audio_module.is_empty() && s.audio_device_in.is_empty());
        assert!(s.audio_device_out.is_empty(), "blank is the system default");
        // An empty store reads as the defaults, and they survive a save.
        assert_eq!(PhoneSettings::load(&store).unwrap(), s);
        s.save(&store).unwrap();
        assert_eq!(PhoneSettings::load(&store).unwrap(), s);
        assert_eq!(MAX_BACKFILL_DAYS, 90);
    }

    #[test]
    fn backfill_clamped_to_90() {
        let store = PhoneStore::open_in_memory().unwrap();
        let mut s = PhoneSettings::default();
        for (given, stored) in [(500, 90), (91, 90), (90, 90), (1, 1), (0, 1)] {
            s.backfill_days = given;
            s.save(&store).unwrap();
            assert_eq!(PhoneSettings::load(&store).unwrap().backfill_days, stored);
        }
        // A hand-edited value is clamped on load; unreadable text falls back to the default.
        store.set_setting(BACKFILL_DAYS_KEY, "4000").unwrap();
        assert_eq!(PhoneSettings::load(&store).unwrap().backfill_days, 90);
        store.set_setting(BACKFILL_DAYS_KEY, "soon").unwrap();
        assert_eq!(PhoneSettings::load(&store).unwrap().backfill_days, 30);
    }

    #[test]
    fn settings_round_trip_through_the_store() {
        let store = PhoneStore::open_in_memory().unwrap();
        let s = PhoneSettings {
            backfill_days: 45,
            preview_text: true,
            baresip_path: Some("/opt/baresip/bin/baresip".into()),
            audio_module: "pulse".into(),
            audio_device_in: "alsa_input.demo".into(),
            audio_device_out: "alsa_output.demo".into(),
            ringtone: Ringtone::Silent,
            sip_server: Some("montreal1.voip.ms".into()),
            sub_account: Some("100000_phone".into()),
            default_number: Some("+14385550100".into()),
            pause_sending: true,
        };
        s.save(&store).unwrap();
        assert_eq!(PhoneSettings::load(&store).unwrap(), s);
        // The notification and pause readers see the same keys.
        assert!(super::super::notify::preview_on(
            store.get_setting(PREVIEW_TEXT).unwrap().as_deref()
        ));
    }

    #[test]
    fn the_choices_round_trip_and_restart_calls() {
        let store = PhoneStore::open_in_memory().unwrap();
        let s = PhoneSettings {
            sub_account: Some(" 100000_phone ".into()),
            default_number: Some("  ".into()),
            ..PhoneSettings::default()
        };
        s.save(&store).unwrap();
        let loaded = PhoneSettings::load(&store).unwrap();
        assert_eq!(loaded.sub_account.as_deref(), Some("100000_phone"));
        assert_eq!(loaded.default_number, None);
        assert_eq!(
            store.get_setting(DEFAULT_NUMBER).unwrap().as_deref(),
            Some("")
        );
        let base = PhoneSettings::default();
        let mut a = base.clone();
        a.sub_account = Some("x".into());
        let mut b = base.clone();
        b.default_number = Some("+14385550100".into());
        assert!(base.engine_differs(&a) && base.engine_differs(&b));
    }

    #[test]
    fn only_engine_settings_restart_the_engine() {
        let base = PhoneSettings::default();
        let mut changed = base.clone();
        changed.backfill_days = 60;
        changed.preview_text = true;
        changed.pause_sending = true;
        assert!(!base.engine_differs(&changed));
        for edit in [
            (|s: &mut PhoneSettings| s.audio_module = "alsa".into()) as fn(&mut PhoneSettings),
            |s| s.audio_device_in = "hw:1".into(),
            |s| s.audio_device_out = "hw:2".into(),
            |s| s.ringtone = Ringtone::Silent,
            |s| s.sip_server = Some("montreal1.voip.ms".into()),
            |s| s.baresip_path = Some("/opt/baresip".into()),
        ] {
            let mut s = base.clone();
            edit(&mut s);
            assert!(base.engine_differs(&s));
        }
    }

    #[test]
    fn audio_settings_render_into_the_profile_config() {
        let dir = tempfile::tempdir().unwrap();
        // `write_profile` is what the call engine start runs.
        let read = |s: &PhoneSettings| {
            let profile = s.write_profile(dir.path(), 41_234).unwrap();
            std::fs::read_to_string(profile.config_path()).unwrap()
        };
        let mut s = PhoneSettings::default();
        let before = read(&s);
        assert!(!before.contains("audio_player") && !before.contains("audio_path"));
        s.audio_module = "alsa".into();
        s.audio_device_out = "hw:1,0".into();
        s.audio_device_in = " hw:2,0 ".into();
        s.ringtone = Ringtone::Silent;
        let after = read(&s);
        assert!(after.contains("module alsa.so"), "{after}");
        assert!(after.contains("audio_player \"alsa,hw:1,0\""), "{after}");
        assert!(after.contains("audio_source \"alsa,hw:2,0\""), "{after}");
        assert!(after.contains("audio_path"), "{after}");
    }

    #[test]
    fn an_audio_module_path_never_reaches_the_profile() {
        let dir = tempfile::tempdir().unwrap();
        let default = PhoneSettings::default().profile_config(1).audio_module;
        for bad in ["../../tmp/x", "/abs/x.so", "alsa x"] {
            let s = PhoneSettings {
                audio_module: bad.into(),
                ..PhoneSettings::default()
            };
            assert!(!s.audio_module_valid(), "{bad}");
            assert_eq!(s.profile_config(1).audio_module, default, "{bad}");
            let text =
                std::fs::read_to_string(s.write_profile(dir.path(), 1).unwrap().config_path())
                    .unwrap();
            assert!(!text.contains("tmp/x") && !text.contains("/abs"), "{text}");
        }
        for (good, module) in [("pulse", "pulse.so"), ("alsa.so", "alsa.so")] {
            let s = PhoneSettings {
                audio_module: good.into(),
                ..PhoneSettings::default()
            };
            assert!(s.audio_module_valid());
            assert_eq!(s.profile_config(1).audio_module, module);
        }
        assert!(
            PhoneSettings::default().audio_module_valid(),
            "blank is the default"
        );
    }
}
