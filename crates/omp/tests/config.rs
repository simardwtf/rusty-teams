//! ConfigStore tests. The fake `omp` is a shell stub replaying real
//! recordings of omp 19.7.1 (`tests/fixtures/config`); the `real_omp_*` test
//! runs only when `OMP_BIN` names a binary, always under a throwaway HOME.

use omp::{
    ConfigError, ConfigStore, OmpBinary, ProfileDir, SettingEntry, SettingType, Version, parse_list,
};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/config")
        .join(name)
}

fn fixture_text(name: &str) -> String {
    std::fs::read_to_string(fixture(name)).unwrap()
}

fn version() -> Version {
    Version {
        major: 19,
        minor: 7,
        patch: 1,
    }
}

/// A stub `omp` in a temp dir. Every call appends its argv (NUL separated,
/// one `--call--` line between calls) to `argv`, and records the profile
/// variables and cwd to `env`; then `body` decides the reply.
struct Stub {
    dir: tempfile::TempDir,
    profile: ProfileDir,
    bin: PathBuf,
}

impl Stub {
    fn new(body: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let profile = ProfileDir::new(dir.path().join("profile"));
        profile.ensure().unwrap();
        let bin = dir.path().join("omp");
        let script = format!(
            "#!/bin/sh\n\
             [ \"$1\" = __probe ] && exit 0\n\
             printf '%s\\0' \"$@\" >> '{d}/argv'\n\
             printf '\\n--call--\\n' >> '{d}/argv'\n\
             printf 'agent=%s\\nconfig=%s\\ncwd=%s\\nteams=%s\\n' \"$PI_CODING_AGENT_DIR\" \"$PI_CONFIG_DIR\" \"$(pwd)\" \"$TEAMS_SECRET\" > '{d}/env'\n\
             {body}\n",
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
        ConfigStore::new(
            OmpBinary {
                path: self.bin.clone(),
                version: version(),
            },
            self.profile.clone(),
        )
    }

    /// argv of each call, without the program name.
    fn calls(&self) -> Vec<Vec<String>> {
        let raw = std::fs::read_to_string(self.dir.path().join("argv")).unwrap();
        raw.split("\n--call--\n")
            .filter(|c| !c.is_empty())
            .map(|c| {
                c.strip_suffix('\0')
                    .unwrap_or(c)
                    .split('\0')
                    .map(str::to_owned)
                    .collect()
            })
            .collect()
    }
}

fn cat(name: &str) -> String {
    format!("cat '{}'", fixture(name).display())
}

/// `set` answers with `set_body`; `list` with the named fixture.
fn route_set(set_body: &str, list_fixture: &str) -> String {
    format!(
        "case \"$2\" in set) {set_body} ;; list) {} ;; esac",
        cat(list_fixture)
    )
}

/// `get` answers with the fixture, `list` with list.json.
fn route_get(get_fixture: &str) -> String {
    format!(
        "case \"$2\" in get) {} ;; list) {} ;; esac",
        cat(get_fixture),
        cat("list.json")
    )
}

fn fail_with(name: &str) -> String {
    format!("cat '{}' >&2; exit 1", fixture(name).display())
}

#[tokio::test]
async fn list_parses_type_and_description() {
    let stub = Stub::new(&cat("list.json"));
    let all = stub.store().list().await.unwrap();
    assert_eq!(all.len(), 708);
    assert_eq!(stub.calls(), vec![vec!["config", "list", "--json"]]);

    let by_key = |k: &str| all.iter().find(|e| e.key == k).unwrap();
    let refresh = by_key("usage.refreshInterval");
    assert_eq!(refresh.ty, SettingType::Enum);
    assert_eq!(refresh.value, Some(serde_json::json!("5m")));
    assert!(refresh.description.starts_with("How often omp polls"));
    assert!(!refresh.redacted);
    assert_eq!(by_key("auth.encrypt").ty, SettingType::Boolean);
    assert_eq!(by_key("auth.accountPolicies").ty, SettingType::Array);
    assert_eq!(by_key("modelRoles").ty, SettingType::Record);
    // Unset keys carry no value at all.
    assert_eq!(by_key("auth.broker.url").value, None);
    // omp's own order is kept.
    assert_eq!(all[0].key, "auth.broker.url");
}

#[test]
fn parse_list_covers_every_recorded_type() {
    let all = parse_list(&fixture_text("list.json")).unwrap();
    for (ty, n) in [
        (SettingType::Boolean, 277),
        (SettingType::Number, 164),
        (SettingType::Enum, 123),
        (SettingType::String, 77),
        (SettingType::Array, 44),
        (SettingType::Record, 23),
    ] {
        assert_eq!(all.iter().filter(|e| e.ty == ty).count(), n, "{ty:?}");
    }
}

#[test]
fn parse_list_rejects_garbage_without_echoing_it() {
    for bad in ["", "[]", "{\"a\": {\"type\": \"bogus\"}}", "{\"a\": 3}"] {
        assert!(
            matches!(parse_list(bad), Err(ConfigError::Parse(_))),
            "{bad}"
        );
    }
    let err = parse_list("{\"k\": {\"type\": \"string\", \"description\": \"d\", \"value\": 1, \"redacted\": \"hunter2\"}}")
        .unwrap_err();
    assert!(!format!("{err} {err:?}").contains("hunter2"));
}

#[test]
fn credential_entries_have_no_value_and_redacted_true() {
    let all = parse_list(&fixture_text("list_with_credential.json")).unwrap();
    let tok = all.iter().find(|e| e.key == "searxng.token").unwrap();
    assert!(tok.redacted);
    assert_eq!(tok.value, None);
    assert_eq!(tok.ty, SettingType::String);
}

#[test]
fn debug_never_prints_the_value_of_a_redacted_entry() {
    let leaky = SettingEntry {
        key: "searxng.token".into(),
        value: Some(serde_json::json!("hunter2")),
        ty: SettingType::String,
        description: String::new(),
        redacted: true,
    };
    let shown = format!("{leaky:?} {:#?}", vec![leaky.clone()]);
    assert!(!shown.contains("hunter2"), "{shown}");
    let plain = SettingEntry {
        redacted: false,
        ..leaky
    };
    assert!(format!("{plain:?}").contains("hunter2"));
}

#[tokio::test]
async fn get_of_a_configured_credential_is_masked() {
    // omp's `get` returns credentials unmasked; the store asks `list`, which
    // knows the key is a credential, and drops the value.
    let body = format!(
        "case \"$2\" in get) {} ;; list) {} ;; esac",
        cat("get_cred.json"),
        cat("list_with_credential.json")
    );
    let stub = Stub::new(&body);
    let e = stub.store().get("searxng.token").await.unwrap();
    assert!(e.redacted);
    assert_eq!(e.value, None);
    assert!(!format!("{e:?}").contains("sek"));
    assert_eq!(
        stub.calls(),
        vec![
            vec!["config", "get", "--json", "--", "searxng.token"],
            vec!["config", "list", "--json"]
        ]
    );
}

#[tokio::test]
async fn record_typed_credential_is_masked_by_get_and_reset() {
    let body = format!(
        "case \"$2\" in get) {} ;; list) {} ;; reset) {} ;; esac",
        cat("get_record_cred.json"),
        cat("list_with_record_credential.json"),
        // As omp prints it when a value remains after the reset.
        "printf '{\"key\":\"images.urls.credentials\",\"value\":{\"x\":\"hunter2\"}}'"
    );
    let stub = Stub::new(&body);
    let e = stub.store().get("images.urls.credentials").await.unwrap();
    assert_eq!(e.ty, SettingType::Record);
    assert!(e.redacted && e.value.is_none());
    assert!(!format!("{e:?} {e:#?}").contains("hunter2"));
    let e = stub.store().reset("images.urls.credentials").await.unwrap();
    assert!(e.redacted && e.value.is_none());
    assert!(!format!("{e:?}").contains("hunter2"));
    // omp's own reset output for it (real recording).
    let parsed: serde_json::Value =
        serde_json::from_str(&fixture_text("reset_record_cred.out")).unwrap();
    assert_eq!(parsed["redacted"], true);
}

#[tokio::test]
async fn get_of_a_plain_value_checks_list_for_credentials() {
    let stub = Stub::new(&route_get("get_enum.json"));
    let e = stub.store().get("tools.approvalMode").await.unwrap();
    assert_eq!(e.ty, SettingType::Enum);
    assert_eq!(e.value, Some(serde_json::json!("yolo")));
    assert!(e.description.starts_with("Default approval behavior"));
    assert_eq!(stub.calls().len(), 2);
}

#[tokio::test]
async fn get_unknown_key_is_rejected() {
    let stub = Stub::new(&fail_with("get_unknown.err"));
    match stub.store().get("nosuch.key").await {
        Err(ConfigError::Rejected {
            message,
            valid_values,
        }) => {
            assert_eq!(message, "Unknown setting: nosuch.key");
            assert!(valid_values.is_empty());
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn set_rejection_carries_valid_values() {
    let stub = Stub::new(&route_set(&fail_with("set_enum.err"), "list.json"));
    match stub.store().set("tools.approvalMode", "bogus").await {
        Err(ConfigError::Rejected {
            message,
            valid_values,
        }) => {
            assert!(message.starts_with("Invalid value: bogus"), "{message}");
            assert_eq!(
                valid_values,
                ["always-ask", "always-ask-cached", "write", "yolo"]
            );
        }
        other => panic!("{other:?}"),
    }
    let stub = Stub::new(&route_set(&fail_with("set_type.err"), "list.json"));
    match stub.store().set("compaction.enabled", "maybe").await {
        Err(ConfigError::Rejected {
            message,
            valid_values,
        }) => {
            assert!(message.starts_with("Invalid boolean value: maybe"));
            assert!(valid_values.is_empty());
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn set_reports_the_written_value() {
    let stub = Stub::new(&route_set(&cat("set_ok.out"), "list.json"));
    let out = stub
        .store()
        .set("tools.approvalMode", "write")
        .await
        .unwrap();
    assert_eq!(out.written, Some(serde_json::json!("write")));
    assert_eq!(out.overridden_by, None);
}

#[tokio::test]
async fn set_reports_override_source() {
    let stub = Stub::new(&route_set(&cat("set_project_override.out"), "list.json"));
    let out = stub.store().set("edit.mode", "patch").await.unwrap();
    assert_eq!(out.written, Some(serde_json::json!("patch")));
    assert_eq!(out.overridden_by.as_deref(), Some("project"));

    let stub = Stub::new(&route_set(&cat("set_env_override.out"), "list.json"));
    let out = stub.store().set("edit.mode", "patch").await.unwrap();
    assert_eq!(out.overridden_by.as_deref(), Some("PI_EDIT_VARIANT"));

    // `fallbackEnv` (a fallback variable used while the saved value is blank)
    // is reported the same way.
    let stub = Stub::new(&route_set(
        "printf '{\"key\":\"searxng.endpoint\",\"value\":\"\",\"fallbackEnv\":\"SEARXNG_ENDPOINT\"}'",
        "list.json",
    ));
    let out = stub.store().set("searxng.endpoint", "").await.unwrap();
    assert_eq!(out.overridden_by.as_deref(), Some("SEARXNG_ENDPOINT"));
}

#[tokio::test]
async fn set_of_a_credential_does_not_hand_the_value_back() {
    let stub = Stub::new(&route_set(
        "printf '{\"key\":\"searxng.token\",\"value\":\"hunter2\"}'",
        "list_with_credential.json",
    ));
    let out = stub.store().set("searxng.token", "hunter2").await.unwrap();
    assert_eq!(out.written, None);
    assert!(!format!("{out:?}").contains("hunter2"));
    // A plain key's value is returned, and Debug still hides it.
    let stub = Stub::new(&route_set(&cat("set_ok.out"), "list_with_credential.json"));
    let out = stub
        .store()
        .set("tools.approvalMode", "write")
        .await
        .unwrap();
    assert_eq!(out.written, Some(serde_json::json!("write")));
    assert!(!format!("{out:?}").contains("write"));
}

#[tokio::test]
async fn rejection_of_a_credential_does_not_echo_the_typed_value() {
    let stub = Stub::new(&route_set(
        "echo 'Error: Invalid value: hunter2' >&2; exit 1",
        "list_with_credential.json",
    ));
    let err = stub
        .store()
        .set("searxng.token", "hunter2")
        .await
        .unwrap_err();
    assert!(!format!("{err} {err:?}").contains("hunter2"));
    assert!(err.to_string().contains("<value>"));
    // omp trims before echoing.
    let err = stub
        .store()
        .set("searxng.token", "  hunter2 ")
        .await
        .unwrap_err();
    assert!(!format!("{err} {err:?}").contains("hunter2"));
    // Record-typed credential, real error text.
    let stub = Stub::new(&route_set(
        &fail_with("set_record_cred_bad.err"),
        "list_with_record_credential.json",
    ));
    let err = stub
        .store()
        .set("images.urls.credentials", "bad hunter2")
        .await
        .unwrap_err();
    assert!(!format!("{err} {err:?}").contains("hunter2"));
    // If `list` itself fails, the value is scrubbed too.
    let stub = Stub::new(
        "case \"$2\" in set) echo 'Error: Invalid value: hunter2' >&2; exit 1 ;; *) exit 1 ;; esac",
    );
    let err = stub
        .store()
        .set("searxng.token", "hunter2")
        .await
        .unwrap_err();
    assert!(!format!("{err} {err:?}").contains("hunter2"));
}

#[tokio::test]
async fn nul_in_key_or_value_is_rejected_without_spawning() {
    let stub = Stub::new("true");
    for (k, v) in [("a.b", "x\0hunter2"), ("a\0b", "v")] {
        match stub.store().set(k, v).await {
            Err(ConfigError::Rejected { message, .. }) => {
                assert_eq!(message, "value contains NUL")
            }
            other => panic!("{other:?}"),
        }
    }
    assert!(!stub.dir.path().join("argv").exists());
}

#[tokio::test]
async fn oversized_output_is_a_typed_error() {
    let stub = Stub::new("head -c 5000000 /dev/zero");
    assert!(matches!(
        stub.store().list().await,
        Err(ConfigError::OutputTooLarge(n)) if n == 4 << 20
    ));
    let stub = Stub::new("head -c 100000 /dev/zero >&2; exit 1");
    assert!(matches!(
        stub.store().list().await,
        Err(ConfigError::OutputTooLarge(n)) if n == 64 << 10
    ));
}

#[tokio::test]
async fn commands_run_with_profile_env() {
    let stub = Stub::new(&route_get("get_enum.json"));
    stub.store().get("tools.approvalMode").await.unwrap();
    let env = std::fs::read_to_string(stub.dir.path().join("env")).unwrap();
    let agent = stub.profile.agent_dir();
    assert!(
        env.contains(&format!("agent={}\n", agent.display())),
        "{env}"
    );
    assert!(env.contains("config=.rusty-teams-omp\n"), "{env}");
    // Not the caller's cwd: the profile root, so no project `.omp/` leaks in.
    let cwd = std::fs::canonicalize(stub.profile.root()).unwrap();
    assert!(env.contains(&format!("cwd={}\n", cwd.display())), "{env}");
}

#[tokio::test]
async fn with_env_replaces_the_parent_environment() {
    let stub = Stub::new(&route_get("get_enum.json"));
    let store = ConfigStore::with_env(
        OmpBinary {
            path: stub.bin.clone(),
            version: version(),
        },
        stub.profile.clone(),
        vec![
            (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
            (OsString::from("TEAMS_SECRET"), OsString::from("leak")),
            (
                OsString::from("PI_CODING_AGENT_DIR"),
                OsString::from("/real"),
            ),
        ]
        .into_iter(),
    );
    store.get("tools.approvalMode").await.unwrap();
    let env = std::fs::read_to_string(stub.dir.path().join("env")).unwrap();
    assert!(env.contains("teams=\n"), "{env}");
    assert!(!env.contains("/real"), "{env}");
}

#[tokio::test]
async fn value_with_quotes_and_newline_is_passed_as_one_argument() {
    let stub = Stub::new(&route_set(&cat("set_ok.out"), "list.json"));
    let value = "-x \"q\" 'r' $(touch pwned); `id`\nline2 --json  ";
    stub.store().set("searxng.endpoint", value).await.unwrap();
    assert_eq!(
        stub.calls()[0],
        ["config", "set", "--json", "--", "searxng.endpoint", value]
    );
    assert!(!stub.dir.path().join("pwned").exists());
}

#[tokio::test]
async fn reset_returns_the_effective_entry() {
    let body = format!(
        "case \"$2\" in reset) {} ;; get) {} ;; list) {} ;; esac",
        cat("reset.out"),
        cat("get_enum.json"),
        cat("list.json")
    );
    let stub = Stub::new(&body);
    let e = stub.store().reset("tools.approvalMode").await.unwrap();
    assert_eq!(e.key, "tools.approvalMode");
    assert_eq!(e.ty, SettingType::Enum);
    assert_eq!(e.value, Some(serde_json::json!("yolo")));
    assert_eq!(
        stub.calls(),
        vec![
            vec!["config", "reset", "--json", "--", "tools.approvalMode"],
            vec!["config", "get", "--json", "--", "tools.approvalMode"],
            vec!["config", "list", "--json"],
        ]
    );
}

#[tokio::test]
async fn reset_of_a_credential_still_supplied_elsewhere_stays_masked() {
    let body = format!(
        "case \"$2\" in reset) {} ;; get) {} ;; esac",
        cat("reset_cred_env.out"),
        cat("get_cred.json")
    );
    let stub = Stub::new(&body);
    let e = stub.store().reset("searxng.token").await.unwrap();
    assert!(e.redacted);
    assert_eq!(e.value, None);
    assert!(!format!("{e:?}").contains("sek"));
}

#[tokio::test]
async fn missing_binary_is_a_spawn_error() {
    let stub = Stub::new("true");
    let store = ConfigStore::new(
        OmpBinary {
            path: stub.dir.path().join("nope"),
            version: version(),
        },
        stub.profile.clone(),
    );
    assert!(matches!(store.list().await, Err(ConfigError::Spawn(_))));
}

#[tokio::test]
async fn unparsable_output_is_a_parse_error_that_does_not_echo_it() {
    let stub = Stub::new("echo 'not json hunter2'");
    let err = stub.store().get("x").await.unwrap_err();
    assert!(matches!(err, ConfigError::Parse(_)));
    assert!(!format!("{err} {err:?}").contains("hunter2"));
}

#[tokio::test(start_paused = true)]
async fn a_hung_omp_times_out() {
    let stub = Stub::new("exec sleep 30");
    match stub.store().list().await {
        Err(ConfigError::Spawn(e)) => assert_eq!(e.kind(), std::io::ErrorKind::TimedOut),
        other => panic!("{other:?}"),
    }
}

/// Daemons of this profile only, matched the way `daemon.rs` matches them.
fn daemons_of(agent_dir: &std::path::Path) -> usize {
    let want = format!("PI_CODING_AGENT_DIR={}", agent_dir.display());
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| {
            let Ok(cmd) = std::fs::read(entry.path().join("cmdline")) else {
                return false;
            };
            if !cmd
                .split(|b| *b == 0)
                .any(|arg| arg == b"__omp_worker_daemon")
            {
                return false;
            }
            let Ok(env) = std::fs::read(entry.path().join("environ")) else {
                return false;
            };
            env.split(|b| *b == 0).any(|var| var == want.as_bytes())
        })
        .count()
}

/// Real omp, throwaway HOME and profile. Skipped without `OMP_BIN`.
#[tokio::test]
async fn real_omp_round_trip() {
    let Some(bin) = std::env::var_os("OMP_BIN").map(PathBuf::from) else {
        eprintln!("skipped: OMP_BIN is not set");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    for sub in ["home", "xdg/config", "xdg/data", "xdg/cache", "xdg/state"] {
        std::fs::create_dir_all(dir.path().join(sub)).unwrap();
    }
    let profile = ProfileDir::new(dir.path().join("profile"));
    profile.ensure().unwrap();
    let p = dir.path();
    let parent = [
        ("PATH", OsString::from("/usr/bin:/bin")),
        ("HOME", p.join("home").into()),
        ("XDG_CONFIG_HOME", p.join("xdg/config").into()),
        ("XDG_DATA_HOME", p.join("xdg/data").into()),
        ("XDG_CACHE_HOME", p.join("xdg/cache").into()),
        ("XDG_STATE_HOME", p.join("xdg/state").into()),
    ];
    let binary = OmpBinary {
        path: bin,
        version: version(),
    };
    let store = ConfigStore::with_env(
        binary.clone(),
        profile.clone(),
        parent.into_iter().map(|(k, v)| (k.into(), v)),
    );

    let all = store.list().await.unwrap();
    assert!(all.len() > 600, "{}", all.len());
    let mode = store.get("tools.approvalMode").await.unwrap();
    assert_eq!(mode.ty, SettingType::Enum);

    match store.set("tools.approvalMode", "bogus").await {
        Err(ConfigError::Rejected { valid_values, .. }) => {
            assert!(
                valid_values.iter().any(|v| v == "write"),
                "{valid_values:?}"
            )
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        store.set("compaction.enabled", "maybe").await,
        Err(ConfigError::Rejected { .. })
    ));

    let out = store.set("tools.approvalMode", "write").await.unwrap();
    assert_eq!(out.written, Some(serde_json::json!("write")));
    assert_eq!(out.overridden_by, None);
    assert_eq!(
        store.get("tools.approvalMode").await.unwrap().value,
        Some(serde_json::json!("write"))
    );

    // A hostile-looking value lands verbatim (omp trims it).
    let nasty = "-x \"q\" 'r' $(id)\nline2";
    store.set("searxng.endpoint", nasty).await.unwrap();
    assert_eq!(
        store.get("searxng.endpoint").await.unwrap().value,
        Some(serde_json::json!(nasty))
    );

    // An empty string is a valid string value and reads back as such.
    let out = store.set("searxng.endpoint", "").await.unwrap();
    assert_eq!(out.written, Some(serde_json::json!("")));
    assert_eq!(
        store.get("searxng.endpoint").await.unwrap().value,
        Some(serde_json::json!(""))
    );

    // A record-typed credential is masked by get and reset, and a rejected
    // value is not echoed.
    store
        .set("images.urls.credentials", "{\"x\":\"hunter2\"}")
        .await
        .unwrap();
    let rec = store.get("images.urls.credentials").await.unwrap();
    assert!(rec.redacted && rec.value.is_none());
    match store.set("images.urls.credentials", "bad hunter2").await {
        Err(e) => assert!(!format!("{e} {e:?}").contains("hunter2")),
        Ok(_) => panic!("accepted"),
    }
    let rec = store.reset("images.urls.credentials").await.unwrap();
    assert!(rec.value.is_none());

    // A credential is masked in list and get.
    store.set("searxng.token", "hunter2").await.unwrap();
    let tok = store.get("searxng.token").await.unwrap();
    assert!(tok.redacted && tok.value.is_none());
    let listed = store.list().await.unwrap();
    let tok = listed.iter().find(|e| e.key == "searxng.token").unwrap();
    assert!(tok.redacted && tok.value.is_none());

    let reset = store.reset("tools.approvalMode").await.unwrap();
    assert_eq!(reset.value, Some(serde_json::json!("yolo")));
    store.reset("searxng.token").await.unwrap();
    store.reset("searxng.endpoint").await.unwrap();

    // The daemon cleanup every real-omp test owes; config never starts one.
    omp::stop_daemon(&binary, &profile).await.unwrap();
    assert_eq!(
        daemons_of(&profile.agent_dir()),
        0,
        "this profile's omp daemon is still running"
    );
}

#[tokio::test]
async fn an_unreadable_config_yml_is_named_by_its_message_not_the_stack_trace() {
    let stub = Stub::new(&fail_with("list_invalid_config.err"));
    let error = stub.store().list().await.unwrap_err();
    assert!(error.is_invalid_config(), "{error:?}");
    let ConfigError::Rejected { message, .. } = &error else {
        panic!("{error:?}");
    };
    assert!(
        message.starts_with("Settings config is invalid: /profile/agent/config.yml"),
        "{message}"
    );
    let other = Stub::new(&fail_with("get_unknown.err"));
    assert!(!other.store().list().await.unwrap_err().is_invalid_config());
}

#[tokio::test]
async fn list_with_notes_returns_what_omp_warned_on_stderr() {
    let stub = Stub::new(&format!(
        "echo 'warning: ignored retry.maxRetries' >&2; echo >&2; {}",
        cat("list.json")
    ));
    let (entries, notes) = stub.store().list_with_notes().await.unwrap();
    assert_eq!(entries.len(), 708);
    assert_eq!(notes, ["warning: ignored retry.maxRetries"]);
    let quiet = Stub::new(&cat("list.json"));
    assert!(quiet.store().list_with_notes().await.unwrap().1.is_empty());
}
