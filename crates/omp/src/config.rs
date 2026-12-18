//! Settings through the `omp config` CLI. The app never edits `config.yml`;
//! every read and write is one `omp config <verb> --json` child, run with the
//! profile's environment ([`ProfileDir::child_env`]) and an argv vector.
//!
//! Credential-typed settings come back from `list` with `redacted: true` and
//! no value. [`SettingEntry`] and [`SetOutcome`] never print a secret in
//! `Debug`, and parse errors never echo omp's output.

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use serde::de::{MapAccess, Visitor};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use crate::binary::OmpBinary;
use crate::profile::ProfileDir;

const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_STDOUT: usize = 4 << 20;
const MAX_STDERR: usize = 64 << 10;
const MAX_NOTES: usize = 5;
const MAX_NOTE_CHARS: usize = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SettingType {
    Boolean,
    Number,
    Enum,
    String,
    Array,
    Record,
}

#[derive(Clone, PartialEq)]
pub struct SettingEntry {
    pub key: String,
    /// The effective value; `None` when unset, or when `redacted`.
    pub value: Option<Value>,
    pub ty: SettingType,
    pub description: String,
    /// A configured credential: omp withholds the value.
    pub redacted: bool,
}

impl fmt::Debug for SettingEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut d = f.debug_struct("SettingEntry");
        d.field("key", &self.key);
        if self.redacted {
            d.field("value", &format_args!("<redacted>"));
        } else {
            d.field("value", &self.value);
        }
        d.field("ty", &self.ty)
            .field("description", &self.description)
            .field("redacted", &self.redacted)
            .finish()
    }
}

#[derive(Clone, PartialEq)]
pub struct SetOutcome {
    /// The value omp reports it wrote (it may differ from the input, e.g.
    /// trimmed). `None` for a credential, and when that could not be
    /// determined: a secret is never handed back.
    pub written: Option<Value>,
    /// The source that still supplies the effective value: an env var name,
    /// or `project`, `overlay`, `runtime`.
    pub overridden_by: Option<String>,
}

impl fmt::Debug for SetOutcome {
    /// `written` can be a credential; it is never printed.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SetOutcome")
            .field("written", &format_args!("<hidden>"))
            .field("overridden_by", &self.overridden_by)
            .finish()
    }
}

/// omp's words for a `config.yml` that does not parse.
const INVALID_CONFIG: &str = "Settings config is invalid";

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// omp refused (unknown key, invalid value); `valid_values` is filled for
    /// enums from omp's error text.
    #[error("{message}")]
    Rejected {
        message: String,
        valid_values: Vec<String>,
    },
    /// omp printed more than the store reads (stdout 4 MiB, stderr 64 KiB).
    #[error("omp config output exceeded {0} bytes")]
    OutputTooLarge(usize),
    #[error("could not run omp: {0}")]
    Spawn(#[from] io::Error),
    /// omp's output was not what `config --json` documents. Holds a position
    /// only, never the text.
    #[error("unexpected omp config output: {0}")]
    Parse(String),
}

impl ConfigError {
    /// omp refused because `config.yml` is not valid (it moves the file
    /// aside, so the next call runs on defaults).
    pub fn is_invalid_config(&self) -> bool {
        matches!(self, ConfigError::Rejected { message, .. } if message.contains(INVALID_CONFIG))
    }
}

fn parse_error(e: &serde_json::Error) -> ConfigError {
    ConfigError::Parse(format!(
        "{:?} at line {} column {}",
        e.classify(),
        e.line(),
        e.column()
    ))
}

#[derive(Deserialize)]
struct Raw {
    /// Present in `get` output only; `list` keys the object instead.
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    value: Option<Value>,
    #[serde(rename = "type")]
    ty: SettingType,
    #[serde(default)]
    description: String,
    #[serde(default)]
    redacted: bool,
}

impl Raw {
    fn into_entry(self, key: String) -> SettingEntry {
        SettingEntry {
            key,
            // A redacted entry never carries a value, whatever omp sent.
            value: if self.redacted { None } else { self.value },
            ty: self.ty,
            description: self.description,
            redacted: self.redacted,
        }
    }
}

/// `list --json` is an object keyed by setting path; keep omp's key order.
struct Listing(Vec<SettingEntry>);

impl<'de> Deserialize<'de> for Listing {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Listing;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object of settings")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<Listing, A::Error> {
                let mut out = Vec::with_capacity(m.size_hint().unwrap_or(0));
                while let Some((k, raw)) = m.next_entry::<String, Raw>()? {
                    out.push(raw.into_entry(k));
                }
                Ok(Listing(out))
            }
        }
        d.deserialize_map(V)
    }
}

/// Parses the output of `omp config list --json`.
pub fn parse_list(json: &str) -> Result<Vec<SettingEntry>, ConfigError> {
    serde_json::from_str::<Listing>(json)
        .map(|l| l.0)
        .map_err(|e| parse_error(&e))
}

#[derive(Deserialize)]
struct SetOut {
    #[serde(default)]
    value: Option<Value>,
    #[serde(default, rename = "overriddenBy")]
    overridden_by: Option<String>,
    #[serde(default, rename = "fallbackEnv")]
    fallback_env: Option<String>,
}

#[derive(Deserialize)]
struct ResetOut {
    #[serde(default)]
    value: Option<Value>,
    #[serde(default)]
    redacted: bool,
}

fn parse_json<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<T, ConfigError> {
    serde_json::from_slice(bytes).map_err(|e| parse_error(&e))
}

pub struct ConfigStore {
    binary: OmpBinary,
    profile: ProfileDir,
    env: Vec<(OsString, OsString)>,
}

impl fmt::Debug for ConfigStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfigStore")
            .field("binary", &self.binary)
            .field("profile", &self.profile)
            .finish_non_exhaustive()
    }
}

impl ConfigStore {
    /// Children inherit this process's environment, as [`ProfileDir::child_env`] filters it.
    pub fn new(binary: OmpBinary, profile: ProfileDir) -> Self {
        Self::with_env(binary, profile, std::env::vars_os())
    }

    /// As [`ConfigStore::new`], but over an explicit parent environment.
    pub fn with_env(
        binary: OmpBinary,
        profile: ProfileDir,
        parent_env: impl Iterator<Item = (OsString, OsString)>,
    ) -> Self {
        let env = profile.child_env(parent_env);
        Self {
            binary,
            profile,
            env,
        }
    }

    pub async fn list(&self) -> Result<Vec<SettingEntry>, ConfigError> {
        Ok(self.list_with_notes().await?.0)
    }

    /// The profile layer only (`omp config list --scope global`): values as
    /// written in the profile's `config.yml`, including path-scoped entries
    /// that the effective value drops for this directory. Measured on omp
    /// 19.7.1 and 19.8.2.
    pub async fn list_global(&self) -> Result<Vec<SettingEntry>, ConfigError> {
        let out = self
            .run(&["config", "list", "--scope", "global", "--json"])
            .await?;
        parse_list(&String::from_utf8_lossy(&out))
    }

    /// As [`ConfigStore::list`], plus what omp printed on stderr while it
    /// succeeded (a warning about a `config.yml` it could not use, for one):
    /// at most [`MAX_NOTES`] lines of [`MAX_NOTE_CHARS`] characters each.
    pub async fn list_with_notes(&self) -> Result<(Vec<SettingEntry>, Vec<String>), ConfigError> {
        let (out, err) = self.run_full(&["config", "list", "--json"]).await?;
        let entries = parse_list(&String::from_utf8_lossy(&out))?;
        let notes = String::from_utf8_lossy(&err)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .take(MAX_NOTES)
            .map(|line| line.chars().take(MAX_NOTE_CHARS).collect())
            .collect();
        Ok((entries, notes))
    }

    /// One setting. omp's `get` returns credentials unmasked (of any type,
    /// e.g. the record `images.urls.credentials`), so an entry with a value
    /// is checked against `list`, which marks configured credentials; those
    /// come back `redacted` with no value.
    pub async fn get(&self, key: &str) -> Result<SettingEntry, ConfigError> {
        let entry = self.get_raw(key).await?;
        self.mask_credential(entry).await
    }

    async fn mask_credential(&self, mut entry: SettingEntry) -> Result<SettingEntry, ConfigError> {
        if entry.value.is_some() && self.is_credential(&entry.key).await? {
            entry.value = None;
            entry.redacted = true;
        }
        Ok(entry)
    }

    async fn is_credential(&self, key: &str) -> Result<bool, ConfigError> {
        Ok(self
            .list()
            .await?
            .iter()
            .any(|e| e.key == key && e.redacted))
    }

    /// Writes `value` (one argv element, after `--`, so quotes, newlines and
    /// leading dashes arrive intact; omp trims it and parses it by the key's type).
    pub async fn set(&self, key: &str, value: &str) -> Result<SetOutcome, ConfigError> {
        // argv cannot carry NUL; say so without printing the value.
        if key.contains('\0') || value.contains('\0') {
            return Err(ConfigError::Rejected {
                message: "value contains NUL".into(),
                valid_values: Vec::new(),
            });
        }
        match self
            .run(&["config", "set", "--json", "--", key, value])
            .await
        {
            Ok(out) => {
                let out: SetOut = parse_json(&out)?;
                // Unknown credential status (list failed) counts as credential.
                let secret = self.is_credential(key).await.unwrap_or(true);
                Ok(SetOutcome {
                    written: if secret { None } else { out.value },
                    overridden_by: out.overridden_by.or(out.fallback_env),
                })
            }
            Err(ConfigError::Rejected {
                message,
                valid_values,
            }) => {
                // omp echoes what it was given; that must not be a typed secret.
                // (Only a key already configured is known to be one.)
                if value.is_empty() || !self.is_credential(key).await.unwrap_or(true) {
                    return Err(ConfigError::Rejected {
                        message,
                        valid_values,
                    });
                }
                let scrub = |t: &str| t.replace(value, "<value>").replace(value.trim(), "<value>");
                Err(ConfigError::Rejected {
                    message: scrub(&message),
                    valid_values: valid_values.iter().map(|v| scrub(v)).collect(),
                })
            }
            Err(e) => Err(e),
        }
    }

    /// Removes the key from the profile's `config.yml`; returns what applies now.
    pub async fn reset(&self, key: &str) -> Result<SettingEntry, ConfigError> {
        let out = self.run(&["config", "reset", "--json", "--", key]).await?;
        let reset: ResetOut = parse_json(&out)?;
        // `reset` reports neither type nor description.
        let mut entry = self.get_raw(key).await?;
        if reset.redacted {
            entry.value = None;
            entry.redacted = true;
        } else {
            entry.value = reset.value;
            entry.redacted = false;
            entry = self.mask_credential(entry).await?;
        }
        Ok(entry)
    }

    async fn get_raw(&self, key: &str) -> Result<SettingEntry, ConfigError> {
        let out = self.run(&["config", "get", "--json", "--", key]).await?;
        let raw: Raw = parse_json(&out)?;
        let key = raw.key.clone().unwrap_or_else(|| key.to_owned());
        Ok(raw.into_entry(key))
    }

    /// Runs `omp <args>` (argv vector, 10 s limit, cwd = profile root so no
    /// project `.omp/` applies) and returns stdout.
    async fn run(&self, args: &[&str]) -> Result<Vec<u8>, ConfigError> {
        Ok(self.run_full(args).await?.0)
    }

    /// As [`ConfigStore::run`], with stderr of a successful run as well.
    async fn run_full(&self, args: &[&str]) -> Result<(Vec<u8>, Vec<u8>), ConfigError> {
        let mut child = Command::new(&self.binary.path)
            .args(args)
            .env_clear()
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .current_dir(self.profile.root())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut stdout = child.stdout.take().expect("piped");
        let mut stderr = child.stderr.take().expect("piped");
        let work = async {
            let (out, err) = tokio::join!(
                read_capped(&mut stdout, MAX_STDOUT),
                read_capped(&mut stderr, MAX_STDERR)
            );
            let (out, err) = (out?, err?);
            let status = child.wait().await?;
            Ok::<_, ConfigError>((status, out, err))
        };
        // Dropping `work` on timeout or overflow kills the child.
        let (status, out, err) = tokio::time::timeout(TIMEOUT, work)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "omp config timed out"))??;
        if status.success() {
            Ok((out, err))
        } else {
            Err(rejection(&String::from_utf8_lossy(&err), &status))
        }
    }
}

/// Reads to EOF, failing as soon as more than `max` bytes arrive.
async fn read_capped(r: &mut (impl AsyncRead + Unpin), max: usize) -> Result<Vec<u8>, ConfigError> {
    let mut buf = Vec::new();
    r.take(max as u64 + 1).read_to_end(&mut buf).await?;
    if buf.len() > max {
        return Err(ConfigError::OutputTooLarge(max));
    }
    Ok(buf)
}

/// Builds `Rejected` from omp's stderr: the first non-empty line without its
/// `Error:` prefix, plus the list after `Valid values:` when present.
fn rejection(stderr: &str, status: &std::process::ExitStatus) -> ConfigError {
    // A `config.yml` omp cannot read comes with a stack trace ahead of the
    // message: the message is the line that names the file.
    let line = stderr
        .lines()
        .map(str::trim)
        .find(|l| {
            (l.starts_with("error: ") || l.starts_with("Error: ")) && l.contains(INVALID_CONFIG)
        })
        .or_else(|| stderr.lines().map(str::trim).find(|l| !l.is_empty()))
        .unwrap_or_default();
    let message = line
        .strip_prefix("Error: ")
        .or_else(|| line.strip_prefix("error: "))
        .unwrap_or(line);
    let message = if message.is_empty() {
        format!("omp config failed ({status})")
    } else {
        message.to_owned()
    };
    let valid_values = message
        .split_once("Valid values:")
        .map(|(_, list)| {
            list.trim()
                .trim_end_matches('.')
                .split(',')
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
                .collect()
        })
        .unwrap_or_default();
    ConfigError::Rejected {
        message,
        valid_values,
    }
}
