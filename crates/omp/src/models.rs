//! Models and custom providers: the model picker (`get_model_picker`), the
//! per-session model switch (`set_model`), and `models.yml` of the app's
//! profile, where custom providers live.
//!
//! `write_custom_provider` edits the file as text: it replaces the keys it
//! owns inside one provider's block and leaves every other line (other
//! providers, unknown keys, comments) as it found it. A parse-and-dump would
//! drop whatever it does not model.
//! Only block-style files are edited; an inline `providers: {...}` is refused
//! rather than rewritten.
//!
//! A key never goes in the file: `key_env` names an environment variable
//! (`MY_KEY` or `$MY_KEY`), and anything that is not shaped like one is
//! refused, so a pasted key cannot reach disk through this path.

use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::client::{RpcClient, RpcError};
use crate::host::ModelRef;
use crate::profile::{ProfileDir, inheritable_variable};

/// One row of omp's model picker.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModelRow {
    pub provider: String,
    pub id: String,
    pub name: String,
    /// Roles the model holds (`default`, `smol`, ...).
    pub roles: Vec<String>,
    /// The steps of the thinking slider, lowest first.
    pub thinking: Vec<String>,
    /// The level the model would run at.
    pub thinking_level: Option<String>,
    pub over_context: bool,
    /// The profile's current default.
    pub current: bool,
}

impl ModelRow {
    pub fn model_ref(&self) -> ModelRef {
        ModelRef {
            provider: self.provider.clone(),
            model_id: self.id.clone(),
        }
    }
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect()
}

/// The rows of a `get_model_picker` answer; a row without provider and id is
/// skipped.
pub fn parse_picker(answer: &Value) -> Vec<ModelRow> {
    answer["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let provider = row["provider"].as_str()?.to_owned();
            let id = row["id"].as_str()?.to_owned();
            let name = row["name"].as_str().unwrap_or(&id).to_owned();
            Some(ModelRow {
                provider,
                id,
                name,
                roles: strings(&row["roles"]),
                thinking: strings(&row["thinking"]),
                thinking_level: row["thinkingLevel"].as_str().map(str::to_owned),
                over_context: row["overContext"].as_bool() == Some(true),
                current: row["current"].as_bool() == Some(true),
            })
        })
        .collect()
}

/// `get_model_picker`: omp's picker, ranked as its TUI ranks it. A blank
/// `query` browses; `provider/` limits to a provider.
pub async fn model_picker(
    client: &RpcClient,
    query: &str,
    limit: usize,
) -> Result<Vec<ModelRow>, RpcError> {
    let answer = client
        .request(
            "get_model_picker",
            json!({ "query": query, "limit": limit }),
        )
        .await?;
    Ok(parse_picker(&answer))
}

/// `set_model` for the session behind `client`, at `thinking` when given.
/// Nothing is persisted by omp; the default model is `modelRoles`.
pub async fn set_model(
    client: &RpcClient,
    model: &ModelRef,
    thinking: Option<&str>,
) -> Result<(), RpcError> {
    let mut params = json!({ "provider": model.provider, "modelId": model.model_id });
    if let Some(level) = thinking {
        params["thinkingLevel"] = json!(level);
    }
    client.request("set_model", params).await.map(drop)
}

// ---- models.yml -------------------------------------------------------

/// The chat transports a custom provider can use (omp's `api` values; the
/// judgment and runner transports are not offered).
pub const API_TYPES: &[&str] = &[
    "openai-completions",
    "openai-responses",
    "anthropic-messages",
    "google-generative-ai",
    "google-vertex",
    "azure-openai-responses",
    "bedrock-converse-stream",
    "openai-codex-responses",
];

/// A custom provider as the form collects it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomProvider {
    pub name: String,
    pub base_url: String,
    /// One of [`API_TYPES`].
    pub api: String,
    pub models: Vec<String>,
    /// Environment variable that holds the key (`MY_KEY` or `$MY_KEY`).
    /// `None` writes `auth: none`: a keyless endpoint.
    pub key_env: Option<String>,
}

/// Keys of a provider block this module writes; every other key is kept.
const OWNED: &[&str] = &["baseUrl", "api", "apiKey", "auth", "models"];

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

/// `$NAME` or `NAME` as the environment variable name; `None` when it is not
/// the shape of one (upper case letters, digits and underscores, not
/// starting with a digit) and so could be a key itself.
pub fn env_reference(text: &str) -> Option<&str> {
    let name = text.trim().strip_prefix('$').unwrap_or(text.trim());
    let mut chars = name.chars();
    let first = chars.next()?;
    let ok = (first.is_ascii_uppercase() || first == '_')
        && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    (ok && name.len() <= 64).then_some(name)
}

/// Variables the system's loader, shells and common runtimes read. A
/// provider key under one of these names would be taken for a path, a
/// script or an option.
const RUNTIME_VARIABLES: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "PWD",
    "OLDPWD",
    "TMPDIR",
    "TMP",
    "TEMP",
    "LANG",
    "LANGUAGE",
    "TERM",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "IFS",
    "ENV",
    "CDPATH",
    "EDITOR",
    "VISUAL",
    "PAGER",
    "BROWSER",
    "PYTHONPATH",
    "PYTHONSTARTUP",
    "PYTHONHOME",
    "PERL5LIB",
    "PERL5OPT",
    "RUBYOPT",
    "RUBYLIB",
    "JAVA_TOOL_OPTIONS",
    "CLASSPATH",
    "SSH_AUTH_SOCK",
    "SSH_ASKPASS",
    "SUDO_ASKPASS",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "COMSPEC",
    "PATHEXT",
    "SYSTEMROOT",
    "WINDIR",
    "APPDATA",
    "LOCALAPPDATA",
    "USERPROFILE",
];
/// The same, by prefix: the dynamic loader, shell functions and startup
/// files, the desktop's folders and locale, and the tools omp starts.
const RUNTIME_PREFIXES: &[&str] = &[
    "LD_", "DYLD_", "BASH_", "ZSH_", "XDG_", "LC_", "GIT_", "NODE_", "BUN_", "NPM_", "DENO_",
    "CARGO_", "RUSTUP_", "DOCKER_", "KUBE",
];
/// What omp reads itself: the "Environment Variables" of `omp --help`,
/// recorded from omp 19.8.9 (`real_omp.rs` checks it against the installed
/// omp). A custom provider's key under one of these names would be offered
/// to that provider or tool.
const OMP_VARIABLES: &[&str] = &[
    "FOUNDRY_BASE_URL",
    "OPENAI_API_KEY",
    "GEMINI_API_KEY",
    "COPILOT_GITHUB_TOKEN",
    "AZURE_OPENAI_API_KEY",
    "GROQ_API_KEY",
    "CEREBRAS_API_KEY",
    "XAI_API_KEY",
    "OPENROUTER_API_KEY",
    "KILO_API_KEY",
    "MISTRAL_API_KEY",
    "ZAI_API_KEY",
    "UMANS_AI_CODING_PLAN_API_KEY",
    "UMANS_WEBSEARCH_PROVIDER",
    "ABLITERATION_API_KEY",
    "KIRO_API_KEY",
    "MINIMAX_API_KEY",
    "OPENCODE_API_KEY",
    "CURSOR_ACCESS_TOKEN",
    "CLINE_API_KEY",
    "COMMAND_CODE_API_KEY",
    "CHARM_HYPER_API_KEY",
    "AI_GATEWAY_API_KEY",
    "STEPFUN_API_KEY",
    "HELMCODE_API_KEY",
    "WAFER_SERVERLESS_API_KEY",
    "YOLO_AUTO_API_KEY",
    "SINGULARITYAPI_DEV_API_KEY",
    "SINGULARITYAPI_TECH_API_KEY",
    "ARKANECLOUD_API_KEY",
    "SCW_SECRET_KEY",
    "OTARI_API_KEY",
    "OTARI_BASE_URL",
    "VERDA_INFERENCE_API_KEY",
    "SARVAM_API_KEY",
    "EXA_API_KEY",
    "BRAVE_API_KEY",
    "PERPLEXITY_API_KEY",
    "PERPLEXITY_COOKIES",
    "TAVILY_API_KEY",
    "TINYFISH_API_KEY",
    "KEENABLE_API_KEY",
    "SOFYA_API_KEY",
    "FIRECRAWL_API_KEY",
    "TYPESAFE_API_KEY",
];
/// omp's own settings and the vendor namespaces its providers read more of
/// than `omp --help` lists (`ANTHROPIC_BASE_URL`, `AWS_ACCESS_KEY_ID`,
/// `GOOGLE_CLOUD_LOCATION`).
const OMP_PREFIXES: &[&str] = &[
    "OMP_",
    "PI_",
    "ANTHROPIC_",
    "CLAUDE_CODE_",
    "AWS_",
    "GOOGLE_",
];

/// Whether `name` is a variable omp, the system or a common runtime already
/// reads. The app puts a custom provider's key into omp's environment under
/// the provider's variable, and never under one of these.
pub fn reserved_variable(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    let listed = |names: &[&str]| names.contains(&name.as_str());
    let starts = |prefixes: &[&str]| prefixes.iter().any(|prefix| name.starts_with(prefix));
    name == crate::tree::MARK_VAR
        || listed(RUNTIME_VARIABLES)
        || starts(RUNTIME_PREFIXES)
        || listed(OMP_VARIABLES)
        || starts(OMP_PREFIXES)
}

fn validate(p: &CustomProvider) -> io::Result<Option<&str>> {
    let name_ok = !p.name.is_empty()
        && p.name.len() <= 64
        && p.name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && p.name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !name_ok {
        return Err(invalid(
            "the provider name is letters, digits, '.', '_' and '-'",
        ));
    }
    let url = p.base_url.as_str();
    let authority = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .and_then(|rest| rest.split('/').next())
        .filter(|a| !a.is_empty());
    if authority.is_none()
        || url.chars().any(|c| c.is_whitespace() || c.is_control())
        || url.contains(['?', '#'])
        || authority.is_some_and(|a| a.contains('@'))
    {
        return Err(invalid(
            "the base URL is http(s)://host/path without credentials or a query",
        ));
    }
    if !API_TYPES.contains(&p.api.as_str()) {
        return Err(invalid(format!("unknown API type {}", p.api)));
    }
    if p.models.is_empty()
        || p.models
            .iter()
            .any(|m| m.trim().is_empty() || m.len() > 200 || m.chars().any(char::is_control))
    {
        return Err(invalid("list at least one model id"));
    }
    match &p.key_env {
        None => Ok(None),
        Some(text) => env_reference(text).map(Some).ok_or_else(|| {
            invalid("the key field takes the name of an environment variable, never a key")
        }),
    }
}

/// A YAML double-quoted scalar (JSON strings are valid ones).
fn quoted(text: &str) -> String {
    Value::String(text.to_owned()).to_string()
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

fn meaningful(line: &str) -> bool {
    let t = line.trim();
    !t.is_empty() && !t.starts_with('#')
}

/// The key of a `key:` mapping line (quoted or plain), and what follows the
/// colon with any comment removed.
fn key_line(line: &str) -> Option<(String, String)> {
    let t = line.trim_start();
    if t.starts_with('-') || t.starts_with('#') || t.is_empty() {
        return None;
    }
    let (key, rest) = if let Some(quote) = t.chars().next().filter(|c| matches!(c, '"' | '\'')) {
        let close = t[1..].find(quote)? + 1;
        (t[1..close].to_owned(), t[close + 1..].trim_start())
    } else {
        let at = t
            .char_indices()
            .find(|&(i, c)| c == ':' && t[i + 1..].starts_with([' ', '\t']) || t[i..] == *":")
            .map(|(i, _)| i)?;
        (t[..at].trim_end().to_owned(), &t[at..])
    };
    let rest = rest.strip_prefix(':')?;
    let value = match rest.find(" #") {
        Some(at) => &rest[..at],
        None => rest,
    };
    Some((key, value.trim().to_owned()))
}

/// The mapping entries of `lines[lo..hi]` written at exactly `indent`:
/// `(key, start, end)`, an entry running to the next one.
fn entries(lines: &[String], lo: usize, hi: usize, indent: usize) -> Vec<(String, usize, usize)> {
    let starts: Vec<(String, usize)> = (lo..hi)
        .filter(|&i| meaningful(&lines[i]) && indent_of(&lines[i]) == indent)
        .filter_map(|i| key_line(&lines[i]).map(|(k, _)| (k, i)))
        .collect();
    starts
        .iter()
        .enumerate()
        .map(|(n, (key, start))| {
            let end = starts.get(n + 1).map_or(hi, |next| next.1);
            (key.clone(), *start, end)
        })
        .collect()
}

/// Indent of the first meaningful line of `lines[lo..hi]`.
fn body_indent(lines: &[String], lo: usize, hi: usize) -> Option<usize> {
    (lo..hi)
        .find(|&i| meaningful(&lines[i]))
        .map(|i| indent_of(&lines[i]))
}

/// Past the last meaningful line of `lo..hi`, so a block lands before the
/// blank lines and comments that trail its parent.
fn trimmed_end(lines: &[String], lo: usize, hi: usize) -> usize {
    (lo..hi)
        .rev()
        .find(|&i| meaningful(&lines[i]))
        .map_or(lo, |i| i + 1)
}

fn owned_lines(p: &CustomProvider, env: Option<&str>, pad: &str, step: &str) -> Vec<String> {
    let mut out = vec![
        format!("{pad}baseUrl: {}", quoted(&p.base_url)),
        format!("{pad}api: {}", quoted(&p.api)),
    ];
    match env {
        Some(name) => out.push(format!("{pad}apiKey: {name}")),
        None => out.push(format!("{pad}auth: none")),
    }
    out.push(format!("{pad}models:"));
    out.extend(
        p.models
            .iter()
            .map(|m| format!("{pad}{step}- id: {}", quoted(m.trim()))),
    );
    out
}

fn inline_value(key: &str, value: &str) -> io::Result<()> {
    match value {
        "" => Ok(()),
        "{}" => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("models.yml holds `{key}` inline; edit it by hand or rewrite it as a block"),
        )),
    }
}

/// `text` with `p` merged into `providers`, everything else untouched.
fn merge(text: &str, p: &CustomProvider, env: Option<&str>) -> io::Result<String> {
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let top = entries(&lines, 0, lines.len(), 0);
    let Some((_, pstart, pend)) = top.iter().find(|(k, ..)| k == "providers").cloned() else {
        if lines.last().is_some_and(|l| meaningful(l)) {
            lines.push(String::new());
        }
        lines.push("providers:".to_owned());
        lines.push(format!("  {}:", p.name));
        lines.extend(owned_lines(p, env, "    ", "  "));
        return Ok(join(lines));
    };
    let (_, value) = key_line(&lines[pstart]).expect("an entry starts at a key line");
    inline_value("providers", &value)?;
    if !value.is_empty() {
        lines[pstart] = "providers:".to_owned();
    }
    let child = body_indent(&lines, pstart + 1, pend).unwrap_or(2);
    let providers = entries(&lines, pstart + 1, pend, child);
    let Some((_, start, end)) = providers.into_iter().find(|(k, ..)| *k == p.name) else {
        let at = trimmed_end(&lines, pstart + 1, pend).max(pstart + 1);
        let mut block = vec![format!("{}{}:", " ".repeat(child), p.name)];
        block.extend(owned_lines(p, env, &" ".repeat(child + 2), "  "));
        lines.splice(at..at, block);
        return Ok(join(lines));
    };
    let (_, value) = key_line(&lines[start]).expect("an entry starts at a key line");
    inline_value(&p.name, &value)?;
    let inner = body_indent(&lines, start + 1, end).unwrap_or(child + 2);
    let step = inner.saturating_sub(child).max(1);
    let kept: Vec<String> = entries(&lines, start + 1, end, inner)
        .into_iter()
        .filter(|(k, ..)| !OWNED.contains(&k.as_str()))
        .flat_map(|(_, s, e)| lines[s..e].to_vec())
        .collect();
    // The header line stays as written, trailing comment included.
    let mut block = vec![if value.is_empty() {
        lines[start].clone()
    } else {
        format!("{}{}:", " ".repeat(child), p.name)
    }];
    block.extend(kept);
    block.extend(owned_lines(p, env, &" ".repeat(inner), &" ".repeat(step)));
    lines.splice(start..end, block);
    Ok(join(lines))
}

fn join(lines: Vec<String>) -> String {
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

/// `models.yml` of the profile (`models.yaml` when only that exists).
pub fn models_path(profile: &ProfileDir) -> PathBuf {
    let dir = profile.agent_dir();
    let yml = dir.join("models.yml");
    let yaml = dir.join("models.yaml");
    if !yml.exists() && yaml.exists() {
        yaml
    } else {
        yml
    }
}

/// Merges `p` into the profile's `models.yml`, keeping every other provider,
/// unknown key and comment. The file is written to a temp file (0600) and
/// renamed over the old one.
pub fn write_custom_provider(profile: &ProfileDir, p: &CustomProvider) -> io::Result<()> {
    write_provider_then(profile, p, || Ok(()))
}

/// Store a custom key before publishing its variable reference. A failed
/// store leaves the previous models file unchanged. `store` is the only
/// recipient of the secret; the models writer receives only the reference.
pub fn write_custom_provider_with_key(
    profile: &ProfileDir,
    p: &CustomProvider,
    key: &str,
    store: impl FnOnce(&str) -> io::Result<()>,
) -> io::Result<()> {
    let Some(name) = p
        .key_env
        .as_deref()
        .and_then(env_reference)
        .filter(|name| *name != key && inheritable_variable(name))
    else {
        return Err(invalid(
            "choose an environment variable name that omp can inherit",
        ));
    };
    if reserved_variable(name) {
        return Err(invalid(format!(
            "omp or the system already reads {name}: choose another variable name for this key"
        )));
    }
    if key.is_empty() || key.contains('\0') {
        return Err(invalid("the provider key is not a valid environment value"));
    }
    write_provider_then(profile, p, || store(key))
}

fn write_provider_then(
    profile: &ProfileDir,
    p: &CustomProvider,
    before_publish: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let env = validate(p)?;
    profile.ensure()?;
    let path = models_path(profile);
    let old = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let new = merge(&old, p, env)?;
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let result = opts
        .open(&tmp)
        .and_then(|mut f| f.write_all(new.as_bytes()).and_then(|()| f.sync_all()))
        .and_then(|()| before_publish())
        .and_then(|()| std::fs::rename(&tmp, &path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[derive(Deserialize)]
struct ProviderRefs {
    #[serde(default)]
    providers: std::collections::BTreeMap<String, ProviderRef>,
}

#[derive(Deserialize)]
struct ProviderRef {
    #[serde(rename = "apiKey")]
    api_key: Option<String>,
    auth: Option<String>,
}

/// Build one omp process environment, resolving the profile's custom
/// provider references only when the caller has not set them. Do not copy
/// credentials into the parent process (or into the filter's input).
/// The reader runs synchronously; use the blocking pool for an OS keyring.
pub fn child_env_with_provider_keys(
    profile: &ProfileDir,
    parent: impl Iterator<Item = (OsString, OsString)>,
    load_key: impl FnMut(&str) -> Option<String>,
) -> Vec<(OsString, OsString)> {
    let mut env = profile.child_env(parent);
    let mut keys = Vec::new();
    add_provider_keys(
        profile,
        |name| env.iter().any(|(key, _)| same_env_name(key, name)),
        &mut keys,
        load_key,
    );
    env.extend(keys);
    env
}

/// Profile-scoped keyring access, called from the blocking pool.
pub type ProviderKeyLookup = fn(&ProfileDir, &str) -> Option<String>;

/// Longest a start waits for the key store. A locked OS keyring answers
/// only once the user unlocks it; a session must not wait that long for a
/// provider it may never use.
pub const KEY_LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);

/// Resolve keys for an already filtered child environment without blocking
/// the caller while the OS keyring is locked: after [`KEY_LOOKUP_TIMEOUT`]
/// the environment comes back without them, and the next start asks again.
pub async fn inject_provider_keys(
    profile: ProfileDir,
    mut env: Vec<(OsString, OsString)>,
    lookup: ProviderKeyLookup,
) -> Vec<(OsString, OsString)> {
    // The lookup may outlive this call, so it gets the names only.
    let set: Vec<OsString> = env.iter().map(|(name, _)| name.clone()).collect();
    let keys = tokio::task::spawn_blocking(move || {
        let mut keys = Vec::new();
        add_provider_keys(
            &profile,
            |name| set.iter().any(|key| same_env_name(key, name)),
            &mut keys,
            |provider| lookup(&profile, provider),
        );
        keys
    });
    if let Ok(Ok(keys)) = tokio::time::timeout(KEY_LOOKUP_TIMEOUT, keys).await {
        env.extend(keys);
    }
    env
}

/// Appends to `keys` the variable and key of each custom provider whose
/// variable is not `set` already.
fn add_provider_keys(
    profile: &ProfileDir,
    set: impl Fn(&str) -> bool,
    keys: &mut Vec<(OsString, OsString)>,
    mut load_key: impl FnMut(&str) -> Option<String>,
) {
    let Ok(text) = std::fs::read_to_string(models_path(profile)) else {
        return;
    };
    let Ok(config) = serde_saphyr::from_str::<ProviderRefs>(&text) else {
        return;
    };
    for (provider, entry) in config.providers {
        if entry.auth.as_deref() == Some("none") {
            continue;
        }
        let Some(name) = entry
            .api_key
            .as_deref()
            .and_then(env_reference)
            .filter(|name| inheritable_variable(name) && !reserved_variable(name))
        else {
            continue;
        };
        if set(name) || keys.iter().any(|(key, _)| same_env_name(key, name)) {
            continue;
        }
        if let Some(key) = load_key(&provider).filter(|key| !key.is_empty() && !key.contains('\0'))
        {
            keys.push((name.into(), key.into()));
        }
    }
}

fn same_env_name(left: &OsStr, right: &str) -> bool {
    if cfg!(windows) {
        left.to_str()
            .is_some_and(|left| left.eq_ignore_ascii_case(right))
    } else {
        left == right
    }
}
