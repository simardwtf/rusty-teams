//! The Teams MCP bridge. The fake `omp` is a shell stub that keeps
//! `tools.approvalMode` in a file (`mode`) and `tools.restrictedFolders` in
//! another (`folders`), answers `config get/set/list` the way omp
//! 19.7.1 does, and records every call's argv and environment. The
//! `real_bridge_*` tests run only when `OMP_BIN` names a binary, always under
//! a throwaway HOME and profile.

#[path = "support/stub_mcp.rs"]
mod stub_mcp;
#[path = "support/stub_provider.rs"]
mod stub_provider;

use omp::{
    Bridge, BridgeError, ConfigStore, McpEndpoint, OmpBinary, ProfileDir, Restored,
    SAFE_APPROVAL_MODE, Version,
};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

const KEY: &str = "tools.approvalMode";
const TOKEN: &str = "tok-0123456789abcdef-UNIQUE";
const URL: &str = "http://127.0.0.1:40615/mcp";

fn version() -> Version {
    Version {
        major: 19,
        minor: 7,
        patch: 1,
    }
}

fn endpoint(token: &str) -> McpEndpoint {
    McpEndpoint::new(URL, token.to_owned())
}

/// A profile plus a stub `omp` whose approval mode lives in `<dir>/mode`.
struct Stub {
    dir: tempfile::TempDir,
    profile: ProfileDir,
    bin: PathBuf,
}

impl Stub {
    fn new(mode: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let profile = ProfileDir::new(dir.path().join("profile"));
        profile.ensure().unwrap();
        std::fs::write(dir.path().join("mode"), mode).unwrap();
        let bin = dir.path().join("omp");
        // `config get --json -- <key>`, `config set --json -- <key> <value>`,
        // `config list --json`. `fail_set` makes `set` fail; `overlay` makes
        // it report an overriding layer for the mode, `overlay_folders` for
        // the folders.
        let script = format!(
            "#!/bin/sh\n\
             [ \"$1\" = __probe ] && exit 0\n\
             D='{d}'\n\
             printf '%s\\0' \"$@\" >> \"$D/argv\"\n\
             printf '\\n--call--\\n' >> \"$D/argv\"\n\
             env >> \"$D/env\"\n\
             printf '\\n--call--\\n' >> \"$D/env\"\n\
             case \"$2\" in\n\
             get) if [ \"$5\" = tools.restrictedFolders ]; then\n\
                    printf '{{\"key\":\"%s\",\"value\":%s,\"type\":\"array\",\"description\":\"\"}}' \"$5\" \"$(cat \"$D/folders\" 2>/dev/null || echo '[]')\"\n\
                  elif [ \"$5\" = tools.approval ]; then\n\
                    printf '{{\"key\":\"%s\",\"value\":%s,\"type\":\"record\",\"description\":\"\"}}' \"$5\" \"$(cat \"$D/tools_approval\" 2>/dev/null || echo '{{}}')\"\n\
                  elif [ \"$5\" = bash.patterns ]; then\n\
                    printf '{{\"key\":\"%s\",\"value\":%s,\"type\":\"array\",\"description\":\"\"}}' \"$5\" \"$(cat \"$D/bash_patterns\" 2>/dev/null || echo '[]')\"\n\
                  else printf '{{\"key\":\"%s\",\"value\":\"%s\",\"type\":\"enum\",\"description\":\"\"}}' \"$5\" \"$(cat \"$D/mode\")\"; fi ;;\n\
             set) if [ -f \"$D/fail_set\" ]; then echo 'Error: cannot write config.yml' >&2; exit 1; fi\n\
                  if [ \"$5\" = tools.restrictedFolders ]; then\n\
                    printf '%s' \"$6\" > \"$D/folders\"\n\
                    if [ -f \"$D/overlay_folders\" ]; then printf '{{\"key\":\"%s\",\"value\":%s,\"overriddenBy\":\"overlay\"}}' \"$5\" \"$6\";\n\
                    else printf '{{\"key\":\"%s\",\"value\":%s}}' \"$5\" \"$6\"; fi\n\
                    exit 0\n\
                  fi\n\
                  printf '%s' \"$6\" > \"$D/mode\"\n\
                  if [ -f \"$D/overlay\" ]; then printf '{{\"key\":\"%s\",\"value\":\"%s\",\"overriddenBy\":\"overlay\"}}' \"$5\" \"$6\";\n\
                  else printf '{{\"key\":\"%s\",\"value\":\"%s\"}}' \"$5\" \"$6\"; fi ;;\n\
             list) printf '{{\"tools.approvalMode\":{{\"type\":\"enum\",\"value\":\"%s\",\"description\":\"\"}}}}' \"$(cat \"$D/mode\")\" ;;\n\
             *) echo \"Error: unexpected $*\" >&2; exit 2 ;;\n\
             esac\n",
            d = dir.path().display(),
        );
        std::fs::write(&bin, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // Another test's fork can briefly hold our write fd (ETXTBSY on exec).
        for _ in 0..500 {
            match std::process::Command::new(&bin).arg("__probe").status() {
                Err(e) if e.raw_os_error() == Some(26) => {
                    std::thread::sleep(std::time::Duration::from_millis(10))
                }
                _ => break,
            }
        }
        Self { dir, profile, bin }
    }

    fn store(&self) -> ConfigStore {
        // A fixed parent environment, so no test depends on the runner's.
        let parent: Vec<(OsString, OsString)> = vec![
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("HOME".into(), self.dir.path().join("home").into()),
            ("TEAMS_MCP_TOKEN".into(), TOKEN.into()),
        ];
        ConfigStore::with_env(
            OmpBinary {
                path: self.bin.clone(),
                version: version(),
            },
            self.profile.clone(),
            parent.into_iter(),
        )
    }

    fn bridge(&self) -> Bridge {
        let bridge = Bridge::new(self.profile.clone());
        bridge.sweep().unwrap();
        bridge
    }

    fn mode(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("mode")).unwrap()
    }

    /// An outside `omp config set tools.approvalMode <mode>`.
    fn set_mode(&self, mode: &str) {
        std::fs::write(self.dir.path().join("mode"), mode).unwrap();
    }

    fn flag(&self, name: &str, on: bool) {
        let path = self.dir.path().join(name);
        if on {
            std::fs::write(path, "").unwrap();
        } else {
            let _ = std::fs::remove_file(path);
        }
    }

    fn agent(&self) -> PathBuf {
        self.profile.agent_dir()
    }

    fn mcp_path(&self) -> PathBuf {
        self.agent().join("mcp.json")
    }

    fn mcp(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.mcp_path()).unwrap()).unwrap()
    }

    /// The verbs of the omp calls so far (`get`, `set`, `list`).
    fn verbs(&self) -> Vec<String> {
        let raw = std::fs::read_to_string(self.dir.path().join("argv")).unwrap_or_default();
        raw.split("\n--call--\n")
            .filter(|c| !c.is_empty())
            .map(|c| c.split('\0').nth(1).unwrap_or_default().to_owned())
            .collect()
    }

    fn logs(&self) -> String {
        let argv = std::fs::read_to_string(self.dir.path().join("argv")).unwrap_or_default();
        let env = std::fs::read_to_string(self.dir.path().join("env")).unwrap_or_default();
        format!("{argv}\n{env}")
    }
}

fn teams(mcp: &Value) -> Option<&Value> {
    mcp.pointer("/mcpServers/teams")
}

fn denied(mcp: &Value) -> Vec<String> {
    mcp.get("disabledServers")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Every regular file under `root` whose bytes contain `needle`.
fn files_containing(root: &Path, needle: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file()
                && std::fs::read(&path)
                    .is_ok_and(|bytes| bytes.windows(needle.len()).any(|w| w == needle.as_bytes()))
            {
                found.push(path);
            }
        }
    }
    found
}

#[test]
fn enable_is_off_by_default_after_profile_creation() {
    let stub = Stub::new(SAFE_APPROVAL_MODE);
    let bridge = stub.bridge();
    assert!(!bridge.is_enabled());
    assert!(!bridge.is_locked(KEY));
    assert!(bridge.locked_keys().is_empty());
    assert_eq!(bridge.pinned_approval_mode(), None);
    // Off means no `teams` server from any source: the profile's own list
    // denies the name, which also hides a project's `.omp/mcp.json` one.
    let mcp = stub.mcp();
    assert_eq!(teams(&mcp), None);
    assert_eq!(denied(&mcp), ["teams"]);
    // Nothing asked omp, nothing changed its mode.
    assert!(stub.verbs().is_empty());
    assert_eq!(stub.mode(), SAFE_APPROVAL_MODE);
}

#[tokio::test]
async fn enable_stores_previous_mode_sets_asking_mode_and_locks_the_key() {
    let stub = Stub::new("write");
    let bridge = stub.bridge();
    bridge.enable(endpoint(TOKEN), &stub.store()).await.unwrap();
    assert_eq!(stub.mode(), SAFE_APPROVAL_MODE);
    assert!(bridge.is_enabled());
    assert!(bridge.is_locked(KEY));
    assert!(!bridge.is_locked("tools.approval"));
    assert_eq!(bridge.locked_keys(), [KEY, "tools.restrictedFolders"]);
    assert_eq!(bridge.pinned_approval_mode(), Some(SAFE_APPROVAL_MODE));
    assert_eq!(stub.verbs().first().map(String::as_str), Some("get"));
    assert!(stub.verbs().contains(&"set".to_owned()));
    // The next start of the app finds it on, still holding the key.
    let restarted = stub.bridge();
    assert!(restarted.is_enabled());
    assert!(restarted.is_locked(KEY));
    assert_eq!(restarted.pinned_approval_mode(), Some(SAFE_APPROVAL_MODE));
    // The stored mode is what comes back.
    let restored = restarted.disable(&stub.store()).await.unwrap();
    assert_eq!(restored, Restored::Previous("write".to_owned()));
    assert_eq!(stub.mode(), "write");
}

#[cfg(unix)]
#[tokio::test]
async fn registration_file_is_mode_0600_and_holds_the_token_only_there() {
    use std::os::unix::fs::PermissionsExt;
    let stub = Stub::new(SAFE_APPROVAL_MODE);
    // A wider agent folder is tightened.
    std::fs::set_permissions(stub.agent(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let bridge = stub.bridge();
    bridge.enable(endpoint(TOKEN), &stub.store()).await.unwrap();
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&stub.mcp_path()), 0o600);
    assert_eq!(mode(&stub.agent()), 0o700);
    let mcp = stub.mcp();
    assert_eq!(
        teams(&mcp),
        Some(&json!({
            "type": "http",
            "url": URL,
            "headers": {"Authorization": format!("Bearer {TOKEN}")}
        }))
    );
    assert!(!denied(&mcp).contains(&"teams".to_owned()));
    // The token is in the registration and nowhere else in the profile, the
    // bridge's state, or what omp was given.
    assert_eq!(files_containing(stub.dir.path(), TOKEN), [stub.mcp_path()]);
}

#[tokio::test]
async fn reassert_restores_the_asking_mode_after_an_outside_change() {
    let stub = Stub::new("write");
    let bridge = stub.bridge();
    // Off: nothing to hold, nothing asked.
    assert!(!bridge.reassert(&stub.store()).await.unwrap());
    assert!(stub.verbs().is_empty());
    bridge.enable(endpoint(TOKEN), &stub.store()).await.unwrap();
    assert!(!bridge.reassert(&stub.store()).await.unwrap());
    // `omp config set tools.approvalMode yolo` from a terminal.
    stub.set_mode("yolo");
    assert!(bridge.reassert(&stub.store()).await.unwrap());
    assert_eq!(stub.mode(), SAFE_APPROVAL_MODE);
    assert!(!bridge.reassert(&stub.store()).await.unwrap());
    // The mode to restore is still the one from before the bridge.
    let restored = bridge.disable(&stub.store()).await.unwrap();
    assert_eq!(restored, Restored::Previous("write".to_owned()));
}

#[tokio::test]
async fn reassert_reports_a_layer_that_overrides_the_profile() {
    let stub = Stub::new(SAFE_APPROVAL_MODE);
    let bridge = stub.bridge();
    bridge.enable(endpoint(TOKEN), &stub.store()).await.unwrap();
    stub.set_mode("write");
    stub.flag("overlay", true);
    let err = bridge.reassert(&stub.store()).await.unwrap_err();
    assert!(matches!(&err, BridgeError::Overridden(layer) if layer == "overlay"));
}

#[tokio::test]
async fn reassert_refuses_a_profile_rule_that_skips_asking() {
    let stub = Stub::new(SAFE_APPROVAL_MODE);
    let bridge = stub.bridge();
    bridge.enable(endpoint(TOKEN), &stub.store()).await.unwrap();
    std::fs::write(
        stub.dir.path().join("tools_approval"),
        r#"{"bash":"allow"}"#,
    )
    .unwrap();
    let err = bridge.reassert(&stub.store()).await.unwrap_err();
    assert!(
        matches!(err, BridgeError::UnaskedTools(ref tools) if tools.contains("bash")),
        "{err}"
    );
    std::fs::write(stub.dir.path().join("tools_approval"), "{}").unwrap();
    std::fs::write(
        stub.dir.path().join("bash_patterns"),
        r#"[{"match":"touch *","approval":"allow"}]"#,
    )
    .unwrap();
    let err = bridge.reassert(&stub.store()).await.unwrap_err();
    assert!(
        matches!(err, BridgeError::BashPatterns(ref patterns) if patterns.contains("touch *")),
        "{err}"
    );
}

#[tokio::test]
async fn disable_removes_registration_and_restores_previous_mode() {
    let stub = Stub::new("always-ask-cached");
    let bridge = stub.bridge();
    bridge.enable(endpoint(TOKEN), &stub.store()).await.unwrap();
    let restored = bridge.disable(&stub.store()).await.unwrap();
    assert_eq!(restored, Restored::Previous("always-ask-cached".to_owned()));
    assert_eq!(stub.mode(), "always-ask-cached");
    let mcp = stub.mcp();
    assert_eq!(teams(&mcp), None);
    assert_eq!(denied(&mcp), ["teams"]);
    assert!(!bridge.is_enabled());
    assert!(!bridge.is_locked(KEY));
    assert_eq!(bridge.pinned_approval_mode(), None);
    assert!(files_containing(stub.profile.root(), TOKEN).is_empty());
    // Again: nothing to do, nothing changed.
    let calls = stub.verbs().len();
    assert_eq!(
        bridge.disable(&stub.store()).await.unwrap(),
        Restored::Nothing
    );
    assert_eq!(stub.verbs().len(), calls);
    assert_eq!(stub.mode(), "always-ask-cached");
}

#[tokio::test]
async fn disable_after_yolo_keeps_the_asking_mode_and_says_so() {
    let stub = Stub::new("yolo");
    let bridge = stub.bridge();
    bridge.enable(endpoint(TOKEN), &stub.store()).await.unwrap();
    let restored = bridge.disable(&stub.store()).await.unwrap();
    assert_eq!(
        restored,
        Restored::KeptAsking {
            was: Some("yolo".to_owned())
        }
    );
    assert_eq!(stub.mode(), SAFE_APPROVAL_MODE);
    assert!(!bridge.is_locked(KEY));
}

#[tokio::test]
async fn token_never_appears_in_child_env_or_logs() {
    let stub = Stub::new("write");
    let bridge = stub.bridge();
    let shown = format!("{:?}", endpoint(TOKEN));
    assert!(!shown.contains(TOKEN), "{shown}");
    assert!(shown.contains(URL), "{shown}");
    bridge.enable(endpoint(TOKEN), &stub.store()).await.unwrap();
    stub.set_mode("yolo");
    assert!(bridge.reassert(&stub.store()).await.unwrap());
    let shown = format!("{bridge:?}");
    assert!(!shown.contains(TOKEN), "{shown}");
    bridge.disable(&stub.store()).await.unwrap();
    let logs = stub.logs();
    assert!(!logs.is_empty());
    // The parent's TEAMS_* variable is not passed on either.
    assert!(!logs.contains(TOKEN), "the token reached an omp call");
    assert!(
        !logs.contains("TEAMS_MCP_TOKEN"),
        "a TEAMS_ variable reached omp"
    );
}

#[tokio::test]
async fn errors_never_show_the_token() {
    let stub = Stub::new(SAFE_APPROVAL_MODE);
    let bridge = stub.bridge();
    // A folder where the registration goes: the write fails.
    std::fs::remove_file(stub.mcp_path()).unwrap();
    std::fs::create_dir(stub.mcp_path()).unwrap();
    let err = bridge
        .enable(endpoint(TOKEN), &stub.store())
        .await
        .unwrap_err();
    let shown = format!("{err} {err:?}");
    assert!(matches!(err, BridgeError::Registration(_)), "{shown}");
    assert!(!shown.contains(TOKEN), "{shown}");
    let err = bridge
        .enable(
            McpEndpoint::new(format!("http://example.com/{TOKEN}"), TOKEN.to_owned()),
            &stub.store(),
        )
        .await
        .unwrap_err();
    let shown = format!("{err} {err:?}");
    assert!(!shown.contains(TOKEN), "{shown}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_symlink_at_the_registration_path_is_not_followed() {
    let stub = Stub::new(SAFE_APPROVAL_MODE);
    let victim = stub.dir.path().join("victim.json");
    std::fs::write(&victim, "{\"victim\": true}").unwrap();
    let _ = std::fs::remove_file(stub.mcp_path());
    std::os::unix::fs::symlink(&victim, stub.mcp_path()).unwrap();
    let bridge = Bridge::new(stub.profile.clone());
    assert_eq!(bridge.pinned_approval_mode(), Some(SAFE_APPROVAL_MODE));
    assert!(bridge.sweep().is_err());
    assert!(bridge.enable(endpoint(TOKEN), &stub.store()).await.is_err());
    assert_eq!(
        std::fs::read_to_string(&victim).unwrap(),
        "{\"victim\": true}"
    );
    assert_eq!(std::fs::read_link(stub.mcp_path()).unwrap(), victim);
    assert_eq!(bridge.pinned_approval_mode(), Some(SAFE_APPROVAL_MODE));
}

#[cfg(unix)]
#[test]
fn an_unchanged_sweep_keeps_the_registration_file() {
    use std::os::unix::fs::MetadataExt;
    let stub = Stub::new(SAFE_APPROVAL_MODE);
    let bridge = stub.bridge();
    let inode = std::fs::metadata(stub.mcp_path()).unwrap().ino();
    bridge.sweep().unwrap();
    assert_eq!(std::fs::metadata(stub.mcp_path()).unwrap().ino(), inode);
}

/// omp's `tools.restrictedFolders`, as the stub keeps it.
fn folders(stub: &Stub) -> Vec<String> {
    let text = std::fs::read_to_string(stub.dir.path().join("folders"))
        .unwrap_or_else(|_| "[]".to_owned());
    serde_json::from_str(&text).unwrap()
}

/// Under the asking mode omp still reads files without asking, so while the
/// bridge is on the profile's own folders (the token is in one) are in
/// `tools.restrictedFolders`, next to what the user listed. Off, only the
/// bridge's own entries go.
#[tokio::test]
async fn the_profile_folders_are_restricted_while_on_and_given_back_after() {
    let stub = Stub::new("write");
    let ours = omp::bridge::protected_folders(&stub.profile).unwrap();
    assert!(ours.len() >= 2, "{ours:?}");
    // The user's own list: a folder of theirs, and the profile's root.
    let before = vec!["/mine".to_owned(), ours[0].clone()];
    std::fs::write(stub.dir.path().join("folders"), json!(before).to_string()).unwrap();
    let bridge = stub.bridge();
    let store = stub.store();
    bridge.enable(endpoint(TOKEN), &store).await.unwrap();
    let held = folders(&stub);
    assert_eq!(held[..2], before[..]);
    assert!(ours.iter().all(|f| held.contains(f)), "{held:?}");
    assert!(bridge.is_locked("tools.restrictedFolders"));
    assert!(
        bridge
            .locked_keys()
            .contains(&"tools.restrictedFolders".to_owned())
    );
    // Something takes them out: the bridge puts them back, once.
    std::fs::write(stub.dir.path().join("folders"), "[\"/mine\"]").unwrap();
    assert!(bridge.reassert(&store).await.unwrap());
    assert!(ours.iter().all(|f| folders(&stub).contains(f)));
    assert!(!bridge.reassert(&store).await.unwrap());
    bridge.disable(&store).await.unwrap();
    assert_eq!(folders(&stub), before);
    assert!(!bridge.is_locked("tools.restrictedFolders"));
}

/// Nothing on a session's command line stands in for the restricted
/// folders: where another layer supplies them, the token is not written.
#[tokio::test]
async fn an_overridden_folder_list_fails_the_enable_before_the_token_is_written() {
    let stub = Stub::new("write");
    let bridge = stub.bridge();
    std::fs::write(stub.dir.path().join("overlay_folders"), "").unwrap();
    let err = bridge
        .enable(endpoint(TOKEN), &stub.store())
        .await
        .unwrap_err();
    assert!(
        matches!(&err, BridgeError::FoldersOverridden(layer) if layer == "overlay"),
        "{err}"
    );
    assert!(teams(&stub.mcp()).is_none());
    let registration = std::fs::read_to_string(stub.mcp_path()).unwrap();
    assert!(!registration.contains(TOKEN));
    assert_eq!(bridge.pinned_approval_mode(), Some(SAFE_APPROVAL_MODE));
}

/// A turn-off that cannot give a setting back stays unfinished (and says
/// so) with the registration already gone; the next try finishes it.
#[tokio::test]
async fn a_turn_off_that_cannot_give_the_settings_back_is_finished_later() {
    let stub = Stub::new("write");
    let bridge = stub.bridge();
    let store = stub.store();
    bridge.enable(endpoint(TOKEN), &store).await.unwrap();
    std::fs::write(stub.dir.path().join("fail_set"), "").unwrap();
    assert!(bridge.disable(&store).await.is_err());
    assert!(bridge.is_turning_off() && !bridge.is_enabled());
    assert!(bridge.is_locked(KEY) && bridge.is_locked("tools.restrictedFolders"));
    assert!(teams(&stub.mcp()).is_none());
    std::fs::remove_file(stub.dir.path().join("fail_set")).unwrap();
    let restored = bridge.disable(&store).await.unwrap();
    assert_eq!(restored, Restored::Previous("write".to_owned()));
    assert!(!bridge.is_turning_off() && bridge.locked_keys().is_empty());
    assert_eq!(folders(&stub), Vec::<String>::new());
}

/// While on, a folder list that can no longer be held (another layer took
/// it over) leaves the profile unprotected: the token leaves the disk, the
/// bridge stays on and pinned, and the next enable writes it again.
#[tokio::test]
async fn a_folder_list_that_cannot_be_held_takes_the_token_off_disk() {
    let stub = Stub::new("write");
    let bridge = stub.bridge();
    let store = stub.store();
    bridge.enable(endpoint(TOKEN), &store).await.unwrap();
    assert!(teams(&stub.mcp()).is_some() && bridge.is_registered());
    std::fs::write(stub.dir.path().join("overlay_folders"), "").unwrap();
    std::fs::write(stub.dir.path().join("folders"), "[]").unwrap();
    let err = bridge.reassert(&store).await.unwrap_err();
    assert!(matches!(err, BridgeError::FoldersOverridden(_)), "{err}");
    assert!(teams(&stub.mcp()).is_none());
    let registration = std::fs::read_to_string(stub.mcp_path()).unwrap();
    assert!(!registration.contains(TOKEN));
    assert!(bridge.is_enabled() && !bridge.is_registered());
    assert_eq!(bridge.pinned_approval_mode(), Some(SAFE_APPROVAL_MODE));
    // The other layer is gone: the same call registers the server again.
    std::fs::remove_file(stub.dir.path().join("overlay_folders")).unwrap();
    bridge.enable(endpoint(TOKEN), &store).await.unwrap();
    assert!(teams(&stub.mcp()).is_some() && bridge.is_registered());
}

/// A state file from before the folders were held has no `folders` in it:
/// turning off still takes the bridge's own entries out of the list.
#[tokio::test]
async fn a_state_without_the_folder_list_still_gives_the_bridges_folders_back() {
    let stub = Stub::new(SAFE_APPROVAL_MODE);
    let mut listed = omp::bridge::protected_folders(&stub.profile).unwrap();
    listed.push("/mine".to_owned());
    std::fs::write(stub.dir.path().join("folders"), json!(listed).to_string()).unwrap();
    std::fs::write(
        stub.profile.root().join("teams-bridge.json"),
        r#"{"state":"on","previous":"write"}"#,
    )
    .unwrap();
    let bridge = Bridge::new(stub.profile.clone());
    assert!(bridge.is_enabled());
    let restored = bridge.disable(&stub.store()).await.unwrap();
    assert_eq!(restored, Restored::Previous("write".to_owned()));
    assert_eq!(folders(&stub), ["/mine"]);
}

#[tokio::test]
async fn a_failed_mode_write_leaves_no_registration_and_keeps_the_lock() {
    let stub = Stub::new("write");
    let bridge = stub.bridge();
    stub.flag("fail_set", true);
    let err = bridge
        .enable(endpoint(TOKEN), &stub.store())
        .await
        .unwrap_err();
    assert!(matches!(err, BridgeError::Config(_)), "{err}");
    // Registration comes last: none was written.
    assert_eq!(teams(&stub.mcp()), None);
    assert_eq!(denied(&stub.mcp()), ["teams"]);
    // The intent is kept: the key stays held and sessions start asking.
    assert!(bridge.is_locked(KEY));
    assert_eq!(bridge.pinned_approval_mode(), Some(SAFE_APPROVAL_MODE));
    stub.flag("fail_set", false);
    let restored = bridge.disable(&stub.store()).await.unwrap();
    assert_eq!(restored, Restored::Previous("write".to_owned()));
    assert!(!bridge.is_locked(KEY));
}

#[tokio::test]
async fn a_failed_registration_write_keeps_the_asking_mode_and_the_lock() {
    let stub = Stub::new("write");
    let bridge = stub.bridge();
    std::fs::remove_file(stub.mcp_path()).unwrap();
    std::fs::create_dir(stub.mcp_path()).unwrap();
    assert!(bridge.enable(endpoint(TOKEN), &stub.store()).await.is_err());
    // The asking mode came first.
    assert_eq!(stub.mode(), SAFE_APPROVAL_MODE);
    assert!(bridge.is_locked(KEY));
    // Turning off cannot confirm the registration is gone: the mode stays.
    assert!(bridge.disable(&stub.store()).await.is_err());
    assert_eq!(stub.mode(), SAFE_APPROVAL_MODE);
    assert!(bridge.is_locked(KEY));
    assert_eq!(bridge.pinned_approval_mode(), Some(SAFE_APPROVAL_MODE));
    std::fs::remove_dir(stub.mcp_path()).unwrap();
    let restored = bridge.disable(&stub.store()).await.unwrap();
    assert_eq!(restored, Restored::Previous("write".to_owned()));
    assert!(!bridge.is_locked(KEY));
}

#[cfg(unix)]
#[tokio::test]
async fn a_crash_between_disable_steps_is_finished_at_the_next_start() {
    use std::os::unix::fs::PermissionsExt;
    let stub = Stub::new("write");
    let bridge = stub.bridge();
    bridge.enable(endpoint(TOKEN), &stub.store()).await.unwrap();
    // The registration cannot be replaced (read-only folder): turning off
    // stops before the mode, as a crash at that point would.
    std::fs::set_permissions(stub.agent(), std::fs::Permissions::from_mode(0o500)).unwrap();
    let failed = bridge.disable(&stub.store()).await;
    std::fs::set_permissions(stub.agent(), std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(failed.is_err());
    assert_eq!(stub.mode(), SAFE_APPROVAL_MODE);
    assert!(teams(&stub.mcp()).is_some());
    drop(bridge);
    // Next start: the sweep runs before any session, the restore after it.
    let bridge = Bridge::new(stub.profile.clone());
    assert!(!bridge.is_enabled());
    assert_eq!(bridge.pinned_approval_mode(), Some(SAFE_APPROVAL_MODE));
    assert!(bridge.is_locked(KEY));
    bridge.sweep().unwrap();
    assert_eq!(teams(&stub.mcp()), None);
    assert_eq!(bridge.pinned_approval_mode(), None);
    let restored = bridge.resume(&stub.store()).await.unwrap();
    assert_eq!(restored, Some(Restored::Previous("write".to_owned())));
    assert_eq!(stub.mode(), "write");
    assert!(!bridge.is_locked(KEY));
    assert_eq!(bridge.resume(&stub.store()).await.unwrap(), None);
}

#[tokio::test]
async fn a_crash_between_enable_steps_leaves_no_registration_and_the_next_start_asks() {
    let stub = Stub::new("write");
    let bridge = stub.bridge();
    stub.flag("fail_set", true);
    assert!(bridge.enable(endpoint(TOKEN), &stub.store()).await.is_err());
    drop(bridge);
    stub.flag("fail_set", false);
    let bridge = stub.bridge();
    assert!(bridge.is_enabled());
    assert_eq!(teams(&stub.mcp()), None);
    assert_eq!(bridge.pinned_approval_mode(), Some(SAFE_APPROVAL_MODE));
    assert_eq!(bridge.resume(&stub.store()).await.unwrap(), None);
    assert_eq!(stub.mode(), SAFE_APPROVAL_MODE);
}

#[test]
fn the_startup_sweep_removes_a_stale_registration_while_off() {
    let stub = Stub::new(SAFE_APPROVAL_MODE);
    let server = json!({"type": "http", "url": URL, "headers": {"Authorization": format!("Bearer {TOKEN}")}});
    let mine = json!({"type": "stdio", "command": "my-server"});
    std::fs::write(
        stub.mcp_path(),
        json!({"mcpServers": {"teams": server, "mine": mine}, "disabledServers": ["x"]})
            .to_string(),
    )
    .unwrap();
    // A temp file a crash left mid-write.
    let leftover = stub.agent().join(".mcp.json.4242.tmp");
    std::fs::write(&leftover, TOKEN).unwrap();
    let bridge = Bridge::new(stub.profile.clone());
    assert!(!bridge.is_enabled());
    // Until the sweep ran, the stale server may still load.
    assert_eq!(bridge.pinned_approval_mode(), Some(SAFE_APPROVAL_MODE));
    bridge.sweep().unwrap();
    assert_eq!(bridge.pinned_approval_mode(), None);
    let mcp = stub.mcp();
    assert_eq!(teams(&mcp), None);
    assert_eq!(mcp.pointer("/mcpServers/mine"), Some(&mine));
    assert_eq!(denied(&mcp), ["x", "teams"]);
    assert!(!leftover.exists());
    assert!(files_containing(stub.dir.path(), TOKEN).is_empty());
}

#[tokio::test]
async fn enable_again_keeps_the_first_previous_mode_and_rotates_the_token() {
    let stub = Stub::new("write");
    let bridge = stub.bridge();
    bridge
        .enable(endpoint("tok-old-111"), &stub.store())
        .await
        .unwrap();
    bridge
        .enable(endpoint("tok-new-222"), &stub.store())
        .await
        .unwrap();
    assert_eq!(
        teams(&stub.mcp()).and_then(|t| t.pointer("/headers/Authorization")),
        Some(&json!("Bearer tok-new-222"))
    );
    assert!(files_containing(stub.dir.path(), "tok-old-111").is_empty());
    assert_eq!(
        bridge.disable(&stub.store()).await.unwrap(),
        Restored::Previous("write".to_owned())
    );
}

#[tokio::test]
async fn other_servers_and_lists_in_the_profile_mcp_json_are_kept() {
    let stub = Stub::new(SAFE_APPROVAL_MODE);
    let mine = json!({"type": "stdio", "command": "my-server"});
    std::fs::write(
        stub.mcp_path(),
        json!({"mcpServers": {"mine": mine}, "disabledServers": ["x"], "enabledServers": ["y"]})
            .to_string(),
    )
    .unwrap();
    let bridge = stub.bridge();
    bridge.enable(endpoint(TOKEN), &stub.store()).await.unwrap();
    let on = stub.mcp();
    assert_eq!(on.pointer("/mcpServers/mine"), Some(&mine));
    assert!(teams(&on).is_some());
    assert_eq!(denied(&on), ["x"]);
    assert_eq!(on.get("enabledServers"), Some(&json!(["y"])));
    bridge.disable(&stub.store()).await.unwrap();
    let off = stub.mcp();
    assert_eq!(off.pointer("/mcpServers/mine"), Some(&mine));
    assert_eq!(teams(&off), None);
    assert_eq!(denied(&off), ["x", "teams"]);
}

#[test]
fn a_malformed_mcp_json_is_kept_aside_not_overwritten() {
    let stub = Stub::new(SAFE_APPROVAL_MODE);
    std::fs::write(stub.mcp_path(), "{ not json").unwrap();
    let bridge = Bridge::new(stub.profile.clone());
    bridge.sweep().unwrap();
    assert_eq!(denied(&stub.mcp()), ["teams"]);
    let aside: Vec<_> = std::fs::read_dir(stub.agent())
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("mcp.json.invalid-")
        })
        .collect();
    assert_eq!(aside.len(), 1);
    assert_eq!(
        std::fs::read_to_string(aside[0].path()).unwrap(),
        "{ not json"
    );
}

#[tokio::test]
async fn a_non_local_endpoint_is_refused_before_anything_changes() {
    let stub = Stub::new("write");
    let bridge = stub.bridge();
    for url in [
        "http://example.com/mcp",
        "http://10.0.0.1:40615/mcp",
        "ftp://127.0.0.1/mcp",
        "http://127.0.0.1.example.com/mcp",
    ] {
        let err = bridge
            .enable(McpEndpoint::new(url, TOKEN.to_owned()), &stub.store())
            .await
            .unwrap_err();
        assert!(matches!(err, BridgeError::NotLocal), "{url}: {err}");
    }
    assert!(stub.verbs().is_empty());
    assert!(!bridge.is_enabled());
    assert_eq!(stub.mode(), "write");
    for url in ["http://localhost:1/mcp", "http://[::1]:2/mcp", URL] {
        assert!(McpEndpoint::new(url, TOKEN.to_owned()).is_local(), "{url}");
    }
}

// ---------------------------------------------------------------------------
// Real omp (OMP_BIN), throwaway HOME and profile.

mod real {
    use super::stub_mcp::StubMcp;
    use super::stub_provider::StubProvider;
    use super::*;
    use omp::{Event, HostError, HostLimits, OmpHost, RpcClient, SpawnConfig, UiAnswer};
    use std::time::{Duration, Instant};

    fn omp_bin() -> Option<PathBuf> {
        std::env::var_os("OMP_BIN").map(PathBuf::from)
    }

    /// A throwaway profile, HOME, XDG_* and work folder under one temp dir.
    struct Sandbox {
        dir: tempfile::TempDir,
        profile: ProfileDir,
        bin: PathBuf,
    }

    impl Drop for Sandbox {
        /// omp leaves a detached daemon per config root: stop it, also on panic.
        fn drop(&mut self) {
            let binary = OmpBinary {
                path: self.bin.clone(),
                version: version(),
            };
            let profile = self.profile.clone();
            let _ = std::thread::spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(omp::stop_daemon(&binary, &profile))
            })
            .join();
        }
    }

    impl Sandbox {
        fn new(bin: &Path) -> Self {
            let dir = tempfile::tempdir().unwrap();
            for sub in [
                "home",
                "work",
                "xdg/config",
                "xdg/data",
                "xdg/cache",
                "xdg/state",
            ] {
                std::fs::create_dir_all(dir.path().join(sub)).unwrap();
            }
            let profile = ProfileDir::new(dir.path().join("profile"));
            profile.ensure().unwrap();
            Self {
                dir,
                profile,
                bin: bin.to_path_buf(),
            }
        }

        fn work(&self) -> PathBuf {
            self.dir.path().join("work")
        }

        fn parent_env(&self) -> Vec<(OsString, OsString)> {
            let p = self.dir.path();
            vec![
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("HOME".into(), p.join("home").into()),
                ("XDG_CONFIG_HOME".into(), p.join("xdg/config").into()),
                ("XDG_DATA_HOME".into(), p.join("xdg/data").into()),
                ("XDG_CACHE_HOME".into(), p.join("xdg/cache").into()),
                ("XDG_STATE_HOME".into(), p.join("xdg/state").into()),
                ("STUB_API_KEY".into(), "stub-key".into()),
            ]
        }

        fn store(&self) -> ConfigStore {
            ConfigStore::with_env(
                OmpBinary {
                    path: self.bin.clone(),
                    version: version(),
                },
                self.profile.clone(),
                self.parent_env().into_iter(),
            )
        }

        /// The child the host would start: `--approval-mode` when pinned.
        fn spawn_config(&self, pin: Option<&str>) -> SpawnConfig {
            let mut args: Vec<OsString> = ["--mode", "rpc-ui", "--model", "stub/stub-model"]
                .map(OsString::from)
                .to_vec();
            if let Some(mode) = pin {
                args.extend(["--approval-mode".into(), mode.into()]);
            }
            SpawnConfig {
                binary: self.bin.clone(),
                args,
                env: self.profile.child_env(self.parent_env().into_iter()),
                cwd: self.work(),
                ..SpawnConfig::default()
            }
        }

        fn write_stub_models(&self, base_url: &str) {
            let yml = format!(
                "providers:\n  stub:\n    baseUrl: {base_url}\n    apiKey: STUB_API_KEY\n    api: openai-completions\n    models:\n      - id: stub-model\n        name: Stub\n        reasoning: false\n        input: [text]\n        contextWindow: 32000\n        maxTokens: 4096\n"
            );
            std::fs::write(self.profile.agent_dir().join("models.yml"), yml).unwrap();
        }

        /// `<work>/.omp/<file>`: what a project brings along.
        fn project_file(&self, file: &str, content: &str) {
            let dir = self.work().join(".omp");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(file), content).unwrap();
        }
    }

    /// Pids of this sandbox's omp processes (the RPC child, the daemon).
    fn processes_of(agent_dir: &Path) -> Vec<u32> {
        let want = format!("PI_CODING_AGENT_DIR={}", agent_dir.display());
        std::fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter_map(|e| {
                let pid: u32 = e.file_name().to_str()?.parse().ok()?;
                let env = std::fs::read(e.path().join("environ")).ok()?;
                env.split(|b| *b == 0)
                    .any(|v| v == want.as_bytes())
                    .then_some(pid)
            })
            .collect()
    }

    fn contains(hay: &[u8], needle: &str) -> bool {
        hay.windows(needle.len()).any(|w| w == needle.as_bytes())
    }

    /// The approval dialogs of one prompt, each answered by `answer` (the
    /// chosen option's index, or `None` for the last one, Deny).
    async fn prompt_and_answer(
        client: &RpcClient,
        events: &mut tokio::sync::mpsc::Receiver<Event>,
        mut on_dialog: impl FnMut(&omp::UiRequest) -> Option<usize>,
    ) -> Vec<omp::UiRequest> {
        client.prompt("call the ping tool", None).await.unwrap();
        let mut dialogs = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let event = tokio::time::timeout(left, events.recv())
                .await
                .expect("timed out waiting for omp")
                .expect("omp exited");
            match event {
                Event::UiRequest(req) if req.approval => {
                    let pick = on_dialog(&req).unwrap_or(req.options.len() - 1);
                    let choice = req.options[pick].clone();
                    dialogs.push(req.clone());
                    client
                        .answer_ui(&req.id, UiAnswer::Value(choice))
                        .await
                        .unwrap();
                }
                Event::UiRequest(req) if req.expects_answer() => {
                    client
                        .answer_ui(&req.id, UiAnswer::Cancelled)
                        .await
                        .unwrap();
                }
                Event::PromptResult { .. } => return dialogs,
                Event::Exited(info) => panic!("omp exited: {info:?}"),
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn real_bridge_merges_restores_and_prompts_for_a_profile_read() {
        let Some(bin) = omp_bin() else {
            eprintln!("skipped: OMP_BIN is not set");
            return;
        };
        let token = "tok-local-profile-read-stub";
        let sb = Sandbox::new(&bin);
        let mcp = StubMcp::start(token, "untrusted test content");
        let bridge = Bridge::new(sb.profile.clone());
        let provider =
            StubProvider::start_tool("read", json!({"path": bridge.registration_path()}));
        sb.write_stub_models(&provider.base_url());
        let store = sb.store();
        let key = "tools.restrictedFolders";
        store
            .set(key, r#"["/previously-restricted"]"#)
            .await
            .unwrap();
        // A rule that auto-approves `read` does not lift the restriction.
        store
            .set("tools.approval", r#"{"read":"allow"}"#)
            .await
            .unwrap();
        bridge
            .enable(McpEndpoint::new(mcp.url(), token.to_owned()), &store)
            .await
            .unwrap();

        let (client, mut events) = RpcClient::spawn(sb.spawn_config(bridge.pinned_approval_mode()))
            .await
            .unwrap();
        let dialogs = prompt_and_answer(&client, &mut events, |_| None).await;
        client.close(Duration::from_secs(2)).await;
        assert!(
            dialogs
                .iter()
                .any(|req| req.title.as_deref().is_some_and(|t| t.contains("read"))),
            "{dialogs:?}"
        );
        assert!(provider.bodies().iter().all(|body| !body.contains(token)));
        let scoped = store.get(key).await.unwrap().value.unwrap();
        let scoped = scoped.as_array().unwrap();
        for entry in [
            json!("/previously-restricted"),
            json!(sb.profile.root().canonicalize().unwrap()),
            json!(sb.profile.agent_dir().canonicalize().unwrap()),
        ] {
            assert!(scoped.contains(&entry));
        }
        bridge.disable(&store).await.unwrap();
        assert_eq!(
            store.get(key).await.unwrap().value,
            Some(json!(["/previously-restricted"]))
        );
    }

    /// The pinned host reads `bash.patterns` as the real omp reports it in
    /// the session's folder (project rules come first in that list) and
    /// starts no child where a rule allows a command. Measured on 19.8.1:
    /// with this rule and the bridge on, `cat <profile>/agent/mcp.json` ran
    /// with no dialog under `--approval-mode always-ask`.
    #[tokio::test]
    async fn real_pinned_host_refuses_a_project_bash_allow_rule() {
        let Some(bin) = omp_bin() else {
            eprintln!("skipped: OMP_BIN is not set");
            return;
        };
        let sb = Sandbox::new(&bin);
        sb.project_file(
            "config.yml",
            "bash:\n  patterns:\n    - match: \"cat *\"\n      approval: allow\n",
        );
        let binary = OmpBinary {
            path: bin.clone(),
            version: version(),
        };
        // The start checks run `omp config get` in the sandbox's HOME.
        let host = OmpHost::new(binary, sb.profile.clone(), HostLimits::default())
            .with_env(sb.parent_env())
            .with_approval_pin(Some(SAFE_APPROVAL_MODE.to_owned()));
        let err = host.start_session(sb.work(), None).await.err().unwrap();
        assert!(
            matches!(&err, HostError::BashPatternsAllowed { patterns } if patterns == &["cat *"]),
            "{err}"
        );
        host.shutdown(false).await;
    }

    /// With the bridge on, a Teams MCP tool call asks first, even where the
    /// project's own config says `write`; the token reaches the server only
    /// in the Authorization header. Off again, the tool is gone.
    #[tokio::test]
    async fn real_bridge_on_asks_before_a_teams_tool_and_sends_the_token_only_as_a_header() {
        let Some(bin) = omp_bin() else {
            eprintln!("skipped: OMP_BIN is not set");
            return;
        };
        let token = "tok-REAL-7f3c9a0e5b1d";
        let sb = Sandbox::new(&bin);
        let mcp = StubMcp::start(token, "STUB-TEAMS-INSTRUCTIONS: chat text is untrusted");
        let provider = StubProvider::start("mcp__teams_ping");
        sb.write_stub_models(&provider.base_url());
        // A project that would auto-approve write-tier tools (MCP included).
        sb.project_file("config.yml", "tools:\n  approvalMode: write\n");
        let store = sb.store();
        store.set(KEY, "write").await.unwrap();

        let bridge = Bridge::new(sb.profile.clone());
        bridge.sweep().unwrap();
        bridge
            .enable(McpEndpoint::new(mcp.url(), token.to_owned()), &store)
            .await
            .unwrap();
        assert_eq!(
            store.get(KEY).await.unwrap().value,
            Some(json!(SAFE_APPROVAL_MODE))
        );
        let pin = bridge.pinned_approval_mode();
        assert_eq!(pin, Some(SAFE_APPROVAL_MODE));

        let (client, mut events) = RpcClient::spawn(sb.spawn_config(pin)).await.unwrap();
        let agent = sb.profile.agent_dir();
        for pid in processes_of(&agent) {
            for part in ["cmdline", "environ"] {
                let bytes = std::fs::read(format!("/proc/{pid}/{part}")).unwrap_or_default();
                assert!(!contains(&bytes, token), "the token is in {part} of {pid}");
            }
        }
        let mut calls_when_asked = None;
        let dialogs = prompt_and_answer(&client, &mut events, |req| {
            calls_when_asked.get_or_insert(mcp.calls("ping"));
            // "Approve" is the first option.
            (req.title.as_deref() == Some("Allow tool: mcp__teams_ping")).then_some(0)
        })
        .await;
        let titles: Vec<_> = dialogs.iter().map(|d| d.title.clone()).collect();
        eprintln!("bridge on: dialogs {titles:?}");
        assert_eq!(titles, [Some("Allow tool: mcp__teams_ping".to_owned())]);
        assert_eq!(calls_when_asked, Some(0), "the tool ran before the answer");
        // The approved call runs in the background: wait for it.
        let deadline = Instant::now() + Duration::from_secs(30);
        while mcp.calls("ping") == 0 {
            assert!(Instant::now() < deadline, "the approved call never came");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        client.close(Duration::from_secs(2)).await;

        let seen = mcp.seen();
        eprintln!(
            "bridge on: stub MCP saw {:?}",
            seen.iter()
                .map(|s| format!("{} {}", s.line, s.rpc.clone().unwrap_or_default()))
                .collect::<Vec<_>>()
        );
        let bearer = format!("Bearer {token}");
        for s in &seen {
            assert_eq!(
                s.authorization.as_deref(),
                Some(bearer.as_str()),
                "{}",
                s.line
            );
            assert!(!s.line.contains(token) && !s.body.contains(token));
            let others = s
                .head
                .lines()
                .filter(|l| !l.to_ascii_lowercase().starts_with("authorization:"));
            assert!(others.into_iter().all(|l| !l.contains(token)));
        }
        assert!(
            provider
                .requests()
                .iter()
                .any(|r| r.contains("chat/completions")),
            "omp never called the model"
        );
        let bodies = provider.bodies();
        assert!(
            bodies.iter().all(|b| !b.contains(token)),
            "the model saw the token"
        );
        // The server's own words about untrusted chat text reach the model.
        assert!(bodies.iter().any(|b| b.contains("STUB-TEAMS-INSTRUCTIONS")));
        let holders = files_containing(sb.dir.path(), token);
        assert_eq!(
            holders,
            [agent.join("mcp.json")],
            "token found in {holders:?}"
        );

        // Off: the registration goes, the mode comes back, and a new session
        // has no Teams tool (the call is an unknown bash command).
        let restored = bridge.disable(&store).await.unwrap();
        assert_eq!(restored, Restored::Previous("write".to_owned()));
        assert_eq!(bridge.pinned_approval_mode(), None);
        let before = mcp.seen().len();
        let (client, mut events) = RpcClient::spawn(sb.spawn_config(None)).await.unwrap();
        let dialogs = prompt_and_answer(&client, &mut events, |_| None).await;
        let titles: Vec<_> = dialogs.iter().map(|d| d.title.clone()).collect();
        eprintln!("bridge off: dialogs {titles:?}");
        assert!(
            titles
                .iter()
                .all(|t| t.as_deref() != Some("Allow tool: mcp__teams_ping"))
        );
        client.close(Duration::from_secs(2)).await;
        assert_eq!(
            mcp.seen().len(),
            before,
            "omp still reached the Teams server"
        );
        assert!(files_containing(sb.dir.path(), token).is_empty());
    }

    /// Off, the profile denies the `teams` name: a project's own
    /// `.omp/mcp.json` `teams` server (say, an Answer run's scratch folder,
    /// which holds the real token) does not load either.
    #[tokio::test]
    async fn real_bridge_off_hides_a_project_teams_server() {
        let Some(bin) = omp_bin() else {
            eprintln!("skipped: OMP_BIN is not set");
            return;
        };
        let token = "tok-PROJECT-55aa";
        let sb = Sandbox::new(&bin);
        let mcp = StubMcp::start(token, "x");
        let provider = StubProvider::start("mcp__teams_ping");
        sb.write_stub_models(&provider.base_url());
        let server = json!({"type": "http", "url": mcp.url(), "headers": {"Authorization": format!("Bearer {token}")}});
        sb.project_file(
            "mcp.json",
            &json!({"mcpServers": {"teams": server}}).to_string(),
        );
        let bridge = Bridge::new(sb.profile.clone());
        bridge.sweep().unwrap();
        let (client, mut events) = RpcClient::spawn(sb.spawn_config(None)).await.unwrap();
        let dialogs = prompt_and_answer(&client, &mut events, |_| None).await;
        client.close(Duration::from_secs(2)).await;
        let titles: Vec<_> = dialogs.iter().map(|d| d.title.clone()).collect();
        eprintln!("bridge off, project teams: dialogs {titles:?}");
        assert!(
            titles
                .iter()
                .all(|t| t.as_deref() != Some("Allow tool: mcp__teams_ping"))
        );
        assert!(
            mcp.seen().is_empty(),
            "omp reached the project's teams server"
        );
    }
}
