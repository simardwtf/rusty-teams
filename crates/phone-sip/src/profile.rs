//! The private baresip profile directory passed as `-f <dir>`.
//!
//! Layout (all created by us; baresip creates nothing else):
//! `config` (0600), `accounts` (0600, empty until Task 13 writes the SIP line), `voipms-ca.pem`
//! (0600, the pinned CA bundle). The directory itself is 0700.

use std::io::{self, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};

use phone_core::Secret;

/// Pinned CA chain for the VoIP.ms device servers, see `certs/README.md`.
pub const VOIPMS_CA_PEM: &str = include_str!("../certs/voipms-ca.pem");

const CA_FILE_NAME: &str = "voipms-ca.pem";
const DEFAULT_MODULE_PATH: &str = "/usr/lib/baresip/modules";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AccountError {
    #[error("account field `{0}` contains characters that are not allowed")]
    InvalidField(&'static str),
    #[error("the SIP password contains a quote or control character")]
    InvalidPassword,
}

/// Reserves a free loopback TCP port by binding port 0 and releasing it. baresip never reports
/// the port it bound itself, so the app picks one and verifies it by connecting.
pub fn pick_loopback_port() -> io::Result<u16> {
    let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    Ok(l.local_addr()?.port())
}

/// `pulse.so` when installed under `module_path`, otherwise `alsa.so`.
pub fn default_audio_module(module_path: &Path) -> &'static str {
    if module_path.join("pulse.so").is_file() {
        "pulse.so"
    } else {
        "alsa.so"
    }
}

#[derive(Debug, Clone)]
pub struct ProfileConfig {
    /// Loopback port for `ctrl_tcp_listen`, chosen with [`pick_loopback_port`].
    pub ctrl_port: u16,
    /// Directory holding baresip's modules; written explicitly into `config`.
    pub module_path: PathBuf,
    /// Audio module file name (`pulse.so`, `alsa.so`, ...).
    pub audio_module: String,
    /// `audio_player <module>,<device>` device; `None` leaves baresip's default.
    pub audio_player: Option<String>,
    /// `audio_source <module>,<device>` device; `None` leaves baresip's default.
    pub audio_source: Option<String>,
    /// Trust anchor file. `None` writes the pinned VoIP.ms CA into the profile and uses that;
    /// `Some` points `sip_cafile` at the given file (tests, advanced users).
    pub ca_file: Option<PathBuf>,
    /// Incoming calls ring silently: `audio_path` points at the private profile directory,
    /// which holds no sound files, so baresip finds no `ring.wav`. Its other sounds (ringback,
    /// busy) go silent with it.
    pub silent_ring: bool,
}

impl ProfileConfig {
    pub fn new(ctrl_port: u16) -> Self {
        let module_path = PathBuf::from(DEFAULT_MODULE_PATH);
        Self {
            ctrl_port,
            audio_module: default_audio_module(&module_path).to_owned(),
            module_path,
            audio_player: None,
            audio_source: None,
            ca_file: None,
            silent_ring: false,
        }
    }
}

/// An account line without its password (the password is passed separately, see `render`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountLine {
    user: String,
    host: String,
    regint: Option<u32>,
}

fn clean(s: &str, allowed_extra: &[char]) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || allowed_extra.contains(&c))
}

impl AccountLine {
    pub fn new(user: &str, host: &str) -> Result<Self, AccountError> {
        if !clean(user, &['.', '_', '-', '+']) {
            return Err(AccountError::InvalidField("user"));
        }
        if !clean(host, &['.', '-']) {
            return Err(AccountError::InvalidField("host"));
        }
        Ok(Self {
            user: user.to_owned(),
            host: host.to_owned(),
            regint: None,
        })
    }

    pub fn with_regint(mut self, seconds: u32) -> Self {
        self.regint = Some(seconds);
        self
    }

    pub fn user(&self) -> &str {
        &self.user
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    /// `<sip:user@host;transport=tls>;mediaenc=srtp-mand[;regint=n][;auth_pass="…"]`.
    ///
    /// `transport=tls` must sit inside the `<…>` URI. On the installed baresip 1.1.0 that
    /// parameter selects the REGISTER transport: present, the process opens TLS (port 5061)
    /// and emits no SIP on UDP or TCP; absent, it emits a UDP REGISTER. `srtp-mand` does not
    /// require TLS (spike t6). `sip_trans_def tls` in the generated config is the default
    /// `uri_match_transport` uses when an outbound peer URI has no transport parameter. It
    /// does not by itself select the REGISTER transport (measured: `sip_trans_def tls` with
    /// no URI parameter still emits UDP REGISTER).
    pub fn render(&self, password: Option<&Secret>) -> Result<String, AccountError> {
        let mut s = format!(
            "<sip:{}@{};transport=tls>;mediaenc=srtp-mand",
            self.user, self.host
        );
        if let Some(r) = self.regint {
            s.push_str(&format!(";regint={r}"));
        }
        if let Some(p) = password {
            let p = p.expose();
            if p.chars().any(|c| c == '"' || c.is_control()) {
                return Err(AccountError::InvalidPassword);
            }
            s.push_str(";auth_pass=\"");
            s.push_str(p);
            s.push('"');
        }
        Ok(s)
    }
}

/// Removes every `auth_pass` parameter (quoted or bare) from an account line.
fn strip_auth_pass(line: &str) -> String {
    const KEY: &str = ";auth_pass=";
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(i) = rest.find(KEY) {
        out.push_str(&rest[..i]);
        let value = &rest[i + KEY.len()..];
        let end = match value.strip_prefix('"') {
            Some(q) => q.find('"').map_or(value.len(), |j| j + 2),
            None => value.find(';').unwrap_or(value.len()),
        };
        rest = &value[end..];
    }
    out.push_str(rest);
    out
}

pub struct PrivateProfile {
    root: PathBuf,
}

impl PrivateProfile {
    /// Creates (or refreshes) the profile in `root`.
    pub fn create(root: &Path, cfg: &ProfileConfig) -> io::Result<Self> {
        make_private_dir(root)?;
        sweep_temp_files(root);
        let ca_path = match &cfg.ca_file {
            Some(p) => p.clone(),
            None => {
                let p = root.join(CA_FILE_NAME);
                write_private(&p, VOIPMS_CA_PEM.as_bytes())?;
                p
            }
        };
        let config = render_config(cfg, &ca_path, root)?;
        write_private(&root.join("config"), config.as_bytes())?;
        // baresip writes a template when `accounts` is missing; give it an empty file.
        let accounts = root.join("accounts");
        if !accounts.exists() {
            write_private(&accounts, b"")?;
        }
        Ok(Self {
            root: root.to_path_buf(),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn config_path(&self) -> PathBuf {
        self.root.join("config")
    }

    pub fn accounts_path(&self) -> PathBuf {
        self.root.join("accounts")
    }

    /// Replaces the `accounts` file. Passwords appear in it only for lines given one; callers
    /// run [`strip_passwords`](Self::strip_passwords) once registration succeeded.
    pub fn write_accounts(&self, accounts: &[(&AccountLine, Option<&Secret>)]) -> io::Result<()> {
        let mut text = String::new();
        for (line, pw) in accounts {
            let rendered = line
                .render(*pw)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            text.push_str(&rendered);
            text.push('\n');
        }
        let secret = Secret::new(text);
        write_private(&self.accounts_path(), secret.expose().as_bytes())
    }

    /// Points `ctrl_tcp_listen` at a new loopback port (the supervisor picks a fresh one per start).
    pub fn set_ctrl_port(&self, port: u16) -> io::Result<()> {
        const KEY: &str = "ctrl_tcp_listen ";
        let text = std::fs::read_to_string(self.config_path())?;
        let mut replaced = false;
        let mut out = String::with_capacity(text.len());
        for line in text.split_inclusive('\n') {
            if line.starts_with(KEY) {
                out.push_str(&format!("{KEY}127.0.0.1:{port}\n"));
                replaced = true;
            } else {
                out.push_str(line);
            }
        }
        if !replaced {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "config has no ctrl_tcp_listen line",
            ));
        }
        write_private(&self.config_path(), out.as_bytes())
    }

    /// Rewrites `accounts` without any `auth_pass` parameter; other content is unchanged.
    pub fn strip_passwords(&self) -> io::Result<()> {
        let text = Secret::new(std::fs::read_to_string(self.accounts_path())?);
        let stripped: String = text
            .expose()
            .split_inclusive('\n')
            .map(strip_auth_pass)
            .collect();
        write_private(&self.accounts_path(), stripped.as_bytes())
    }
}

fn value_ok(label: &'static str, v: &str) -> io::Result<()> {
    if v.is_empty() || v.chars().any(|c| c.is_control() || c == '"') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("profile value `{label}` is empty or contains a quote or control character"),
        ));
    }
    Ok(())
}

/// Whether `name` is an audio module baresip may load from `module_path`: letters, digits,
/// `_` and `-`, with an optional `.so`. Never a path, so no other shared object can be named.
pub fn valid_audio_module(name: &str) -> bool {
    let stem = name.strip_suffix(".so").unwrap_or(name);
    !stem.is_empty()
        && stem
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn render_config(cfg: &ProfileConfig, ca: &Path, root: &Path) -> io::Result<String> {
    let module_path = cfg.module_path.to_string_lossy();
    let ca = ca.to_string_lossy();
    value_ok("module_path", &module_path)?;
    value_ok("sip_cafile", &ca)?;
    if !valid_audio_module(&cfg.audio_module) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "profile value `audio_module` is not a module name",
        ));
    }
    let mut s = String::new();
    // Values are quoted: baresip splits unquoted values at whitespace (measured, 1.1.0).
    s.push_str(&format!("module_path \"{module_path}\"\n"));
    // `srtp.so` before `account.so`: account.so resolves `mediaenc` while it loads, and a
    // later srtp registration leaves `srtp-mand` unattached (measured, 1.1.0).
    for m in [
        "ctrl_tcp.so",
        "srtp.so",
        "account.so",
        "menu.so",
        // Offered in this order. A VoIP.ms sub account may allow G.722 only, and answers 488
        // to an offer without it.
        "g722.so",
        "g711.so",
        "opus.so",
    ] {
        s.push_str(&format!("module {m}\n"));
    }
    s.push_str(&format!("module {}\n", cfg.audio_module));
    let module_name = cfg.audio_module.trim_end_matches(".so");
    for (key, dev) in [
        ("audio_player", &cfg.audio_player),
        ("audio_source", &cfg.audio_source),
    ] {
        if let Some(d) = dev {
            value_ok(key, d)?;
            s.push_str(&format!("{key} \"{module_name},{d}\"\n"));
        }
    }
    if cfg.silent_ring {
        let dir = root.to_string_lossy();
        value_ok("audio_path", &dir)?;
        s.push_str(&format!("audio_path \"{dir}\"\n"));
    }
    s.push_str(&format!("ctrl_tcp_listen 127.0.0.1:{}\n", cfg.ctrl_port));
    s.push_str(&format!("sip_cafile \"{ca}\"\n"));
    s.push_str("sip_verify_server yes\n");
    // Outbound account matching when the peer URI has no transport parameter. REGISTER
    // transport is the account URI parameter, not this key (see `AccountLine::render`).
    s.push_str("sip_trans_def tls\n");
    Ok(s)
}

#[cfg(unix)]
fn make_private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn make_private_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)
}

/// Atomic 0600 write: temp file in the same directory, fsync, rename over the target.
fn write_private(path: &Path, content: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    // `NamedTempFile` creates its file 0600 on Unix.
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(content)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// Removes `.tmp*` leftovers of an interrupted atomic write (they may hold a password).
fn sweep_temp_files(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        if e.file_name().to_string_lossy().starts_with(".tmp")
            && e.file_type().is_ok_and(|t| t.is_file())
        {
            let _ = std::fs::remove_file(e.path());
        }
    }
}
