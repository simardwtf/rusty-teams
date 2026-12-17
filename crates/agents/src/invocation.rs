use std::path::{Path, PathBuf};

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use crate::action::{ANSWER_WORKING_DIR, AgentAction, BUILD_WORKING_DIR, is_omp};
use crate::profile::{AgentProfile, Environment};
use crate::template::{UnknownPlaceholder, Values, placeholders_in, render, split_command};

const WSL_PROGRAM: &str = "wsl.exe";
const APP_STOP_SCRIPT: &str = r#"for p in $(pgrep -f -- "$1"); do c=$(tr '\0' ' ' </proc/$p/cmdline 2>/dev/null) || continue; case "$c" in *app-stop-marker*) continue;; esac; case "$c" in *" -p "*|*" --print "*) ;; *) continue;; esac; case "$c" in *--output-format*) ;; *) continue;; esac; case "$c" in *"--session-id $1 "*) kill -9 "$p";; *"--resume $1 "*) case "$c" in *--fork-session*) ;; *) kill -9 "$p";; esac;; esac; done"#;
const SESSION_FLAG: &str = "--session-id {session_id}";
const RESUME_FLAG: &str = "--resume {session_id}";
const WSL_SCRIPT: &str = r#"case "$1" in "~"|"~/"*) dir="$HOME${1#\~}";; *) dir="$1";; esac; case "$dir" in */.rusty-teams/answer|*/.rusty-teams/build|*/.rusty-teams/build/*) mkdir -p "$dir" || exit;; esac; cd "$dir" && shift && exec "$@""#;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invocation {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub stdin: Option<String>,
    /// Overrides for this child only. Credentials must never go in `args`.
    pub env: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpEndpoint {
    pub url: String,
    pub token: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunPlan {
    pub run: Invocation,
    pub stop: Option<Invocation>,
    pub cleanup: Vec<PathBuf>,
    /// Written by `run` just before the process starts and removed when the last run using it ends.
    /// Building a plan (for a kill, say) never touches the disk.
    pub omp_config: Option<OmpProjectConfig>,
}

/// The `<cwd>/.omp/mcp.json` an omp run needs to reach the Teams MCP server. It holds the bearer token.
#[derive(Clone, PartialEq, Eq)]
pub struct OmpProjectConfig {
    path: PathBuf,
    content: String,
}

impl OmpProjectConfig {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl std::fmt::Debug for OmpProjectConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OmpProjectConfig")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvocationError {
    #[error("the command is empty")]
    EmptyCommand,
    #[error(transparent)]
    UnknownPlaceholder(#[from] UnknownPlaceholder),
    #[error("cannot write the MCP config: {0}")]
    McpConfig(String),
    #[error("the agent command has no \"{SESSION_FLAG}\" to resume with")]
    CannotResume,
    #[error("the session id is not valid")]
    InvalidSessionId,
}

fn expand_home(path: &str) -> String {
    let remainder = match path.strip_prefix('~') {
        Some(remainder) if remainder.is_empty() || remainder.starts_with(['/', '\\']) => remainder,
        _ => return path.to_string(),
    };
    match std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        Ok(home) => format!("{home}{remainder}"),
        Err(_) => path.to_string(),
    }
}

fn mcp_config_json(endpoint: &McpEndpoint) -> String {
    serde_json::json!({
        "mcpServers": {
            "teams": {
                "type": "http",
                "url": endpoint.url,
                "headers": {"Authorization": format!("Bearer {}", endpoint.token)},
            }
        }
    })
    .to_string()
}

fn wsl_unc_rest(path: &str) -> Option<&str> {
    path.strip_prefix(r"\\wsl.localhost\")
        .or_else(|| path.strip_prefix(r"\\wsl$\"))
}

pub fn wsl_unc_distro(path: &str) -> Option<&str> {
    wsl_unc_rest(path).map(|rest| rest.split('\\').next().unwrap_or(rest))
}

pub fn linux_path(path: &str) -> String {
    match wsl_unc_rest(path) {
        Some(rest) => match rest.split_once('\\') {
            Some((_, relative)) => format!("/{}", relative.replace('\\', "/")),
            None => "/".to_owned(),
        },
        None => wsl_path(path),
    }
}

pub fn wsl_path(path: &str) -> String {
    let mut characters = path.chars();
    match (characters.next(), characters.next(), characters.next()) {
        (Some(drive), Some(':'), Some('/' | '\\')) if drive.is_ascii_alphabetic() => format!(
            "/mnt/{}/{}",
            drive.to_ascii_lowercase(),
            path[3..].replace('\\', "/")
        ),
        _ => path.to_string(),
    }
}

fn write_mcp_config(
    directory: &Path,
    session_id: &str,
    endpoint: &McpEndpoint,
) -> Result<PathBuf, InvocationError> {
    let to_error = |error: std::io::Error| InvocationError::McpConfig(error.to_string());
    std::fs::create_dir_all(directory).map_err(to_error)?;
    let path = directory.join(format!("mcp-{session_id}.json"));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&path).map_err(to_error)?;
    #[cfg(unix)]
    file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))
        .map_err(to_error)?;
    std::io::Write::write_all(&mut file, mcp_config_json(endpoint).as_bytes()).map_err(to_error)?;
    Ok(path)
}

/// Live runs per project config file. Runs in one scratch folder share `.omp/mcp.json`; the lock
/// is held across writing and removing it, so a run's release can never delete a newer run's file.
fn project_configs() -> &'static Mutex<HashMap<PathBuf, usize>> {
    static CONFIGS: OnceLock<Mutex<HashMap<PathBuf, usize>>> = OnceLock::new();
    CONFIGS.get_or_init(Mutex::default)
}

/// Keeps an omp project config on disk; the last guard of a file removes it on drop.
#[derive(Debug)]
pub struct OmpConfigGuard {
    path: PathBuf,
}

impl Drop for OmpConfigGuard {
    fn drop(&mut self) {
        release_project_config(
            &self.path,
            &mut project_configs().lock().unwrap_or_else(|e| e.into_inner()),
        );
    }
}

fn release_project_config(path: &Path, configs: &mut HashMap<PathBuf, usize>) {
    let Some(count) = configs.get_mut(path) else {
        return;
    };
    *count -= 1;
    if *count == 0 {
        configs.remove(path);
        let _ = std::fs::remove_file(path);
    }
}

fn config_error(error: impl std::fmt::Display) -> InvocationError {
    InvocationError::McpConfig(error.to_string())
}

/// Writes the config (replacing any stale one) and returns the guard that removes it.
/// Refuses a symlinked `.omp`; a symlinked or stale `mcp.json` is removed, never written through.
pub fn write_omp_project_config(
    config: &OmpProjectConfig,
) -> Result<OmpConfigGuard, InvocationError> {
    let mut configs = project_configs().lock().unwrap_or_else(|e| e.into_inner());
    write_config_file(config)?;
    *configs.entry(config.path.clone()).or_insert(0) += 1;
    Ok(OmpConfigGuard {
        path: config.path.clone(),
    })
}

fn write_config_file(config: &OmpProjectConfig) -> Result<(), InvocationError> {
    let directory = config
        .path
        .parent()
        .ok_or_else(|| config_error("no folder for the omp config"))?;
    match std::fs::symlink_metadata(directory) {
        Ok(meta) if meta.is_dir() => {
            #[cfg(unix)]
            std::fs::set_permissions(
                directory,
                std::os::unix::fs::PermissionsExt::from_mode(0o700),
            )
            .map_err(config_error)?;
        }
        Ok(_) => return Err(config_error("the .omp entry is not a plain folder")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            builder.create(directory).map_err(config_error)?;
        }
        Err(error) => return Err(config_error(error)),
    }
    match std::fs::symlink_metadata(&config.path) {
        Ok(meta) if meta.is_dir() => {
            return Err(config_error("the omp mcp.json entry is a folder"));
        }
        Ok(_) => std::fs::remove_file(&config.path).map_err(config_error)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(config_error(error)),
    }
    // `create_new` is O_EXCL, which never follows a symlink.
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&config.path).map_err(config_error)?;
    if let Err(error) = std::io::Write::write_all(&mut file, config.content.as_bytes()) {
        drop(file);
        let _ = std::fs::remove_file(&config.path);
        return Err(config_error(error));
    }
    Ok(())
}

/// A leftover project config from a crashed run: a file that holds only the `teams` http server we write.
fn is_our_config(content: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(content) else {
        return false;
    };
    let Some(servers) = value
        .get("mcpServers")
        .and_then(|servers| servers.as_object())
    else {
        return false;
    };
    servers.len() == 1
        && servers.get("teams").is_some_and(|teams| {
            teams.get("type").and_then(|kind| kind.as_str()) == Some("http")
                && teams
                    .pointer("/headers/Authorization")
                    .and_then(|header| header.as_str())
                    .is_some_and(|header| header.starts_with("Bearer "))
        })
}

fn remove_stale_in(scratch: &Path) {
    let directory = scratch.join(".omp");
    let path = directory.join("mcp.json");
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return;
    };
    let ours = meta.is_file()
        && std::fs::read_to_string(&path).is_ok_and(|content| is_our_config(&content));
    if ours || meta.file_type().is_symlink() {
        let _ = std::fs::remove_file(&path);
        // Only an empty `.omp` goes; a folder with other files stays.
        let _ = std::fs::remove_dir(&directory);
    }
}

/// Removes project configs left behind in the scratch folders by a crash. Call at app start.
pub fn remove_stale_omp_configs() {
    let _lock = project_configs().lock().unwrap_or_else(|e| e.into_inner());
    for scratch in [ANSWER_WORKING_DIR, BUILD_WORKING_DIR] {
        remove_stale_in(Path::new(&expand_home(scratch)));
    }
}

fn mcp_config_argument(flag: &str, path: &Path, environment: &Environment) -> String {
    let text = path.to_string_lossy();
    let text = match environment {
        Environment::Wsl { .. } if cfg!(windows) => wsl_path(&text),
        _ => text.into_owned(),
    };
    if flag.ends_with("additional-mcp-config") {
        format!("@{text}")
    } else {
        text
    }
}

fn wsl_prefix(environment: &Environment) -> Vec<String> {
    match environment {
        Environment::Wsl {
            distro: Some(distro),
        } => vec!["-d".to_string(), distro.clone()],
        _ => Vec::new(),
    }
}

fn working_directory(profile: &AgentProfile, directory: &str) -> String {
    match profile.environment {
        Environment::Host => expand_home(directory),
        Environment::Wsl { .. } => directory.to_owned(),
    }
}

/// The prompt starts with text from other people; a leading dash would make the CLI read it as an option.
fn never_an_option(prompt: &str) -> String {
    if prompt.starts_with('-') {
        format!(" {prompt}")
    } else {
        prompt.to_string()
    }
}

pub fn build_invocation(
    profile: &AgentProfile,
    action: &AgentAction,
    prompt: &str,
    session_id: &str,
    mcp: Option<&McpEndpoint>,
    mcp_config_directory: Option<&Path>,
) -> Result<RunPlan, InvocationError> {
    // Only Answer runs get the Teams MCP config: omp's Build mode can write and read anywhere, so
    // it must never find the token on disk.
    let scratch_dirs = [ANSWER_WORKING_DIR].map(expand_home);
    build_invocation_in(
        profile,
        action,
        prompt,
        session_id,
        mcp,
        mcp_config_directory,
        &scratch_dirs,
    )
}

fn build_invocation_in(
    profile: &AgentProfile,
    action: &AgentAction,
    prompt: &str,
    session_id: &str,
    mcp: Option<&McpEndpoint>,
    mcp_config_directory: Option<&Path>,
    scratch_dirs: &[String],
) -> Result<RunPlan, InvocationError> {
    if !is_plain_session_id(session_id) {
        return Err(InvocationError::InvalidSessionId);
    }
    let working_dir = working_directory(profile, &action.working_dir);
    let values = Values {
        session_id: session_id.to_string(),
        agent: profile.id.clone(),
        prompt: never_an_option(prompt),
        cwd: working_dir.clone(),
        ..Values::default()
    };
    let raw_tokens: Vec<String> = split_command(&profile.command)
        .into_iter()
        .chain(split_command(action.extra_args_for(profile)))
        .collect();
    if raw_tokens.is_empty() {
        return Err(InvocationError::EmptyCommand);
    }
    let uses_prompt_placeholder = raw_tokens
        .iter()
        .any(|token| placeholders_in(token).iter().any(|name| name == "prompt"));
    let mut tokens = raw_tokens
        .iter()
        .map(|token| render(token, &values))
        .collect::<Result<Vec<_>, _>>()?;
    let mut cleanup = Vec::new();
    let mut env = Vec::new();
    if let Some(endpoint) = mcp
        && let Some(directory) = mcp_config_directory
        && !profile.mcp_config_flag.is_empty()
    {
        tokens.push(profile.mcp_config_flag.clone());
        if profile.mcp_config_flag == "-c" {
            // Codex has no --mcp-config. Replace the installed entry without hiding other servers.
            let url = serde_json::to_string(&endpoint.url).expect("a string serializes");
            tokens.push(format!(
                "mcp_servers.teams={{url={url},bearer_token_env_var=\"RUSTY_TEAMS_MCP_TOKEN\"}}"
            ));
            env.push(("RUSTY_TEAMS_MCP_TOKEN".to_string(), endpoint.token.clone()));
        } else {
            let path = write_mcp_config(directory, session_id, endpoint)?;
            tokens.push(mcp_config_argument(
                &profile.mcp_config_flag,
                &path,
                &profile.environment,
            ));
            cleanup.push(path);
        }
    }
    let omp_config = match mcp {
        Some(endpoint)
            if mcp_config_directory.is_some()
                && is_omp(profile)
                && profile.mcp_config_flag.is_empty()
                && matches!(profile.environment, Environment::Host)
                && scratch_dirs.contains(&working_dir) =>
        {
            Some(OmpProjectConfig {
                path: Path::new(&working_dir).join(".omp").join("mcp.json"),
                content: mcp_config_json(endpoint),
            })
        }
        _ => None,
    };
    let stdin = (!uses_prompt_placeholder).then(|| prompt.to_string());

    match &profile.environment {
        Environment::Host => {
            let mut tokens = tokens.into_iter();
            let program = tokens.next().ok_or(InvocationError::EmptyCommand)?;
            Ok(RunPlan {
                run: Invocation {
                    program,
                    args: tokens.collect(),
                    cwd: Some(PathBuf::from(working_dir)),
                    stdin,
                    env,
                },
                stop: None,
                cleanup,
                omp_config,
            })
        }
        Environment::Wsl { .. } => {
            let mut args = wsl_prefix(&profile.environment);
            args.extend(
                ["-e", "sh", "-lc", WSL_SCRIPT, "sh"]
                    .into_iter()
                    .map(String::from),
            );
            args.push(working_dir);
            args.extend(tokens);
            if !env.is_empty() {
                let mut wslenv = std::env::var("WSLENV").unwrap_or_default();
                if !wslenv.is_empty() {
                    wslenv.push(':');
                }
                wslenv.push_str("RUSTY_TEAMS_MCP_TOKEN/u");
                env.push(("WSLENV".to_string(), wslenv));
            }
            Ok(RunPlan {
                run: Invocation {
                    program: WSL_PROGRAM.to_string(),
                    args,
                    cwd: None,
                    stdin,
                    env,
                },
                stop: Some(app_stop_invocation(&profile.environment, session_id)),
                cleanup,
                omp_config,
            })
        }
    }
}

fn app_stop_invocation(environment: &Environment, session_id: &str) -> Invocation {
    let mut args = wsl_prefix(environment);
    args.extend(["-e", "sh", "-c", APP_STOP_SCRIPT, "sh", session_id].map(String::from));
    Invocation {
        program: WSL_PROGRAM.to_string(),
        args,
        cwd: None,
        stdin: None,
        env: Vec::new(),
    }
}

pub fn wsl_stop_invocation(environment: &Environment, session_id: &str) -> Option<Invocation> {
    (matches!(environment, Environment::Wsl { .. }) && is_plain_session_id(session_id))
        .then(|| app_stop_invocation(environment, session_id))
}

fn is_plain_session_id(session_id: &str) -> bool {
    !session_id.is_empty()
        && session_id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '-')
}

pub fn kill_process_invocation(process_id: u32, session_id: &str) -> Option<Invocation> {
    if !is_plain_session_id(session_id) {
        return None;
    }
    if cfg!(windows) {
        let script = format!(
            "$p = Get-CimInstance Win32_Process -Filter 'ProcessId={process_id}'; if ($p -and $p.CommandLine -like '*{session_id}*') {{ taskkill /PID {process_id} /T /F }}"
        );
        return Some(Invocation {
            program: "powershell".to_string(),
            args: ["-NoProfile", "-Command", &script]
                .map(String::from)
                .to_vec(),
            cwd: None,
            stdin: None,
            env: Vec::new(),
        });
    }
    Some(Invocation {
        program: "sh".to_string(),
        args: [
            "-c",
            r#"grep -qaF -- "$2" "/proc/$1/cmdline" && kill -9 "$1""#,
            "sh",
            &process_id.to_string(),
            session_id,
        ]
        .map(String::from)
        .to_vec(),
        cwd: None,
        stdin: None,
        env: Vec::new(),
    })
}

pub fn supports_resume(profile: &AgentProfile) -> bool {
    profile.is_command() && profile.command.contains(SESSION_FLAG)
}

pub fn resume_invocation(
    profile: &AgentProfile,
    action: &AgentAction,
    prompt: &str,
    session_id: &str,
    mcp: Option<&McpEndpoint>,
    mcp_config_directory: Option<&Path>,
) -> Result<RunPlan, InvocationError> {
    resume_with_flag(
        profile,
        action,
        prompt,
        session_id,
        RESUME_FLAG,
        mcp,
        mcp_config_directory,
    )
}

fn resume_with_flag(
    profile: &AgentProfile,
    action: &AgentAction,
    prompt: &str,
    session_id: &str,
    flag: &str,
    mcp: Option<&McpEndpoint>,
    mcp_config_directory: Option<&Path>,
) -> Result<RunPlan, InvocationError> {
    if !supports_resume(profile) {
        return Err(InvocationError::CannotResume);
    }
    if !is_plain_session_id(session_id) {
        return Err(InvocationError::InvalidSessionId);
    }
    let resuming_profile = AgentProfile {
        command: profile.command.replace(SESSION_FLAG, flag),
        ..profile.clone()
    };
    build_invocation(
        &resuming_profile,
        action,
        prompt,
        session_id,
        mcp,
        mcp_config_directory,
    )
}

pub fn open_session_invocation(
    profile: &AgentProfile,
    action: &AgentAction,
    session_id: &str,
) -> Result<Invocation, InvocationError> {
    // Checked for every profile, because whether the id reaches a shell depends on the command:
    // the WSL presets render it inside an `sh -lc` argument, the host ones pass it on its own.
    if !is_plain_session_id(session_id) {
        return Err(InvocationError::InvalidSessionId);
    }
    let values = Values {
        session_id: session_id.to_string(),
        agent: profile.id.clone(),
        cwd: working_directory(profile, &action.working_dir),
        ..Values::default()
    };
    let mut tokens = split_command(&profile.open_session_command)
        .iter()
        .map(|token| render(token, &values))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter();
    let program = tokens.next().ok_or(InvocationError::EmptyCommand)?;
    let args: Vec<String> = tokens.collect();
    Ok(Invocation {
        program,
        args,
        cwd: None,
        stdin: None,
        env: Vec::new(),
    })
}

pub fn version_check_invocation(profile: &AgentProfile) -> Invocation {
    let program = split_command(&profile.command)
        .into_iter()
        .next()
        .unwrap_or_default();
    match &profile.environment {
        Environment::Host => Invocation {
            program,
            args: vec!["--version".to_string()],
            cwd: None,
            stdin: None,
            env: Vec::new(),
        },
        Environment::Wsl { .. } => {
            let mut args = wsl_prefix(&profile.environment);
            args.extend(
                ["-e", "sh", "-lc", WSL_SCRIPT, "sh", "~"]
                    .into_iter()
                    .map(String::from),
            );
            args.push(program);
            args.push("--version".to_string());
            Invocation {
                program: WSL_PROGRAM.to_string(),
                args,
                cwd: None,
                stdin: None,
                env: Vec::new(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wsl_invocation_has_exact_args() {
        let mut profile = AgentProfile::claude_wsl();
        profile.environment = Environment::Wsl {
            distro: Some("Ubuntu".to_string()),
        };
        let action = AgentAction::answer_this("claude");
        let plan = build_invocation(&profile, &action, "hi there", "sid-1", None, None).unwrap();
        let expected_args: Vec<String> = [
            "-d",
            "Ubuntu",
            "-e",
            "sh",
            "-lc",
            WSL_SCRIPT,
            "sh",
            "~/.rusty-teams/answer",
            "claude",
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--session-id",
            "sid-1",
            "--allowedTools",
            "mcp__teams",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(plan.run.program, "wsl.exe");
        assert_eq!(plan.run.args, expected_args);
        assert_eq!(plan.run.cwd, None);
        assert_eq!(plan.run.stdin.as_deref(), Some("hi there"));
        let stop = plan.stop.unwrap();
        assert_eq!(stop.program, "wsl.exe");
        assert_eq!(
            stop.args,
            [
                "-d",
                "Ubuntu",
                "-e",
                "sh",
                "-c",
                APP_STOP_SCRIPT,
                "sh",
                "sid-1"
            ]
            .map(String::from)
        );
    }

    #[test]
    fn prompt_placeholder_goes_in_args_without_stdin() {
        let profile = AgentProfile::copilot_wsl();
        let action = AgentAction::answer_this("copilot");
        let plan = build_invocation(&profile, &action, "a b\nc", "sid-2", None, None).unwrap();
        assert_eq!(plan.run.stdin, None);
        assert_eq!(plan.run.args[..2], ["-e".to_string(), "sh".to_string()]);
        let prompt_position = plan.run.args.iter().position(|arg| arg == "-p").unwrap() + 1;
        assert_eq!(plan.run.args[prompt_position], "a b\nc");
    }

    #[test]
    fn copilot_runs_without_claude_only_flags() {
        for action in [
            AgentAction::answer_this("copilot"),
            AgentAction::build_this("copilot"),
        ] {
            let plan = build_invocation(
                &AgentProfile::copilot_host(),
                &action,
                "p",
                "sid",
                None,
                None,
            )
            .unwrap();
            assert!(
                plan.run
                    .args
                    .iter()
                    .any(|arg| arg.starts_with("--allow-tool="))
            );
            for claude_only in ["--allowedTools", "--permission-mode"] {
                assert!(
                    !plan.run.args.iter().any(|arg| arg == claude_only),
                    "{claude_only}"
                );
            }
        }
    }

    #[test]
    fn a_prompt_from_a_sender_never_reads_as_an_option() {
        let profile = AgentProfile::copilot_wsl();
        let action = AgentAction::answer_this("copilot");
        let prompt = "--allow-all-tools do it";
        let plan = build_invocation(&profile, &action, prompt, "sid-3", None, None).unwrap();
        let prompt_position = plan.run.args.iter().position(|arg| arg == "-p").unwrap() + 1;
        assert_eq!(plan.run.args[prompt_position], " --allow-all-tools do it");
    }

    #[test]
    fn host_invocation_expands_home() {
        let mut action = AgentAction::build_this("claude-host");
        action.working_dir = "~/work".to_string();
        let plan = build_invocation(
            &AgentProfile::claude_host(),
            &action,
            "p",
            "sid-3",
            None,
            None,
        )
        .unwrap();
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap();
        assert_eq!(plan.run.program, "claude");
        assert_eq!(plan.run.cwd, Some(PathBuf::from(format!("{home}/work"))));
        assert_eq!(plan.run.stdin.as_deref(), Some("p"));
        assert!(
            plan.run
                .args
                .ends_with(&["--permission-mode".to_string(), "acceptEdits".to_string()])
        );
        assert_eq!(plan.stop, None);
    }

    fn endpoint() -> McpEndpoint {
        McpEndpoint {
            url: "http://127.0.0.1:9/mcp".to_string(),
            token: "tok".to_string(),
        }
    }

    #[test]
    fn mcp_endpoint_writes_a_config_file_and_passes_its_path() {
        let directory = tempfile::tempdir().unwrap();
        let action = AgentAction::answer_this("claude");
        let plan = build_invocation(
            &AgentProfile::claude_host(),
            &action,
            "p",
            "sid",
            Some(&endpoint()),
            Some(directory.path()),
        )
        .unwrap();
        let flag_position = plan
            .run
            .args
            .iter()
            .position(|arg| arg == "--mcp-config")
            .unwrap();
        let expected_path = directory.path().join("mcp-sid.json");
        assert_eq!(
            plan.run.args[flag_position + 1],
            expected_path.to_string_lossy()
        );
        assert_eq!(plan.cleanup, vec![expected_path.clone()]);
        assert!(!plan.run.args.iter().any(|arg| arg.contains("tok")));
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&expected_path).unwrap()).unwrap();
        let server = &json["mcpServers"]["teams"];
        assert_eq!(server["type"], "http");
        assert_eq!(server["url"], "http://127.0.0.1:9/mcp");
        assert_eq!(server["headers"]["Authorization"], "Bearer tok");
        #[cfg(unix)]
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(
                &std::fs::metadata(&expected_path).unwrap().permissions()
            ) & 0o777,
            0o600
        );
    }

    #[test]
    fn codex_overrides_the_installed_server_url_and_credential_together() {
        let directory = tempfile::tempdir().unwrap();
        let endpoint = McpEndpoint {
            url: "http://127.0.0.1:9/mcp?x=\"quoted\"".to_string(),
            token: "tok\"\\\n".to_string(),
        };
        let plan = build_invocation(
            &AgentProfile::codex_host(),
            &AgentAction::default(),
            "p",
            "sid",
            Some(&endpoint),
            Some(directory.path()),
        )
        .unwrap();
        let flag = plan.run.args.iter().position(|arg| arg == "-c").unwrap();
        assert_eq!(
            plan.run.args[flag + 1],
            r#"mcp_servers.teams={url="http://127.0.0.1:9/mcp?x=\"quoted\"",bearer_token_env_var="RUSTY_TEAMS_MCP_TOKEN"}"#
        );
        assert!(
            !plan
                .run
                .args
                .iter()
                .any(|arg| arg.contains(&endpoint.token))
        );
        assert_eq!(
            plan.run.env,
            vec![("RUSTY_TEAMS_MCP_TOKEN".to_string(), endpoint.token)]
        );
        assert!(plan.cleanup.is_empty());
    }

    #[test]
    fn codex_credential_crosses_wsl_through_the_environment_not_the_command() {
        let directory = tempfile::tempdir().unwrap();
        let mut profile = AgentProfile::codex_host();
        profile.environment = Environment::Wsl { distro: None };
        let endpoint = McpEndpoint {
            token: "private-wsl-credential".into(),
            ..endpoint()
        };
        let plan = build_invocation(
            &profile,
            &AgentAction::default(),
            "p",
            "sid",
            Some(&endpoint),
            Some(directory.path()),
        )
        .unwrap();
        assert!(
            !plan
                .run
                .args
                .iter()
                .any(|arg| arg.contains(&endpoint.token))
        );
        assert!(
            plan.run
                .env
                .contains(&("RUSTY_TEAMS_MCP_TOKEN".into(), endpoint.token))
        );
        let (_, wslenv) = plan
            .run
            .env
            .iter()
            .find(|(key, _)| key == "WSLENV")
            .unwrap();
        assert!(
            wslenv
                .split(':')
                .any(|entry| entry == "RUSTY_TEAMS_MCP_TOKEN/u")
        );
        if let Ok(inherited) = std::env::var("WSLENV") {
            assert!(wslenv.starts_with(&inherited));
        }
    }

    #[test]
    fn mcp_flag_is_omitted_without_endpoint_or_directory() {
        let directory = tempfile::tempdir().unwrap();
        let action = AgentAction::answer_this("claude");
        let profile = AgentProfile::claude_host();
        let without_endpoint =
            build_invocation(&profile, &action, "p", "sid", None, Some(directory.path())).unwrap();
        assert!(
            !without_endpoint
                .run
                .args
                .iter()
                .any(|arg| arg == "--mcp-config")
        );
        let without_directory =
            build_invocation(&profile, &action, "p", "sid", Some(&endpoint()), None).unwrap();
        assert!(
            !without_directory
                .run
                .args
                .iter()
                .any(|arg| arg == "--mcp-config")
        );
        assert!(without_directory.cleanup.is_empty());
    }

    #[test]
    fn copilot_takes_the_config_path_with_an_at_prefix() {
        let directory = tempfile::tempdir().unwrap();
        let action = AgentAction::answer_this("copilot");
        let plan = build_invocation(
            &AgentProfile::copilot_wsl(),
            &action,
            "p",
            "sid",
            Some(&endpoint()),
            Some(directory.path()),
        )
        .unwrap();
        let flag_position = plan
            .run
            .args
            .iter()
            .position(|arg| arg == "--additional-mcp-config")
            .unwrap();
        // copilot runs under WSL on Windows hosts and gets the /mnt/... form there;
        // wsl_path leaves other platforms' paths alone.
        assert_eq!(
            plan.run.args[flag_position + 1],
            format!(
                "@{}",
                wsl_path(&directory.path().join("mcp-sid.json").to_string_lossy())
            )
        );
    }

    #[test]
    fn windows_paths_translate_to_the_wsl_mount() {
        assert_eq!(
            wsl_path(r"C:\Users\x\AppData\mcp-1.json"),
            "/mnt/c/Users/x/AppData/mcp-1.json"
        );
        assert_eq!(wsl_path("D:/data/mcp.json"), "/mnt/d/data/mcp.json");
        assert_eq!(wsl_path("/tmp/mcp.json"), "/tmp/mcp.json");
        assert_eq!(wsl_path("relative/mcp.json"), "relative/mcp.json");
    }

    #[test]
    fn agent_placeholder_renders_profile_id() {
        let mut profile = AgentProfile::claude_host();
        profile.command = "tool --agent {agent}".to_string();
        let mut action = AgentAction::build_this("x");
        action.extra_args = String::new();
        let plan = build_invocation(&profile, &action, "p", "s", None, None).unwrap();
        assert_eq!(plan.run.args, ["--agent", "claude-host"].map(String::from));
    }

    #[test]
    fn empty_command_is_an_error() {
        let mut profile = AgentProfile::claude_host();
        profile.command = String::new();
        let mut action = AgentAction::build_this("x");
        action.extra_args = String::new();
        assert_eq!(
            build_invocation(&profile, &action, "p", "s", None, None),
            Err(InvocationError::EmptyCommand)
        );
    }

    #[test]
    fn open_session_renders_cwd_and_session() {
        let mut action = AgentAction::build_this("claude");
        action.working_dir = action.working_dir_for_session("sid-4");
        let invocation =
            open_session_invocation(&AgentProfile::claude_wsl(), &action, "sid-4").unwrap();
        assert_eq!(invocation.program, "wt.exe");
        assert_eq!(
            invocation.args,
            [
                "wsl.exe",
                "--cd",
                "~/.rusty-teams/build/sid-4",
                "-e",
                "sh",
                "-lc",
                "exec claude --resume sid-4"
            ]
            .map(String::from)
        );
    }

    #[test]
    fn build_sessions_have_distinct_folders_and_resume_keeps_its_folder() {
        let profile = AgentProfile::claude_host();
        let action = AgentAction::build_this(&profile.id);
        let mut action = action;
        action.working_dir = action.working_dir_for_session("first");
        let first = build_invocation(&profile, &action, "", "first", None, None).unwrap();
        let second_action = AgentAction {
            working_dir: AgentAction::build_this(&profile.id).working_dir_for_session("second"),
            ..action.clone()
        };
        let second = build_invocation(&profile, &second_action, "", "second", None, None).unwrap();
        let resumed = resume_invocation(&profile, &action, "", "first", None, None).unwrap();
        assert_ne!(first.run.cwd, second.run.cwd);
        assert_eq!(first.run.cwd, resumed.run.cwd);
        assert!(first.run.cwd.unwrap().ends_with(".rusty-teams/build/first"));
        let legacy = AgentAction::build_this(&profile.id);
        let resumed = resume_invocation(&profile, &legacy, "", "old", None, None).unwrap();
        assert!(resumed.run.cwd.unwrap().ends_with(".rusty-teams/build"));
    }

    #[cfg(unix)]
    #[test]
    fn wsl_shell_expands_home_and_creates_the_session_folder() {
        let home = tempfile::tempdir().unwrap();
        let result = std::process::Command::new("sh")
            .env("HOME", home.path())
            .args(["-c", WSL_SCRIPT, "sh", "~/.rusty-teams/build/sid-1", "pwd"])
            .output()
            .unwrap();
        assert!(result.status.success(), "{:?}", result.stderr);
        let expected = home
            .path()
            .join(".rusty-teams/build/sid-1")
            .canonicalize()
            .unwrap();
        assert_eq!(
            PathBuf::from(String::from_utf8(result.stdout).unwrap().trim())
                .canonicalize()
                .unwrap(),
            expected
        );
    }

    #[test]
    fn open_session_rejects_a_session_id_that_is_not_plain() {
        let action = AgentAction::build_this("claude");
        assert_eq!(
            open_session_invocation(&AgentProfile::claude_wsl(), &action, "a b; rm"),
            Err(InvocationError::InvalidSessionId)
        );
        // The host command reaches no shell, but wt.exe reads `;` as the next subcommand, so the
        // check is applied there too. It runs before the empty-command check, so this holds on
        // every platform even though the host command is empty off Windows.
        assert_eq!(
            open_session_invocation(&AgentProfile::claude_host(), &action, "x;calc"),
            Err(InvocationError::InvalidSessionId)
        );
    }
    #[test]
    fn version_check_runs_the_first_token_in_the_same_environment() {
        let host = version_check_invocation(&AgentProfile::claude_host());
        assert_eq!(host.program, "claude");
        assert_eq!(host.args, ["--version"].map(String::from));
        let mut wsl_profile = AgentProfile::claude_wsl();
        wsl_profile.environment = Environment::Wsl {
            distro: Some("Ubuntu".to_string()),
        };
        let wsl = version_check_invocation(&wsl_profile);
        assert_eq!(wsl.program, "wsl.exe");
        assert_eq!(
            wsl.args,
            [
                "-d",
                "Ubuntu",
                "-e",
                "sh",
                "-lc",
                WSL_SCRIPT,
                "sh",
                "~",
                "claude",
                "--version"
            ]
            .map(String::from)
        );
    }

    fn temp_dir(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("agents-omp-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    fn omp_endpoint() -> McpEndpoint {
        McpEndpoint {
            url: "http://127.0.0.1:4010/mcp".to_string(),
            token: "tok-SECRET-123".to_string(),
        }
    }

    fn omp_plan(working_dir: &Path, scratch: &Path, config_directory: &Path) -> RunPlan {
        let action = AgentAction {
            working_dir: working_dir.to_string_lossy().into_owned(),
            ..AgentAction::answer_this("omp")
        };
        build_invocation_in(
            &AgentProfile::omp_host(),
            &action,
            "hi",
            "sid-1",
            Some(&omp_endpoint()),
            Some(config_directory),
            &[scratch.to_string_lossy().into_owned()],
        )
        .unwrap()
    }

    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn omp_plan_in_scratch_dir_carries_the_config_and_writes_nothing() {
        let scratch = temp_dir("plan");
        let configs = temp_dir("plan-cfg");
        let plan = omp_plan(&scratch, &scratch, &configs);
        let config = plan
            .omp_config
            .as_ref()
            .expect("config for the scratch dir");
        assert_eq!(config.path(), scratch.join(".omp").join("mcp.json"));
        assert!(plan.cleanup.is_empty());
        assert!(
            !scratch.join(".omp").exists(),
            "a plan must not touch the disk"
        );
        let _ = std::fs::remove_dir_all(&scratch);
        let _ = std::fs::remove_dir_all(&configs);
    }

    #[cfg(unix)]
    #[test]
    fn omp_run_in_scratch_dir_gets_project_mcp_config_0600_and_is_removed() {
        let scratch = temp_dir("scratch");
        let configs = temp_dir("scratch-cfg");
        let plan = omp_plan(&scratch, &scratch, &configs);
        let guard = write_omp_project_config(plan.omp_config.as_ref().unwrap()).unwrap();
        let path = scratch.join(".omp").join("mcp.json");
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            json["mcpServers"]["teams"],
            serde_json::json!({
                "type": "http",
                "url": "http://127.0.0.1:4010/mcp",
                "headers": {"Authorization": "Bearer tok-SECRET-123"},
            })
        );
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&scratch.join(".omp")), 0o700);
        drop(guard);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&scratch);
        let _ = std::fs::remove_dir_all(&configs);
    }

    #[test]
    fn omp_run_in_a_repo_dir_writes_nothing() {
        let scratch = temp_dir("not-repo");
        let repo = temp_dir("repo");
        let configs = temp_dir("repo-cfg");
        let plan = omp_plan(&repo, &scratch, &configs);
        assert!(plan.omp_config.is_none());
        assert!(plan.cleanup.is_empty());
        assert!(!repo.join(".omp").exists());
        assert_eq!(plan.run.program, "omp");
        for directory in [scratch, repo, configs] {
            let _ = std::fs::remove_dir_all(directory);
        }
    }

    #[test]
    fn omp_build_runs_never_get_the_teams_config() {
        let configs = temp_dir("build-cfg");
        let plan = build_invocation(
            &AgentProfile::omp_host(),
            &AgentAction::build_this("omp"),
            "hi",
            "sid-1",
            Some(&omp_endpoint()),
            Some(&configs),
        )
        .unwrap();
        assert!(plan.omp_config.is_none());
        let answer = build_invocation(
            &AgentProfile::omp_host(),
            &AgentAction::answer_this("omp"),
            "hi",
            "sid-1",
            Some(&omp_endpoint()),
            Some(&configs),
        )
        .unwrap();
        assert!(answer.omp_config.is_some());
        let _ = std::fs::remove_dir_all(&configs);
    }

    #[test]
    fn omp_token_not_in_args() {
        let scratch = temp_dir("token");
        let configs = temp_dir("token-cfg");
        let plan = omp_plan(&scratch, &scratch, &configs);
        let everything = format!("{plan:?}");
        assert!(!everything.contains("tok-SECRET-123"), "{everything}");
        assert!(!everything.contains("Bearer"));
        let _ = std::fs::remove_dir_all(&scratch);
        let _ = std::fs::remove_dir_all(&configs);
    }

    #[test]
    fn parallel_omp_runs_share_the_config_until_the_last_one_ends() {
        let scratch = temp_dir("parallel");
        let configs = temp_dir("parallel-cfg");
        let config = omp_plan(&scratch, &scratch, &configs).omp_config.unwrap();
        let path = scratch.join(".omp").join("mcp.json");
        let first = write_omp_project_config(&config).unwrap();
        let second = write_omp_project_config(&config).unwrap();
        drop(first);
        assert!(path.exists(), "the second run still needs it");
        drop(second);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&scratch);
        let _ = std::fs::remove_dir_all(&configs);
    }

    #[test]
    fn a_new_runs_file_survives_the_release_of_an_older_run() {
        let scratch = temp_dir("interleave");
        let configs = temp_dir("interleave-cfg");
        let config = omp_plan(&scratch, &scratch, &configs).omp_config.unwrap();
        let path = scratch.join(".omp").join("mcp.json");
        let older = write_omp_project_config(&config).unwrap();
        // The older run ends while a new run is writing: the release has to wait for the lock.
        let lock = project_configs().lock().unwrap();
        let releaser = std::thread::spawn(move || drop(older));
        std::thread::sleep(std::time::Duration::from_millis(50));
        let mut lock = lock;
        write_config_file(&config).unwrap();
        *lock.get_mut(&config.path).unwrap() += 1;
        drop(lock);
        releaser.join().unwrap();
        assert!(path.exists(), "the new run's file must survive");
        drop(OmpConfigGuard { path: path.clone() });
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&scratch);
        let _ = std::fs::remove_dir_all(&configs);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_at_mcp_json_is_not_followed_and_a_wide_omp_dir_is_tightened() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let scratch = temp_dir("symlink");
        let configs = temp_dir("symlink-cfg");
        let config = omp_plan(&scratch, &scratch, &configs).omp_config.unwrap();
        let directory = scratch.join(".omp");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o777)).unwrap();
        let target = scratch.join("victim.txt");
        std::fs::write(&target, "keep me").unwrap();
        symlink(&target, directory.join("mcp.json")).unwrap();
        let guard = write_omp_project_config(&config).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep me");
        let meta = std::fs::symlink_metadata(directory.join("mcp.json")).unwrap();
        assert!(meta.is_file() && !meta.file_type().is_symlink());
        assert_eq!(mode(&directory), 0o700);
        drop(guard);
        // A symlinked `.omp` is refused.
        std::fs::remove_dir_all(&directory).unwrap();
        let elsewhere = temp_dir("symlink-elsewhere");
        symlink(&elsewhere, &directory).unwrap();
        assert!(write_omp_project_config(&config).is_err());
        assert!(!elsewhere.join("mcp.json").exists());
        for dir in [scratch, configs, elsewhere] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn the_startup_sweep_removes_only_our_stale_config() {
        let scratch = temp_dir("sweep");
        let directory = scratch.join(".omp");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("mcp.json");
        std::fs::write(&path, mcp_config_json(&omp_endpoint())).unwrap();
        remove_stale_in(&scratch);
        assert!(!directory.exists(), "an empty .omp goes with it");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(&path, mcp_config_json(&omp_endpoint())).unwrap();
        std::fs::write(directory.join("other.yml"), "x").unwrap();
        remove_stale_in(&scratch);
        assert!(!path.exists());
        assert!(directory.join("other.yml").exists(), "other files stay");
        std::fs::write(
            &path,
            r#"{"mcpServers":{"mine":{"type":"stdio","command":"x"}}}"#,
        )
        .unwrap();
        remove_stale_in(&scratch);
        assert!(path.exists(), "a user's own config is not ours");
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn claude_and_copilot_invocations_unchanged() {
        let configs = temp_dir("others-cfg");
        let scratch = temp_dir("others");
        for profile in [AgentProfile::claude_host(), AgentProfile::copilot_host()] {
            let action = AgentAction {
                working_dir: scratch.to_string_lossy().into_owned(),
                ..AgentAction::answer_this("x")
            };
            let plan = build_invocation_in(
                &profile,
                &action,
                "hi",
                "sid-1",
                Some(&omp_endpoint()),
                Some(&configs),
                &[scratch.to_string_lossy().into_owned()],
            )
            .unwrap();
            assert_eq!(plan.cleanup, [configs.join("mcp-sid-1.json")]);
            assert!(plan.omp_config.is_none());
            assert!(!scratch.join(".omp").exists());
        }
        let _ = std::fs::remove_dir_all(&scratch);
        let _ = std::fs::remove_dir_all(&configs);
    }

    #[test]
    fn omp_runs_with_the_non_yolo_mode_last_and_resumes_by_session() {
        let profile = AgentProfile::omp_host();
        let action = AgentAction::answer_this("omp");
        let run = build_invocation(&profile, &action, "hi", "sid-1", None, None)
            .unwrap()
            .run;
        assert_eq!(run.program, "omp");
        assert_eq!(
            run.args,
            [
                "-p",
                "--mode",
                "json",
                "--approval-mode",
                "always-ask",
                "--session-id",
                "sid-1",
                "hi",
                "--approval-mode",
                "write",
                "--tools",
                "",
                "--only-mcp",
                "teams",
            ]
            .map(String::from)
        );
        assert_eq!(run.stdin, None);
        let resumed = resume_invocation(&profile, &action, "again", "sid-1", None, None)
            .unwrap()
            .run;
        assert!(
            resumed
                .args
                .windows(2)
                .any(|pair| pair == ["--resume", "sid-1"])
        );
        assert!(
            !resumed
                .args
                .iter()
                .any(|arg| arg == "--session-id" || arg == "yolo")
        );
    }

    #[test]
    fn resume_swaps_the_session_flag_and_keeps_the_extra_args() {
        let mut profile = AgentProfile::claude_wsl();
        profile.environment = Environment::Wsl {
            distro: Some("Ubuntu".to_string()),
        };
        let action = AgentAction::answer_this("claude");
        let plan = resume_invocation(&profile, &action, "go on", "sid-9", None, None).unwrap();
        let expected_args: Vec<String> = [
            "-d",
            "Ubuntu",
            "-e",
            "sh",
            "-lc",
            WSL_SCRIPT,
            "sh",
            "~/.rusty-teams/answer",
            "claude",
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--resume",
            "sid-9",
            "--allowedTools",
            "mcp__teams",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(plan.run.args, expected_args);
        assert_eq!(plan.run.stdin.as_deref(), Some("go on"));
        assert_eq!(
            plan.stop.unwrap().args,
            [
                "-d",
                "Ubuntu",
                "-e",
                "sh",
                "-c",
                APP_STOP_SCRIPT,
                "sh",
                "sid-9"
            ]
            .map(String::from)
        );
    }

    #[test]
    fn resume_on_the_host_keeps_the_permission_mode() {
        let action = AgentAction::build_this("claude-host");
        let plan = resume_invocation(
            &AgentProfile::claude_host(),
            &action,
            "go on",
            "sid-8",
            None,
            None,
        )
        .unwrap();
        assert_eq!(plan.run.program, "claude");
        assert!(!plan.run.args.contains(&"--session-id".to_string()));
        assert!(
            plan.run
                .args
                .windows(2)
                .any(|pair| pair == ["--resume", "sid-8"])
        );
        assert!(
            plan.run
                .args
                .ends_with(&["--permission-mode".to_string(), "acceptEdits".to_string()])
        );
        assert_eq!(plan.stop, None);
    }

    #[test]
    fn resume_rejects_a_session_id_that_is_not_plain() {
        let action = AgentAction::answer_this("claude");
        assert!(matches!(
            resume_invocation(
                &AgentProfile::claude_wsl(),
                &action,
                "x",
                "a b; rm",
                None,
                None
            ),
            Err(InvocationError::InvalidSessionId)
        ));
    }

    #[test]
    fn linux_path_maps_drives_and_wsl_unc_paths() {
        assert_eq!(linux_path(r"C:\Users\dd\repo"), "/mnt/c/Users/dd/repo");
        assert_eq!(
            linux_path(r"\\wsl.localhost\Ubuntu\home\daniel\repo"),
            "/home/daniel/repo"
        );
        assert_eq!(linux_path(r"\\wsl$\Ubuntu\home"), "/home");
        assert_eq!(linux_path(r"\\wsl.localhost\Ubuntu"), "/");
        assert_eq!(
            wsl_unc_distro(r"\\wsl.localhost\Ubuntu\home"),
            Some("Ubuntu")
        );
        assert_eq!(wsl_unc_distro(r"\\wsl$\Debian"), Some("Debian"));
        assert_eq!(wsl_unc_distro(r"C:\Users"), None);
        assert_eq!(linux_path("/home/daniel"), "/home/daniel");
    }

    #[test]
    fn copilot_resumes_with_the_prompt_in_its_args() {
        let action = AgentAction::answer_this("copilot");
        let plan = resume_invocation(
            &AgentProfile::copilot_wsl(),
            &action,
            "go on",
            "sid-7",
            None,
            None,
        )
        .unwrap();
        assert_eq!(plan.run.stdin, None);
        assert!(
            plan.run
                .args
                .windows(2)
                .any(|pair| pair == ["--resume", "sid-7"])
        );
        assert!(plan.run.args.contains(&"go on".to_string()));
    }

    #[test]
    fn kill_refuses_a_session_id_that_is_not_plain() {
        assert_eq!(kill_process_invocation(1, ""), None);
        assert_eq!(kill_process_invocation(1, "a'; rm -rf /; '"), None);
        assert_eq!(kill_process_invocation(1, "a b"), None);
    }

    #[cfg(windows)]
    #[test]
    fn kill_checks_the_command_line_before_taskkill() {
        let invocation = kill_process_invocation(4242, "abc-123").unwrap();
        assert_eq!(invocation.program, "powershell");
        assert_eq!(
            invocation.args[..2],
            ["-NoProfile", "-Command"].map(String::from)
        );
        let script = &invocation.args[2];
        assert!(script.contains("ProcessId=4242"));
        assert!(script.contains("-like '*abc-123*'"));
        assert!(script.contains("taskkill /PID 4242 /T /F"));
    }

    #[cfg(unix)]
    mod unix_kill {
        use super::super::*;

        // `; true` keeps the shell alive. Bash, unlike dash, execs a lone simple command
        // in place, so `/proc/<pid>/cmdline` would read `sleep 30` and lose the arguments
        // the stop scripts match on. The `sleep` outlives a killed shell, so it must not
        // hold the test's output open.
        const SLEEPER: &str = "sleep 30 </dev/null >/dev/null 2>&1; true";

        fn spawn_agent_like(arguments: &[&str]) -> std::process::Child {
            std::process::Command::new("sh")
                .args(["-c", SLEEPER, "claude"])
                .args(arguments)
                .spawn()
                .unwrap()
        }

        fn run_app_stop(session_id: &str) {
            std::process::Command::new("sh")
                .args(["-c", APP_STOP_SCRIPT, "sh", session_id])
                .status()
                .unwrap();
        }

        fn is_running(child: &mut std::process::Child) -> bool {
            child.try_wait().unwrap().is_none()
        }

        #[cfg_attr(target_os = "macos", ignore = "the stop script reads /proc cmdline")]
        #[test]
        fn the_app_stop_matches_by_the_role_of_the_session_id() {
            let session = uuid::Uuid::new_v4().to_string();
            let fork_id = uuid::Uuid::new_v4().to_string();
            let mut headless = spawn_agent_like(&[
                "--print",
                "--resume",
                &session,
                "--output-format",
                "stream-json",
            ]);
            let mut fork = spawn_agent_like(&[
                "-p",
                "--output-format",
                "stream-json",
                "--resume",
                &session,
                "--fork-session",
                "--session-id",
                &fork_id,
            ]);
            let mut terminal = spawn_agent_like(&["--resume", &session]);
            std::thread::sleep(std::time::Duration::from_millis(200));
            run_app_stop(&session);
            assert!(headless.wait().is_ok_and(|status| !status.success()));
            assert!(is_running(&mut fork));
            assert!(is_running(&mut terminal));
            run_app_stop(&fork_id);
            assert!(fork.wait().is_ok_and(|status| !status.success()));
            assert!(is_running(&mut terminal));
            terminal.kill().unwrap();
            terminal.wait().unwrap();
        }

        #[test]
        fn a_running_stop_script_is_never_killed_by_another() {
            let session = uuid::Uuid::new_v4().to_string();
            let mut lookalike = std::process::Command::new("sh")
                .args([
                    "-c",
                    // Only the marker: the whole script also holds `--fork-session`,
                    // which skips the kill on its own.
                    &format!("{SLEEPER} # app-stop-marker"),
                    "sh",
                    "-p",
                    "--output-format",
                    "--resume",
                    &session,
                ])
                .spawn()
                .unwrap();
            std::thread::sleep(std::time::Duration::from_millis(200));
            run_app_stop(&session);
            assert!(is_running(&mut lookalike));
            lookalike.kill().unwrap();
            lookalike.wait().unwrap();
        }

        fn spawn_sleeper(label: &str) -> std::process::Child {
            std::process::Command::new("sh")
                .args(["-c", SLEEPER, label])
                .spawn()
                .unwrap()
        }

        fn run_kill(process_id: u32, session_id: &str) {
            let invocation = kill_process_invocation(process_id, session_id).unwrap();
            std::process::Command::new(invocation.program)
                .args(invocation.args)
                .status()
                .unwrap();
        }

        #[cfg_attr(target_os = "macos", ignore = "the stop script reads /proc cmdline")]
        #[test]
        fn kills_a_process_whose_command_line_has_the_session_id() {
            let mut child = spawn_sleeper("fake-session-1");
            run_kill(child.id(), "fake-session-1");
            let status = child.wait().unwrap();
            assert!(!status.success());
        }

        #[test]
        fn leaves_a_process_without_the_session_id_alone() {
            let mut child = spawn_sleeper("other-session");
            run_kill(child.id(), "fake-session-2");
            assert!(child.try_wait().unwrap().is_none());
            child.kill().unwrap();
            child.wait().unwrap();
        }
    }

    #[test]
    fn a_command_without_the_session_flag_cannot_resume() {
        let mut profile = AgentProfile::claude_host();
        profile.command = "tool -p".to_string();
        let action = AgentAction::build_this("claude-host");
        assert!(!supports_resume(&profile));
        assert_eq!(
            resume_invocation(&profile, &action, "go on", "sid", None, None),
            Err(InvocationError::CannotResume)
        );
    }
}
