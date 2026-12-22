//! Provider login against the scripted fake omp (`src/bin/fake_omp.rs`) and,
//! when `OMP_BIN` names a real omp, against that binary in a throwaway HOME.
//! Run with `cargo test -p omp --features fake-omp --test login`. The real
//! tests need nothing else on the machine: their profile's model is the stub
//! provider, or none at all where a test says so.
#![cfg(all(feature = "fake-omp", unix))]

#[path = "support/stub_provider.rs"]
mod stub_provider;

use omp::login::{self, LoginError, LoginOptions, SecretString};
use omp::{OmpBinary, ProfileDir, Version};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

const KEY: &str = "sk-test-hunter2-AbCdEf123456";
const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");

fn version() -> Version {
    Version {
        major: 19,
        minor: 7,
        patch: 1,
    }
}

struct Fake {
    root: tempfile::TempDir,
}

impl Fake {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("agent/fake")).unwrap();
        Self { root }
    }

    fn dir(&self) -> PathBuf {
        self.root.path().join("agent/fake")
    }

    fn binary(&self) -> OmpBinary {
        OmpBinary {
            path: PathBuf::from(env!("CARGO_BIN_EXE_fake_omp")),
            version: version(),
        }
    }

    fn profile(&self) -> ProfileDir {
        ProfileDir::new(self.root.path())
    }

    fn login_spec(&self, spec: Value) {
        std::fs::write(self.dir().join("login.json"), spec.to_string()).unwrap();
    }

    fn script(&self, steps: Vec<Value>) {
        let text: String = steps.iter().map(|s| format!("{s}\n")).collect();
        std::fs::write(self.dir().join("script.jsonl"), text).unwrap();
    }

    fn record(&self) -> Value {
        let text = std::fs::read_to_string(self.dir().join("login.record.json"))
            .expect("the fake wrote no login record");
        serde_json::from_str(&text).unwrap()
    }

    fn opts(&self, timeout: Duration) -> LoginOptions {
        LoginOptions {
            timeout,
            parent_env: vec![("FAKE_PARENT".into(), "present".into())],
        }
    }

    fn captured_pid(&self) -> u32 {
        let text = std::fs::read_to_string(self.dir().join("capture.jsonl")).unwrap();
        let first: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        first["pid"].as_u64().unwrap() as u32
    }
}

fn fixture(name: &str) -> Vec<Value> {
    std::fs::read_to_string(Path::new(FIXTURES).join(name))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn handshake() -> Vec<Value> {
    let startup = fixture("startup.jsonl");
    let mut reply = startup.last().unwrap().clone();
    reply["id"] = json!("$negotiate_protocol");
    vec![
        json!({"send": startup[0]}),
        json!({"expect": {"type": "negotiate_protocol", "protocolVersion": 2}}),
        json!({"send": reply}),
    ]
}

fn steps(extra: Vec<Value>) -> Vec<Value> {
    let mut all = handshake();
    all.extend(extra);
    all
}

fn secret(key: &str) -> SecretString {
    SecretString::new(key.to_owned())
}

fn alive(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => {
            stat.rsplit_once(')')
                .and_then(|(_, rest)| rest.trim_start().chars().next())
                != Some('Z')
        }
        Err(_) => false,
    }
}

const SHORT: Duration = Duration::from_secs(20);

#[tokio::test]
async fn key_goes_to_stdin_only() {
    let fake = Fake::new();
    fake.login_spec(json!({}));
    login::login_with_key_opts(
        &fake.binary(),
        &fake.profile(),
        "deepseek",
        secret(KEY),
        &fake.opts(SHORT),
    )
    .await
    .unwrap();

    let record = fake.record();
    assert_eq!(record["stdin"], KEY, "the key must arrive on stdin");
    assert_eq!(record["argv"], json!(["login", "deepseek"]));
    for arg in record["argv"].as_array().unwrap() {
        assert!(!arg.as_str().unwrap().contains("hunter2"));
    }
    let env = record["env"].as_array().unwrap();
    for var in env {
        let var = var.as_str().unwrap();
        assert!(!var.contains("hunter2"), "key in the child's env: {var}");
        assert!(!var.contains("AbCdEf"), "key in the child's env: {var}");
    }
    let has = |name: &str| env.iter().any(|v| v.as_str().unwrap().starts_with(name));
    assert!(has("PI_CODING_AGENT_DIR="), "profile env missing");
    assert!(
        env.iter().any(|v| v == "PI_CONFIG_DIR=.rusty-teams-omp"),
        "config root missing"
    );
    assert!(has("FAKE_PARENT="), "parent env is the base of the child's");
}

#[tokio::test]
async fn debug_and_error_output_never_contain_the_key() {
    let fake = Fake::new();
    // omp echoes the key whole, and in the `****<last4>` form it masks with.
    fake.login_spec(json!({
        "outcome": "reject",
        "reject_line": "Login failed: validation failed (401): key {key} / {masked} invalid"
    }));
    let err = login::login_with_key_opts(
        &fake.binary(),
        &fake.profile(),
        "deepseek",
        secret(KEY),
        &fake.opts(SHORT),
    )
    .await
    .unwrap_err();
    for shown in [format!("{err}"), format!("{err:?}")] {
        for part in [KEY, "hunter2", "AbCdEf123456", "3456"] {
            assert!(!shown.contains(part), "{part:?} leaked in {shown:?}");
        }
    }
    // The spawn error path carries no key either.
    let missing = OmpBinary {
        path: PathBuf::from("/nonexistent/omp"),
        version: version(),
    };
    let err = login::login_with_key_opts(
        &missing,
        &fake.profile(),
        "deepseek",
        secret(KEY),
        &fake.opts(SHORT),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, LoginError::Spawn(_)));
    assert!(!format!("{err} {err:?}").contains("hunter2"));
}

#[tokio::test]
async fn rejected_login_reports_stderr_last_line_without_the_key() {
    let fake = Fake::new();
    fake.login_spec(json!({
        "outcome": "reject",
        "reject_line": "Login failed: deepseek API key validation failed (401): Your api key: {masked} is invalid"
    }));
    let err = login::login_with_key_opts(
        &fake.binary(),
        &fake.profile(),
        "deepseek",
        secret(KEY),
        &fake.opts(SHORT),
    )
    .await
    .unwrap_err();
    let LoginError::Rejected(message) = err else {
        panic!("expected Rejected, got {err:?}");
    };
    assert!(message.contains("Login failed"), "{message}");
    assert!(message.contains("validation failed (401)"), "{message}");
    assert!(message.contains("is invalid"), "{message}");
    assert!(!message.contains("3456"), "masked tail leaked: {message}");
    assert!(!message.contains("hunter2"), "{message}");
}

#[tokio::test]
async fn a_second_prompt_is_unsupported() {
    let fake = Fake::new();
    fake.login_spec(json!({"second_prompt": true}));
    let err = login::login_with_key_opts(
        &fake.binary(),
        &fake.profile(),
        "cloudflare-ai-gateway",
        secret(KEY),
        &fake.opts(SHORT),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, LoginError::UnsupportedKeyPrompt), "{err:?}");
}

#[tokio::test]
async fn a_provider_id_that_could_pass_as_an_option_is_refused_without_spawning() {
    let fake = Fake::new();
    for bad in ["--api-key=x", "-h", "", "a b", "x\0y"] {
        let err = login::login_with_key_opts(
            &fake.binary(),
            &fake.profile(),
            bad,
            secret(KEY),
            &fake.opts(SHORT),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, LoginError::Rejected(_)), "{bad:?}: {err:?}");
    }
    assert!(!fake.dir().join("login.record.json").exists());
}

#[tokio::test]
async fn key_login_kills_the_child_on_timeout() {
    let fake = Fake::new();
    fake.login_spec(json!({"hang": true}));
    let started = std::time::Instant::now();
    let err = login::login_with_key_opts(
        &fake.binary(),
        &fake.profile(),
        "deepseek",
        secret(KEY),
        &fake.opts(Duration::from_millis(800)),
    )
    .await
    .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(10));
    let LoginError::Rejected(message) = err else {
        panic!("expected Rejected, got {err:?}");
    };
    assert!(message.contains("timed out"), "{message}");
    let pid = fake.record()["pid"].as_u64().unwrap() as u32;
    assert!(!alive(pid), "the login child outlived its timeout");
}

#[tokio::test]
async fn oauth_forwards_open_url_to_the_callback_and_resolves_on_success() {
    let fake = Fake::new();
    fake.script(steps(vec![
        json!({"expect": {"type": "login", "providerId": "anthropic"}}),
        json!({"send": {"type": "extension_ui_request", "id": "u1", "method": "open_url",
            "url": "https://auth.example/authorize?x=1", "launchUrl": "http://localhost:54545/launch",
            "instructions": "sign in"}}),
        json!({"reply": "login", "data": {}}),
    ]));
    let urls = Mutex::new(Vec::new());
    login::login_oauth_opts(
        &fake.binary(),
        &fake.profile(),
        "anthropic",
        |url, launch| {
            urls.lock()
                .unwrap()
                .push((url.to_owned(), launch.map(str::to_owned)))
        },
        &fake.opts(SHORT),
    )
    .await
    .unwrap();
    assert_eq!(
        *urls.lock().unwrap(),
        [(
            "https://auth.example/authorize?x=1".to_owned(),
            Some("http://localhost:54545/launch".to_owned())
        )]
    );

    let capture = std::fs::read_to_string(fake.dir().join("capture.jsonl")).unwrap();
    let start: Value = serde_json::from_str(capture.lines().next().unwrap()).unwrap();
    let argv: Vec<&str> = start["argv"]
        .as_array()
        .unwrap()
        .iter()
        .skip(1)
        .map(|a| a.as_str().unwrap())
        .collect();
    assert!(
        argv.windows(2).any(|w| w == ["--mode", "rpc-ui"]),
        "{argv:?}"
    );
    let env = start["env"].as_array().unwrap();
    assert!(env.iter().any(|v| v == "PI_CODING_AGENT_DIR"));
    assert!(env.iter().any(|v| v == "PI_CONFIG_DIR"));
    assert!(
        !alive(fake.captured_pid()),
        "the rpc child was left running"
    );
}

#[tokio::test]
async fn oauth_failure_is_reported_as_rejected() {
    let fake = Fake::new();
    fake.script(steps(vec![
        json!({"expect": {"type": "login"}}),
        json!({"reply": "login", "error": "Login cancelled by the provider"}),
    ]));
    let err = login::login_oauth_opts(
        &fake.binary(),
        &fake.profile(),
        "anthropic",
        |_, _| {},
        &fake.opts(SHORT),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&err, LoginError::Rejected(m) if m.contains("cancelled by the provider")),
        "{err:?}"
    );
}

async fn oauth_with_script(fake: &Fake, extra: Vec<Value>) -> LoginError {
    fake.script(steps(extra));
    login::login_oauth_opts(
        &fake.binary(),
        &fake.profile(),
        "deepseek",
        |_, _| {},
        &fake.opts(SHORT),
    )
    .await
    .unwrap_err()
}

#[tokio::test]
async fn secret_prompt_over_rpc_is_reported_as_unsupported_key_prompt() {
    // omp's own refusal of a prompt it marks `secret: true`.
    let fake = Fake::new();
    let err = oauth_with_script(
        &fake,
        vec![
            json!({"expect": {"type": "login"}}),
            json!({"reply": "login", "error": "Provider 'deepseek' requires secret input, which is not supported in RPC mode. Use the terminal UI to log in."}),
        ],
    )
    .await;
    assert!(matches!(err, LoginError::UnsupportedKeyPrompt), "{err:?}");

    // omp 19.7.1 sends the API-key prompt of key providers as a plain `input`
    // (no `secret` flag), titled "Paste your ... API key": refuse it too, and
    // cancel the dialog so omp is not left waiting.
    let fake = Fake::new();
    let err = oauth_with_script(
        &fake,
        vec![
            json!({"expect": {"type": "login"}}),
            json!({"send": {"type": "extension_ui_request", "id": "k1", "method": "input",
                "title": "Paste your DeepSeek API key", "placeholder": "sk-..."}}),
            json!({"expect": {"type": "extension_ui_response", "id": "k1", "cancelled": true}}),
            json!({"reply": "login", "error": "cancelled"}),
        ],
    )
    .await;
    assert!(matches!(err, LoginError::UnsupportedKeyPrompt), "{err:?}");

    // An input explicitly flagged secret.
    let fake = Fake::new();
    let err = oauth_with_script(
        &fake,
        vec![
            json!({"expect": {"type": "login"}}),
            json!({"send": {"type": "extension_ui_request", "id": "k2", "method": "input",
                "title": "Enter the code", "secret": true}}),
            json!({"expect": {"type": "extension_ui_response", "id": "k2", "cancelled": true}}),
            json!({"reply": "login", "error": "cancelled"}),
        ],
    )
    .await;
    assert!(matches!(err, LoginError::UnsupportedKeyPrompt), "{err:?}");
}

#[tokio::test]
async fn a_non_secret_input_prompt_is_a_typed_error_and_is_cancelled() {
    let fake = Fake::new();
    let err = oauth_with_script(
        &fake,
        vec![
            json!({"expect": {"type": "login"}}),
            json!({"send": {"type": "extension_ui_request", "id": "i1", "method": "input",
                "title": "Enter your Snowflake account identifier"}}),
            json!({"expect": {"type": "extension_ui_response", "id": "i1", "cancelled": true}}),
            json!({"reply": "login", "error": "cancelled"}),
        ],
    )
    .await;
    assert!(
        matches!(&err, LoginError::InputRequired(t) if t.contains("Snowflake")),
        "{err:?}"
    );
}

#[tokio::test]
async fn oauth_login_kills_the_child_on_timeout() {
    let fake = Fake::new();
    fake.script(steps(vec![
        json!({"expect": {"type": "login"}}),
        json!({"sleep_ms": 30000}),
    ]));
    let started = std::time::Instant::now();
    let err = login::login_oauth_opts(
        &fake.binary(),
        &fake.profile(),
        "anthropic",
        |_, _| {},
        &fake.opts(Duration::from_millis(800)),
    )
    .await
    .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(
        matches!(&err, LoginError::Rejected(m) if m.contains("timed out")),
        "{err:?}"
    );
    assert!(
        !alive(fake.captured_pid()),
        "the rpc child outlived the timeout"
    );
}

#[tokio::test]
async fn providers_and_logout_use_the_rpc_commands() {
    use omp::{RpcClient, SpawnConfig};
    let fake = Fake::new();
    fake.script(steps(vec![
        json!({"expect": {"type": "get_login_providers"}}),
        json!({"reply": "get_login_providers", "data": {"providers": [
            {"id": "google", "name": "Gemini API key", "available": true, "authenticated": true},
            {"id": "anthropic", "name": "Anthropic", "available": true, "authenticated": false}
        ]}}),
        json!({"expect": {"type": "get_logout_accounts", "providerId": "google"}}),
        json!({"reply": "get_logout_accounts", "data": {"accounts": [
            {"credentialId": 7, "provider": "google", "label": "API key #7",
             "detail": "stored API key #7", "type": "api_key", "active": true}
        ]}}),
        json!({"expect": {"type": "logout", "providerId": "google", "credentialId": 7}}),
        json!({"reply": "logout", "data": {}}),
    ]));
    let (client, _events) = RpcClient::spawn(SpawnConfig {
        binary: PathBuf::from(env!("CARGO_BIN_EXE_fake_omp")),
        args: vec!["--mode".into(), "rpc-ui".into()],
        env: fake
            .profile()
            .child_env(std::iter::empty::<(std::ffi::OsString, std::ffi::OsString)>()),
        cwd: fake.root.path().to_path_buf(),
        ..SpawnConfig::default()
    })
    .await
    .unwrap();
    let providers = login::providers(&client).await.unwrap();
    assert_eq!(providers.len(), 2);
    assert_eq!(providers[0].id, "google");
    assert_eq!(providers[0].name, "Gemini API key");
    assert!(providers[0].available && providers[0].authenticated);
    assert!(!providers[1].authenticated);

    let accounts = login::logout_accounts(&client, "google").await.unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].credential_id, 7);
    assert_eq!(accounts[0].label, "API key #7");
    login::logout(&client, "google", accounts[0].credential_id)
        .await
        .unwrap();
    client.close(Duration::from_secs(1)).await;
}

#[test]
fn secret_string_exposes_its_value() {
    assert_eq!(secret(KEY).expose(), KEY);
}

/// What the fake wrote to `login.record.json`: `None` when it never read a
/// line (no record, or a null `stdin`).
fn stdin_seen(fake: &Fake) -> Option<String> {
    let text = std::fs::read_to_string(fake.dir().join("login.record.json")).ok()?;
    let record: Value = serde_json::from_str(&text).unwrap();
    record["stdin"].as_str().map(str::to_owned)
}

async fn key_login(fake: &Fake, provider: &str) -> Result<(), LoginError> {
    login::login_with_key_opts(
        &fake.binary(),
        &fake.profile(),
        provider,
        secret(KEY),
        &fake.opts(SHORT),
    )
    .await
}

#[tokio::test]
async fn the_key_is_written_only_after_the_prompt_is_up() {
    // The fake drops whatever reaches stdin before it prints its prompt, as
    // omp does, so an early write would end in "stdin closed".
    let fake = Fake::new();
    fake.login_spec(json!({}));
    key_login(&fake, "deepseek").await.unwrap();
    assert_eq!(stdin_seen(&fake).as_deref(), Some(KEY));
}

#[tokio::test]
async fn a_prompt_for_another_field_never_receives_the_key() {
    for prompt in [
        "Paste your Account ID: ",
        "Enter your Snowflake account identifier or URL (myorg-myaccount): ",
        "Paste the authorization code: ",
    ] {
        let fake = Fake::new();
        fake.login_spec(json!({ "prompt": prompt }));
        let err = key_login(&fake, "cloudflare-ai-gateway").await.unwrap_err();
        assert!(
            matches!(err, LoginError::UnsupportedKeyPrompt),
            "{prompt}: {err:?}"
        );
        assert_eq!(stdin_seen(&fake), None, "the key reached {prompt:?}");
    }
}

#[tokio::test]
async fn a_banner_ending_in_a_colon_is_not_the_prompt() {
    let fake = Fake::new();
    fake.login_spec(json!({"split_banner": true}));
    key_login(&fake, "deepseek").await.unwrap();
    let record: Value = serde_json::from_str(
        &std::fs::read_to_string(fake.dir().join("login.record.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(record["stdin"], KEY);
    assert!(record["prompt"].as_str().unwrap().starts_with("Paste your"));
}

#[tokio::test]
async fn a_mixed_case_key_prompt_is_accepted() {
    let fake = Fake::new();
    fake.login_spec(json!({"prompt": "PASTE your Gemini Api Key (AIza...): "}));
    key_login(&fake, "google").await.unwrap();
    assert_eq!(stdin_seen(&fake).as_deref(), Some(KEY));
}

#[tokio::test]
async fn oauth_passes_only_web_urls_to_the_callback() {
    let fake = Fake::new();
    fake.script(steps(vec![
        json!({"expect": {"type": "login"}}),
        json!({"send": {"type": "extension_ui_request", "id": "u1", "method": "open_url",
            "url": "javascript:alert(1)"}}),
        json!({"send": {"type": "extension_ui_request", "id": "u2", "method": "open_url",
            "url": "file:///etc/passwd", "launchUrl": "http://localhost:1/launch"}}),
        json!({"send": {"type": "extension_ui_request", "id": "u3", "method": "open_url",
            "url": "HTTPS://auth.example/a", "launchUrl": "ms-settings:x"}}),
        json!({"reply": "login", "data": {}}),
    ]));
    let urls = Mutex::new(Vec::new());
    login::login_oauth_opts(
        &fake.binary(),
        &fake.profile(),
        "anthropic",
        |url, launch| {
            urls.lock()
                .unwrap()
                .push((url.to_owned(), launch.map(str::to_owned)))
        },
        &fake.opts(SHORT),
    )
    .await
    .unwrap();
    assert_eq!(
        *urls.lock().unwrap(),
        [("HTTPS://auth.example/a".to_owned(), None)]
    );
}

// ---- a profile without a model -------------------------------------------

/// The fake's RPC child ends as omp 19.8.1 does when it has no model.
fn no_model_script(fake: &Fake) {
    fake.script(vec![
        json!({"stderr": "No default model selected. Use /login, set an API key environment variable, or select a local model with /model or --model."}),
        json!({"stderr": ""}),
        json!({"stderr": "Set an API key environment variable:"}),
        json!({"exit": 1}),
    ]);
}

/// `(url, launch_url, opened)` of every page a browser login reported.
type Pages = Mutex<Vec<(String, Option<String>, bool)>>;

async fn browser_login(
    fake: &Fake,
    provider: &str,
    pages: &Pages,
    timeout: Duration,
) -> Result<(), LoginError> {
    login::login_browser_opts(
        &fake.binary(),
        &fake.profile(),
        provider,
        |page| {
            pages.lock().unwrap().push((
                page.url.to_owned(),
                page.launch_url.map(str::to_owned),
                page.opened,
            ))
        },
        &fake.opts(timeout),
    )
    .await
}

#[tokio::test]
async fn oauth_over_rpc_names_a_profile_without_a_model() {
    let fake = Fake::new();
    no_model_script(&fake);
    let err = login::login_oauth_opts(
        &fake.binary(),
        &fake.profile(),
        "anthropic",
        |_, _| {},
        &fake.opts(SHORT),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, LoginError::NoModel), "{err:?}");
}

#[tokio::test]
async fn browser_login_without_a_model_runs_omp_login_and_reports_the_page_as_opened() {
    let fake = Fake::new();
    no_model_script(&fake);
    fake.login_spec(json!({"browser": {
        "url": "https://auth.example/authorize?client_id=x&state=y",
        "launch": "http://localhost:54545/launch",
        "instructions": "Complete login in your browser.",
    }}));
    let pages = Pages::default();
    browser_login(&fake, "anthropic", &pages, SHORT)
        .await
        .unwrap();
    assert_eq!(
        *pages.lock().unwrap(),
        [(
            "https://auth.example/authorize?client_id=x&state=y".to_owned(),
            Some("http://localhost:54545/launch".to_owned()),
            true
        )]
    );

    let record = fake.record();
    assert_eq!(record["argv"], json!(["login", "anthropic"]));
    assert!(
        record["stdin"].is_null(),
        "something was typed into omp login: {record}"
    );
    let env = record["env"].as_array().unwrap();
    let has = |name: &str| env.iter().any(|v| v.as_str().unwrap().starts_with(name));
    assert!(has("PI_CODING_AGENT_DIR="), "profile env missing");
    assert!(
        env.iter().any(|v| v == "PI_CONFIG_DIR=.rusty-teams-omp"),
        "config root missing"
    );
    assert!(has("FAKE_PARENT="), "parent env is the base of the child's");
    let pid = record["pid"].as_u64().unwrap() as u32;
    assert!(!alive(pid), "the login child was left running");
}

#[tokio::test]
async fn browser_login_with_a_model_stays_on_rpc_and_leaves_the_page_to_the_caller() {
    let fake = Fake::new();
    fake.script(steps(vec![
        json!({"expect": {"type": "login", "providerId": "anthropic"}}),
        json!({"send": {"type": "extension_ui_request", "id": "u1", "method": "open_url",
            "url": "https://auth.example/authorize?x=1", "launchUrl": "http://localhost:54545/launch"}}),
        json!({"reply": "login", "data": {}}),
    ]));
    // Would answer `omp login`, if it ran.
    fake.login_spec(json!({"browser": {}}));
    let pages = Pages::default();
    browser_login(&fake, "anthropic", &pages, SHORT)
        .await
        .unwrap();
    assert_eq!(
        *pages.lock().unwrap(),
        [(
            "https://auth.example/authorize?x=1".to_owned(),
            Some("http://localhost:54545/launch".to_owned()),
            false
        )]
    );
    assert!(
        !fake.dir().join("login.record.json").exists(),
        "omp login ran although omp's RPC mode started"
    );
}

#[tokio::test]
async fn terminal_browser_login_reports_a_question_asked_before_the_page() {
    let fake = Fake::new();
    no_model_script(&fake);
    fake.login_spec(json!({"browser": {
        "ask_first": "GitHub Enterprise URL/domain (blank for github.com) (company.ghe.com): "
    }}));
    let pages = Pages::default();
    let err = browser_login(&fake, "github-copilot", &pages, SHORT)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, LoginError::InputRequired(t) if t.contains("GitHub Enterprise")),
        "{err:?}"
    );
    assert!(pages.lock().unwrap().is_empty());
    let record = fake.record();
    assert!(record["stdin"].is_null(), "the question was answered");
    assert!(!alive(record["pid"].as_u64().unwrap() as u32));
}

#[tokio::test]
async fn terminal_browser_login_never_types_into_a_key_prompt() {
    let fake = Fake::new();
    no_model_script(&fake);
    // A key provider: the page where the key is made, then the key prompt.
    fake.login_spec(json!({}));
    let pages = Pages::default();
    let err = browser_login(&fake, "deepseek", &pages, SHORT)
        .await
        .unwrap_err();
    assert!(matches!(err, LoginError::UnsupportedKeyPrompt), "{err:?}");
    assert_eq!(
        *pages.lock().unwrap(),
        [("https://example.invalid/keys".to_owned(), None, true)]
    );
    assert_eq!(stdin_seen(&fake), None);
}

#[tokio::test]
async fn terminal_browser_login_failure_is_omps_last_line() {
    let fake = Fake::new();
    no_model_script(&fake);
    fake.login_spec(json!({"browser": {
        "outcome": "reject",
        "reject_line": "Login failed: access was denied"
    }}));
    let pages = Pages::default();
    let err = browser_login(&fake, "anthropic", &pages, SHORT)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, LoginError::Rejected(m) if m == "Login failed: access was denied"),
        "{err:?}"
    );
    assert_eq!(pages.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn terminal_browser_login_is_killed_on_timeout() {
    let fake = Fake::new();
    no_model_script(&fake);
    fake.login_spec(json!({"browser": {"hang": true}}));
    let pages = Pages::default();
    let started = std::time::Instant::now();
    let err = browser_login(&fake, "anthropic", &pages, Duration::from_millis(1500))
        .await
        .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(
        matches!(&err, LoginError::Rejected(m) if m.contains("timed out")),
        "{err:?}"
    );
    assert_eq!(
        pages.lock().unwrap().len(),
        1,
        "the page came before the wait"
    );
    let pid = fake.record()["pid"].as_u64().unwrap() as u32;
    assert!(!alive(pid), "the login child outlived its timeout");
}

/// `omp login` hands the page to the system's opener, and a browser that
/// was not running starts below it. A sign-in that is cancelled (here: its
/// wait ran out) ends omp's login and leaves that browser, with whatever the
/// user opened in it since, alone.
#[tokio::test]
async fn a_cancelled_browser_login_leaves_the_browser_it_opened_running() {
    let fake = Fake::new();
    no_model_script(&fake);
    let pid_file = fake.dir().join("browser.pid");
    fake.login_spec(json!({"browser": {"hang": true, "browser_pid_file": pid_file}}));
    let pages = Pages::default();
    let err = browser_login(&fake, "anthropic", &pages, Duration::from_millis(1500))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, LoginError::Rejected(m) if m.contains("timed out")),
        "{err:?}"
    );
    let login = fake.record()["pid"].as_u64().unwrap() as u32;
    let browser: u32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // Time for a signal to arrive.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let survived = alive(browser);
    let _ = std::process::Command::new("kill")
        .args(["-KILL", &browser.to_string()])
        .status();
    assert!(!alive(login), "the login child outlived its timeout");
    assert!(survived, "the cancelled sign-in killed the browser");
}

#[tokio::test]
async fn styled_output_of_omp_login_is_read_like_plain_output() {
    let fake = Fake::new();
    no_model_script(&fake);
    fake.login_spec(json!({"browser": {
        "styled": true,
        "url": "https://auth.example/authorize?client_id=x",
        "launch": "http://localhost:54545/launch",
        "instructions": "Complete login in your browser.",
    }}));
    let pages = Pages::default();
    browser_login(&fake, "anthropic", &pages, SHORT)
        .await
        .unwrap();
    assert_eq!(
        *pages.lock().unwrap(),
        [(
            "https://auth.example/authorize?client_id=x".to_owned(),
            Some("http://localhost:54545/launch".to_owned()),
            true
        )]
    );
    assert!(fake.record()["stdin"].is_null());
}

#[tokio::test]
async fn a_styled_question_is_reported_without_its_codes_and_within_the_cap() {
    let fake = Fake::new();
    no_model_script(&fake);
    let long = "x".repeat(2000);
    fake.login_spec(json!({"browser": {
        "styled": true,
        "ask_first": format!("Enter your Snowflake account identifier ({long}): ")
    }}));
    let pages = Pages::default();
    let err = browser_login(&fake, "snowflake", &pages, SHORT)
        .await
        .unwrap_err();
    let LoginError::InputRequired(prompt) = &err else {
        panic!("{err:?}");
    };
    assert!(prompt.starts_with("Enter your Snowflake"), "{prompt}");
    assert!(!prompt.contains('\u{1b}'), "codes in {prompt:?}");
    assert!(
        prompt.chars().count() <= 400,
        "{} chars",
        prompt.chars().count()
    );
}

#[tokio::test]
async fn a_styled_failure_line_is_shown_without_its_codes() {
    let fake = Fake::new();
    no_model_script(&fake);
    fake.login_spec(json!({"browser": {
        "outcome": "reject",
        "reject_line": "\u{1b}[31mLogin failed: access was denied\u{1b}[39m"
    }}));
    let pages = Pages::default();
    let err = browser_login(&fake, "anthropic", &pages, SHORT)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, LoginError::Rejected(m) if m == "Login failed: access was denied"),
        "{err:?}"
    );
}

#[test]
fn the_known_providers_cover_every_key_provider_and_none_is_signed_in() {
    let known = login::known_providers();
    assert!(known.len() > 50, "only {} providers", known.len());
    let mut ids: Vec<&str> = known.iter().map(|p| p.id.as_str()).collect();
    ids.sort_unstable();
    let count = ids.len();
    ids.dedup();
    assert_eq!(count, ids.len(), "an id is listed twice");
    for key_provider in login::KEY_PROVIDERS {
        assert!(ids.contains(key_provider), "{key_provider} is missing");
    }
    assert!(ids.contains(&"anthropic") && ids.contains(&"openai-codex"));
    for provider in &known {
        assert!(!provider.authenticated, "{provider:?}");
        assert!(
            provider.available && !provider.name.trim().is_empty(),
            "{provider:?}"
        );
    }
}

// ---- real omp ---------------------------------------------------------

mod real {
    use super::*;
    use std::ffi::OsString;

    fn omp_bin() -> Option<PathBuf> {
        std::env::var_os("OMP_BIN").map(PathBuf::from)
    }

    /// A throwaway profile plus HOME and XDG_* directories; stops its omp
    /// daemon on drop (also on panic).
    struct Sandbox {
        dir: tempfile::TempDir,
        profile: ProfileDir,
        binary: OmpBinary,
        /// The profile's model: omp's RPC mode starts with it, and whatever
        /// omp sends a model is on record here.
        stub: stub_provider::StubProvider,
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let (binary, profile) = (self.binary.clone(), self.profile.clone());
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
                "bin",
                "xdg/config",
                "xdg/data",
                "xdg/cache",
                "xdg/state",
            ] {
                std::fs::create_dir_all(dir.path().join(sub)).unwrap();
            }
            // `omp login` opens the sign-in page itself: this stand-in, first
            // on the child's PATH, records the URL and starts a `sleep 304`
            // that stands for a browser that was not running.
            let opener = dir.path().join("bin/xdg-open");
            let record = dir.path().join("opened.txt");
            let script = format!(
                "#!/bin/sh\nprintf '%s\\n' \"$1\" >> '{}'\n\
                 /usr/bin/sleep 304 >/dev/null 2>&1 &\necho $! >> '{}'\n",
                record.display(),
                dir.path().join("browser.pid").display()
            );
            std::fs::write(&opener, script).unwrap();
            std::fs::set_permissions(&opener, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
            let profile = ProfileDir::new(dir.path().join("profile"));
            profile.ensure().unwrap();
            let stub = stub_provider::StubProvider::start("true");
            std::fs::write(profile.agent_dir().join("models.yml"), stub.models_yml()).unwrap();
            Self {
                dir,
                profile,
                binary: OmpBinary {
                    path: bin.to_path_buf(),
                    version: version(),
                },
                stub,
            }
        }

        fn opts(&self, timeout: Duration) -> LoginOptions {
            let p = self.dir.path();
            let mut path = p.join("bin").into_os_string();
            path.push(":/usr/bin:/bin");
            let env: [(&str, OsString); 7] = [
                ("PATH", path),
                ("HOME", p.join("home").into()),
                ("XDG_CONFIG_HOME", p.join("xdg/config").into()),
                ("XDG_DATA_HOME", p.join("xdg/data").into()),
                ("XDG_CACHE_HOME", p.join("xdg/cache").into()),
                ("XDG_STATE_HOME", p.join("xdg/state").into()),
                ("STUB_API_KEY", "stub-key".into()),
            ];
            LoginOptions {
                timeout,
                parent_env: env.into_iter().map(|(k, v)| (k.into(), v)).collect(),
            }
        }

        /// The prompts omp sent the profile's model.
        fn prompts(&self) -> Vec<String> {
            self.stub
                .requests()
                .into_iter()
                .filter(|request| request.contains("chat/completions"))
                .collect()
        }

        /// Takes the stub model away and switches the local engines omp
        /// looks for off, so the profile has no model on any machine,
        /// whatever listens on its loopback ports.
        fn without_model(&self) {
            use std::io::Write;
            std::fs::remove_file(self.profile.agent_dir().join("models.yml")).unwrap();
            let config = self.profile.agent_dir().join("config.yml");
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(config)
                .unwrap();
            file.write_all(b"disabledProviders:\n  - ollama\n  - llama.cpp\n  - lm-studio\n")
                .unwrap();
        }

        /// The URLs omp handed to the stand-in opener.
        fn opened(&self) -> String {
            std::fs::read_to_string(self.dir.path().join("opened.txt")).unwrap_or_default()
        }

        /// The stand-in browsers the opener started.
        fn browsers(&self) -> Vec<u32> {
            std::fs::read_to_string(self.dir.path().join("browser.pid"))
                .unwrap_or_default()
                .lines()
                .filter_map(|line| line.trim().parse().ok())
                .collect()
        }

        async fn client(&self) -> (omp::RpcClient, tokio::sync::mpsc::Receiver<omp::Event>) {
            let opts = self.opts(SHORT);
            omp::RpcClient::spawn(omp::SpawnConfig {
                binary: self.binary.path.clone(),
                args: vec!["--mode".into(), "rpc-ui".into()],
                env: self.profile.child_env(opts.parent_env.into_iter()),
                cwd: self.profile.root().to_path_buf(),
                ..omp::SpawnConfig::default()
            })
            .await
            .unwrap()
        }
    }

    /// `litellm` is an API-key provider whose login stores the key without
    /// any network validation, so a fake key is safe to use.
    #[tokio::test]
    async fn real_omp_accepts_a_piped_key_and_stores_it_in_the_profile() {
        let Some(bin) = omp_bin() else {
            eprintln!("skipped: OMP_BIN is not set");
            return;
        };
        let sb = Sandbox::new(&bin);
        login::login_with_key_opts(
            &sb.binary,
            &sb.profile,
            "litellm",
            secret(KEY),
            &sb.opts(Duration::from_secs(60)),
        )
        .await
        .unwrap();

        // The key is in the profile's store, in omp's own plaintext fallback
        // here (no OS keyring in the sandbox), and nowhere else of ours.
        let db = std::fs::read(sb.profile.agent_dir().join("agent.db")).unwrap();
        assert!(
            db.windows(KEY.len()).any(|w| w == KEY.as_bytes()),
            "agent.db does not hold the key: omp did not store it"
        );

        let (client, _events) = sb.client().await;
        let providers = login::providers(&client).await.unwrap();
        let litellm = providers.iter().find(|p| p.id == "litellm").unwrap();
        assert!(litellm.authenticated, "{litellm:?}");
        assert!(
            !providers
                .iter()
                .filter(|p| p.id != "litellm")
                .any(|p| p.id == "deepseek" && p.authenticated)
        );

        let accounts = login::logout_accounts(&client, "litellm").await.unwrap();
        assert_eq!(accounts.len(), 1, "{accounts:?}");
        login::logout(&client, "litellm", accounts[0].credential_id)
            .await
            .unwrap();
        let providers = login::providers(&client).await.unwrap();
        assert!(
            !providers
                .iter()
                .find(|p| p.id == "litellm")
                .unwrap()
                .authenticated
        );
        client.close(Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn real_omp_refuses_an_api_key_prompt_over_rpc() {
        let Some(bin) = omp_bin() else {
            eprintln!("skipped: OMP_BIN is not set");
            return;
        };
        let sb = Sandbox::new(&bin);
        let urls = Mutex::new(Vec::new());
        // `deepseek` asks for its API key through RPC `input`: no network is
        // reached before that prompt.
        let err = login::login_oauth_opts(
            &sb.binary,
            &sb.profile,
            "deepseek",
            |u, _| urls.lock().unwrap().push(u.to_owned()),
            &sb.opts(Duration::from_secs(60)),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, LoginError::UnsupportedKeyPrompt), "{err:?}");
        assert_eq!(
            *urls.lock().unwrap(),
            ["https://platform.deepseek.com/api_keys"]
        );
        // The child started for the sign-in never prompted the model.
        assert!(
            sb.prompts().is_empty(),
            "omp prompted the model: {:?}",
            sb.prompts()
        );
    }

    #[tokio::test]
    async fn real_omp_rejects_a_login_without_a_key_prompt_cleanly() {
        let Some(bin) = omp_bin() else {
            eprintln!("skipped: OMP_BIN is not set");
            return;
        };
        let sb = Sandbox::new(&bin);
        let err = login::login_with_key_opts(
            &sb.binary,
            &sb.profile,
            "no-such-provider",
            secret(KEY),
            &sb.opts(Duration::from_secs(60)),
        )
        .await
        .unwrap_err();
        let LoginError::Rejected(message) = err else {
            panic!("expected Rejected, got {err:?}");
        };
        assert!(message.contains("Unknown OAuth provider"), "{message}");
        assert!(!message.contains("hunter2"));
    }

    /// The signal [`omp::ExitInfo::no_model`] reads, on the real omp: with
    /// and without a session file, and through the RPC login.
    #[tokio::test]
    async fn real_omp_without_a_model_exits_with_the_signal_the_client_reads() {
        let Some(bin) = omp_bin() else {
            eprintln!("skipped: OMP_BIN is not set");
            return;
        };
        let sb = Sandbox::new(&bin);
        sb.without_model();
        for args in [
            vec!["--mode", "rpc-ui"],
            vec!["--mode", "rpc-ui", "--no-session"],
        ] {
            let spawned = omp::RpcClient::spawn(omp::SpawnConfig {
                binary: sb.binary.path.clone(),
                args: args.iter().map(OsString::from).collect(),
                env: sb.profile.child_env(sb.opts(SHORT).parent_env.into_iter()),
                cwd: sb.profile.root().to_path_buf(),
                ..omp::SpawnConfig::default()
            })
            .await;
            let Err(err) = spawned else {
                panic!("omp {args:?} started on a profile without a model");
            };
            assert!(err.no_model(), "{args:?}: {err:?}");
        }
        let err = login::login_oauth_opts(
            &sb.binary,
            &sb.profile,
            "anthropic",
            |_, _| {},
            &sb.opts(Duration::from_secs(60)),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, LoginError::NoModel), "{err:?}");
    }

    /// The key path needs no model: `omp login` is no RPC child.
    #[tokio::test]
    async fn real_omp_takes_a_key_on_a_profile_without_a_model() {
        let Some(bin) = omp_bin() else {
            eprintln!("skipped: OMP_BIN is not set");
            return;
        };
        let sb = Sandbox::new(&bin);
        sb.without_model();
        login::login_with_key_opts(
            &sb.binary,
            &sb.profile,
            "litellm",
            secret(KEY),
            &sb.opts(Duration::from_secs(60)),
        )
        .await
        .unwrap();
        let db = std::fs::read(sb.profile.agent_dir().join("agent.db")).unwrap();
        assert!(
            db.windows(KEY.len()).any(|w| w == KEY.as_bytes()),
            "agent.db does not hold the key: omp did not store it"
        );
    }

    /// The browser sign-in on a profile without a model: `omp login` names
    /// the page and opens it itself (here: the stand-in opener), so the page
    /// is reported as opened. Nothing is signed in: the login is dropped
    /// once the page is there, which ends omp's child.
    #[tokio::test]
    async fn real_omp_browser_sign_in_reaches_its_page_on_a_profile_without_a_model() {
        let Some(bin) = omp_bin() else {
            eprintln!("skipped: OMP_BIN is not set");
            return;
        };
        let sb = Sandbox::new(&bin);
        sb.without_model();
        let (tx, mut pages) = tokio::sync::mpsc::unbounded_channel();
        let opts = sb.opts(Duration::from_secs(60));
        let login = Box::pin(login::login_browser_opts(
            &sb.binary,
            &sb.profile,
            "anthropic",
            move |page| {
                let _ = tx.send((page.url.to_owned(), page.opened));
            },
            &opts,
        ));
        let mut login = login;
        let (url, opened) = tokio::select! {
            ended = &mut login => panic!("the sign-in ended before it named a page: {ended:?}"),
            page = pages.recv() => page.expect("the login holds the sender"),
        };
        assert!(opened, "omp login opens the page itself");
        assert!(url.starts_with("https://"), "{url}");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !sb.opened().lines().any(|line| line == url) {
            assert!(
                std::time::Instant::now() < deadline,
                "omp did not hand the page to the system's opener: {:?}",
                sb.opened()
            );
            tokio::select! {
                ended = &mut login => panic!("the sign-in ended by itself: {ended:?}"),
                () = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
        }
        // The opener has the page. The login must go on waiting for the
        // browser: omp's prompt offering the pasted address needs
        // `PROMPT_QUIET` of silence before it is read, and a login that took
        // it for a question would end only then. Watch for longer than that.
        let watch = tokio::time::sleep(Duration::from_millis(1500));
        tokio::pin!(watch);
        tokio::select! {
            ended = &mut login => panic!(
                "the sign-in ended while it waits for the browser: {ended:?}"
            ),
            () = &mut watch => {}
        }
        // Cancelled: omp's login ends, the browser its opener started stays.
        drop(login);
        tokio::time::sleep(Duration::from_millis(500)).await;
        let browsers = sb.browsers();
        let survived: Vec<bool> = browsers.iter().map(|pid| super::alive(*pid)).collect();
        for pid in &browsers {
            let _ = std::process::Command::new("kill")
                .args(["-KILL", &pid.to_string()])
                .status();
        }
        assert_eq!(browsers.len(), 1, "the opener ran once: {browsers:?}");
        assert_eq!(survived, [true], "the cancelled sign-in killed the browser");
    }
}
