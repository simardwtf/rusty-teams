//! The model picker over the scripted fake omp, and `models.yml` editing.
//! Run with `cargo test -p omp --features fake-omp --test models`.
#![cfg(feature = "fake-omp")]

use omp::{CustomProvider, ModelRef, ProfileDir, RpcClient, SpawnConfig, models};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");

fn handshake() -> Vec<Value> {
    let text = std::fs::read_to_string(Path::new(FIXTURES).join("startup.jsonl")).unwrap();
    let frames: Vec<Value> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let mut reply = frames.last().unwrap().clone();
    reply["id"] = json!("$negotiate_protocol");
    vec![
        json!({"send": frames[0]}),
        json!({"expect": {"type": "negotiate_protocol", "protocolVersion": 2}}),
        json!({"send": reply}),
    ]
}

async fn spawn(steps: Vec<Value>) -> (tempfile::TempDir, RpcClient) {
    let dir = tempfile::tempdir().unwrap();
    let script: String = handshake()
        .into_iter()
        .chain(steps)
        .map(|s| format!("{s}\n"))
        .collect();
    std::fs::write(dir.path().join("script.jsonl"), script).unwrap();
    let config = SpawnConfig {
        binary: PathBuf::from(env!("CARGO_BIN_EXE_fake_omp")),
        args: vec!["--mode".into(), "rpc-ui".into()],
        env: vec![
            (
                "FAKE_OMP_SCRIPT".into(),
                dir.path().join("script.jsonl").into(),
            ),
            (
                "FAKE_OMP_CAPTURE".into(),
                dir.path().join("capture.jsonl").into(),
            ),
        ],
        cwd: dir.path().to_path_buf(),
        ..SpawnConfig::default()
    };
    let (client, _events) = tokio::time::timeout(Duration::from_secs(20), RpcClient::spawn(config))
        .await
        .unwrap()
        .unwrap();
    (dir, client)
}

fn answer() -> Value {
    json!({"recent": 1, "total": 3, "rows": [
        {"provider": "anthropic", "id": "claude-x", "name": "Claude X",
         "roles": ["default", "smol"], "thinking": ["off", "low", "high"],
         "thinkingLevel": "high", "overContext": false, "current": true},
        {"provider": "llama.cpp", "id": "qwen", "overContext": true},
        {"provider": "broken"}
    ]})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn picker_rows_parse_roles_thinking_and_current() {
    let (dir, client) = spawn(vec![
        json!({"expect": {"type": "get_model_picker", "query": "claude", "limit": 20}, "as": "p"}),
        json!({"reply": "p", "data": answer()}),
        json!({"expect": {"type": "set_model", "provider": "anthropic", "modelId": "claude-x",
                          "thinkingLevel": "low"}, "as": "s"}),
        json!({"reply": "s", "data": {"id": "claude-x"}}),
    ])
    .await;
    let rows = models::model_picker(&client, "claude", 20).await.unwrap();
    assert_eq!(rows.len(), 2, "a row without an id is skipped");
    let first = &rows[0];
    assert_eq!(first.name, "Claude X");
    assert_eq!(first.roles, ["default", "smol"]);
    assert_eq!(first.thinking, ["off", "low", "high"]);
    assert_eq!(first.thinking_level.as_deref(), Some("high"));
    assert!(first.current && !first.over_context);
    let second = &rows[1];
    assert_eq!(second.name, "qwen", "the name falls back to the id");
    assert!(second.roles.is_empty() && second.thinking.is_empty());
    assert!(second.over_context && !second.current);
    assert_eq!(second.thinking_level, None);

    let model = ModelRef {
        provider: "anthropic".into(),
        model_id: "claude-x".into(),
    };
    models::set_model(&client, &model, Some("low"))
        .await
        .unwrap();
    drop(dir);
}

fn provider(name: &str) -> CustomProvider {
    CustomProvider {
        name: name.to_owned(),
        base_url: "http://127.0.0.1:8000/v1".to_owned(),
        api: "openai-completions".to_owned(),
        models: vec!["alpha".to_owned(), "beta".to_owned()],
        key_env: Some("$LAB_KEY".to_owned()),
    }
}

fn read(profile: &ProfileDir) -> String {
    std::fs::read_to_string(profile.agent_dir().join("models.yml")).unwrap()
}

const EXISTING: &str = "\
# my models
fallbackImageCountBudget: 50
providers:
   gateway:
      baseUrl: https://gateway.example.com/v1
      apiKey: GATEWAY_API_KEY
      headers:
         X-Team: platform
      models:
         - id: kept
   lab: # mine
      headers:
         X-Lab: one
      apiKey: OLD_KEY
      models:
         - id: old
      futureKey:
         nested: 1
providerIcons:
   gateway: provider:openai
";

#[test]
fn write_custom_provider_preserves_existing_entries() {
    let root = tempfile::tempdir().unwrap();
    let profile = ProfileDir::new(root.path());
    profile.ensure().unwrap();
    std::fs::write(profile.agent_dir().join("models.yml"), EXISTING).unwrap();

    models::write_custom_provider(&profile, &provider("lab")).unwrap();
    let text = read(&profile);
    // Other providers, unknown root keys, comments, and the provider's own
    // unknown keys are verbatim.
    for kept in [
        "# my models",
        "fallbackImageCountBudget: 50",
        "   gateway:\n      baseUrl: https://gateway.example.com/v1\n      apiKey: GATEWAY_API_KEY\n      headers:\n         X-Team: platform\n      models:\n         - id: kept\n",
        "      headers:\n         X-Lab: one\n",
        "      futureKey:\n         nested: 1\n",
        "providerIcons:\n   gateway: provider:openai\n",
    ] {
        assert!(text.contains(kept), "lost {kept:?} in\n{text}");
    }
    // The owned keys are replaced, not duplicated.
    assert!(
        !text.contains("OLD_KEY") && !text.contains("id: \"old\"") && !text.contains("- id: old")
    );
    assert_eq!(text.matches("apiKey: LAB_KEY").count(), 1, "{text}");
    assert!(text.contains("      baseUrl: \"http://127.0.0.1:8000/v1\""));
    assert!(text.contains("         - id: \"alpha\"") && text.contains("         - id: \"beta\""));

    // A new provider is appended inside `providers`, before the next root key.
    models::write_custom_provider(&profile, &provider("other")).unwrap();
    let text = read(&profile);
    let other = text.find("   other:").expect("other is written");
    assert!(other > text.find("   lab:").unwrap());
    assert!(other < text.find("providerIcons:").unwrap(), "{text}");
    assert!(text.contains("# mine"));

    // A file with no providers gets the block; a keyless endpoint is `auth: none`.
    let fresh = tempfile::tempdir().unwrap();
    let profile = ProfileDir::new(fresh.path());
    let mut keyless = provider("local");
    keyless.key_env = None;
    models::write_custom_provider(&profile, &keyless).unwrap();
    let text = read(&profile);
    assert!(text.starts_with("providers:\n  local:\n"), "{text}");
    assert!(text.contains("auth: none") && !text.contains("apiKey"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(profile.agent_dir().join("models.yml"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let leftovers: Vec<_> = std::fs::read_dir(profile.agent_dir())
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

/// The stand-in key store: one key, for provider `lab` of the profile whose
/// root is named `work`. `READS` counts the lookups.
static READS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
const STORED_KEY: &str = "synthetic-provider-key";

fn key_store(profile: &ProfileDir, provider: &str) -> Option<String> {
    READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    (profile.root().ends_with("work") && provider == "lab").then(|| STORED_KEY.into())
}

/// The environment an omp child of `profile` gets from `parent`.
async fn child_env(
    profile: &ProfileDir,
    parent: &[(std::ffi::OsString, std::ffi::OsString)],
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    let env = profile.child_env(parent.iter().cloned());
    models::inject_provider_keys(profile.clone(), env, key_store).await
}

/// One test, so the lookups of `key_store` are counted without a second
/// test running beside it.
#[tokio::test]
async fn custom_provider_key_is_saved_outside_yaml_and_only_supplies_the_missing_child_variable() {
    use std::ffi::OsString;
    use std::sync::atomic::Ordering;

    let root = tempfile::tempdir().unwrap();
    let profile = ProfileDir::new(root.path().join("work"));
    let other = ProfileDir::new(root.path().join("personal"));
    let mut p = provider("lab");
    p.key_env = Some("SOME_NAME".into());
    let mut stored = None;
    models::write_custom_provider_with_key(&profile, &p, STORED_KEY, |key| {
        stored = Some(key.to_owned());
        Ok(())
    })
    .unwrap();
    assert_eq!(stored.as_deref(), Some(STORED_KEY));
    let yaml = read(&profile);
    assert!(yaml.contains("apiKey: SOME_NAME"));
    assert!(!yaml.contains(STORED_KEY));
    models::write_custom_provider(&other, &p).unwrap();

    assert!(
        child_env(&profile, &[])
            .await
            .contains(&("SOME_NAME".into(), STORED_KEY.into()))
    );
    assert!(
        !child_env(&other, &[])
            .await
            .iter()
            .any(|(name, _)| name == "SOME_NAME")
    );

    // A variable the user set wins, and the key store is not read for it.
    let parent = [(OsString::from("SOME_NAME"), OsString::from("user-key"))];
    let before = READS.load(Ordering::Relaxed);
    let env = child_env(&profile, &parent).await;
    assert_eq!(
        env.iter()
            .filter(|(name, _)| name == "SOME_NAME")
            .collect::<Vec<_>>(),
        [&parent[0]]
    );
    assert_eq!(
        READS.load(Ordering::Relaxed),
        before,
        "the key store was read"
    );

    // A key cannot bring back a variable the profile filters out of the
    // parent's environment: the name is refused before the store is read.
    for name in ["TEAMS_PROFILE_KEY", "OMP_PROFILE", "OMP_AUTH_BROKER_URL"] {
        let mut p = provider("lab");
        p.key_env = Some(name.into());
        models::write_custom_provider(&profile, &p).unwrap();
        let before = READS.load(Ordering::Relaxed);
        let env = child_env(&profile, &[(name.into(), "inherited".into())]).await;
        assert!(!env.iter().any(|(key, _)| key == name), "{name}");
        assert_eq!(READS.load(Ordering::Relaxed), before, "{name}");
    }
}

/// A key entered in the form goes into every omp child under the variable's
/// name. Under a name omp or the runtime already reads it would reach the
/// wrong reader: another provider's endpoint (`OPENAI_API_KEY`), the dynamic
/// loader, the shell. Such a name is refused when a key comes with it, and
/// stays allowed for a variable the user sets themselves.
#[test]
fn a_custom_key_is_refused_under_a_name_omp_or_the_runtime_already_reads() {
    let root = tempfile::tempdir().unwrap();
    let profile = ProfileDir::new(root.path());
    profile.ensure().unwrap();
    std::fs::write(profile.agent_dir().join("models.yml"), EXISTING).unwrap();
    for name in [
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "AWS_SECRET_ACCESS_KEY",
        "LD_PRELOAD",
        "BASH_ENV",
        "PATH",
        "NODE_OPTIONS",
        "PI_SMOL_MODEL",
        "RUSTY_TEAMS_OMP_TREE",
        "GITHUB_TOKEN",
        "GH_TOKEN",
        "DEEPSEEK_API_KEY",
        "MOONSHOT_API_KEY",
    ] {
        assert!(models::reserved_variable(name), "{name}");
        let mut p = provider("lab");
        p.key_env = Some(name.into());
        let error = models::write_custom_provider_with_key(&profile, &p, "synthetic-key", |_| {
            panic!("a refused name must not reach the key store")
        })
        .unwrap_err();
        assert!(error.to_string().contains(name), "{error}");
        assert_eq!(read(&profile), EXISTING, "{name}");
    }
    for name in [
        "SOME_NAME",
        "MY_GATEWAY_API_KEY",
        "RUSTY_TEAMS_OMP_KEY_0A1B",
    ] {
        assert!(!models::reserved_variable(name), "{name}");
        let mut p = provider("lab");
        p.key_env = Some(name.into());
        models::write_custom_provider_with_key(&profile, &p, "synthetic-key", |_| Ok(())).unwrap();
    }
    // Without a key the app injects nothing: the variable is the user's own.
    let mut p = provider("lab");
    p.key_env = Some("OPENAI_API_KEY".into());
    models::write_custom_provider(&profile, &p).unwrap();
}

/// A `models.yml` written before that check, or by hand, may still name
/// such a variable: no stored key is put under it.
#[tokio::test]
async fn a_stored_key_is_never_injected_under_a_reserved_name() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static READ: AtomicBool = AtomicBool::new(false);
    fn store(_: &ProfileDir, _: &str) -> Option<String> {
        READ.store(true, Ordering::Relaxed);
        Some("synthetic-provider-key".into())
    }

    let root = tempfile::tempdir().unwrap();
    let profile = ProfileDir::new(root.path());
    let mut p = provider("lab");
    p.key_env = Some("OPENAI_API_KEY".into());
    models::write_custom_provider(&profile, &p).unwrap();
    let parent = vec![("PATH".into(), "/usr/bin".into())];
    let env = models::inject_provider_keys(profile, parent.clone(), store).await;
    assert_eq!(env, parent);
    assert!(!READ.load(Ordering::Relaxed), "the key store was read");
}

/// A locked OS keyring answers only once the user does. A start waits
/// [`models::KEY_LOOKUP_TIMEOUT`] for it and then goes on without the key,
/// so sessions that never use the provider are not held up.
#[tokio::test]
async fn a_key_store_that_does_not_answer_holds_a_start_only_briefly() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static UNLOCKED: AtomicBool = AtomicBool::new(false);
    fn locked(_: &ProfileDir, _: &str) -> Option<String> {
        while !UNLOCKED.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(10));
        }
        Some("synthetic-provider-key".into())
    }

    let root = tempfile::tempdir().unwrap();
    let profile = ProfileDir::new(root.path());
    let mut p = provider("lab");
    p.key_env = Some("SOME_NAME".into());
    models::write_custom_provider(&profile, &p).unwrap();
    let parent = vec![("PATH".into(), "/usr/bin".into())];

    let started = std::time::Instant::now();
    let env = models::inject_provider_keys(profile.clone(), parent.clone(), locked).await;
    let waited = started.elapsed();
    // Lets the lookup's thread end, or the runtime waits for it.
    UNLOCKED.store(true, Ordering::Relaxed);

    assert_eq!(env, parent, "the start goes on with what it had");
    assert!(waited >= models::KEY_LOOKUP_TIMEOUT, "{waited:?}");
    assert!(waited < models::KEY_LOOKUP_TIMEOUT * 4, "{waited:?}");
    // The store answers now: a later start gets the key.
    let env = models::inject_provider_keys(profile, parent, locked).await;
    assert!(env.contains(&("SOME_NAME".into(), "synthetic-provider-key".into())));
}

#[test]
fn failing_key_store_does_not_publish_provider_configuration() {
    let root = tempfile::tempdir().unwrap();
    let profile = ProfileDir::new(root.path());
    profile.ensure().unwrap();
    std::fs::write(profile.agent_dir().join("models.yml"), EXISTING).unwrap();
    assert!(
        models::write_custom_provider_with_key(&profile, &provider("lab"), "synthetic-key", |_| {
            Err(std::io::Error::other("keyring unavailable"))
        })
        .is_err()
    );
    assert_eq!(read(&profile), EXISTING);
}

#[test]
fn write_custom_provider_rejects_api_key_literals() {
    let root = tempfile::tempdir().unwrap();
    let profile = ProfileDir::new(root.path());
    profile.ensure().unwrap();
    std::fs::write(profile.agent_dir().join("models.yml"), EXISTING).unwrap();

    for literal in [
        "sk-live-AbCdEf123456",
        "sk_proj_abc",
        "hunter2",
        "Bearer abc",
        "$lower",
        "",
        "KEY\nINJECT: 1",
    ] {
        let mut p = provider("lab");
        p.key_env = Some(literal.to_owned());
        let error = models::write_custom_provider(&profile, &p).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{literal}");
        assert!(
            !error.to_string().contains("hunter2") && !error.to_string().contains("AbCdEf"),
            "the error must not echo the value"
        );
    }
    assert_eq!(
        read(&profile),
        EXISTING,
        "a refused write leaves the file alone"
    );

    let mut p = provider("lab");
    p.base_url = "https://user:pass@example.com/v1".to_owned();
    assert!(models::write_custom_provider(&profile, &p).is_err());
    p.base_url = "https://example.com/v1?key=abc".to_owned();
    assert!(models::write_custom_provider(&profile, &p).is_err());

    // Both spellings of a reference are accepted.
    for ok in ["LAB_KEY", "$LAB_KEY"] {
        let mut p = provider("lab");
        p.key_env = Some(ok.to_owned());
        models::write_custom_provider(&profile, &p).unwrap();
        assert!(read(&profile).contains("apiKey: LAB_KEY\n"));
    }
}

/// `OMP_BIN` names a real omp: it loads what `write_custom_provider` wrote,
/// in a throwaway HOME and profile (never the real `~/.omp`).
#[test]
fn real_omp_loads_the_written_provider() {
    let Some(bin) = std::env::var_os("OMP_BIN") else {
        eprintln!("OMP_BIN is not set; skipping");
        return;
    };
    let home = tempfile::tempdir().unwrap();
    let profile = ProfileDir::new(home.path().join("profile"));
    profile.ensure().unwrap();
    std::fs::write(
        profile.agent_dir().join("models.yml"),
        "providers:\n   other:\n      baseUrl: https://other.example.com/v1\n      api: openai-completions\n      auth: none\n      models:\n         - id: kept\n",
    )
    .unwrap();
    let mut p = provider("lab");
    p.key_env = None;
    models::write_custom_provider(&profile, &p).unwrap();
    let mut env: Vec<_> = profile.child_env(std::env::vars_os());
    env.retain(|(k, _)| k != "HOME");
    env.push(("HOME".into(), home.path().into()));
    let out = std::process::Command::new(bin)
        .args(["models", "--json"])
        .env_clear()
        .envs(env)
        .current_dir(home.path())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stderr.contains("validation failed"), "{stderr}");
    for id in ["alpha", "beta", "kept"] {
        assert!(stdout.contains(id), "omp lists {id}: {stdout}");
    }
}
