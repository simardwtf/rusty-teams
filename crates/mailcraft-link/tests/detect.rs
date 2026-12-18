#![cfg(unix)]

use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use mailcraft_link::{DetectError, Install, Launch, Version, detect, parse_version};
use tokio::sync::Mutex;

/// `detect` reads `PATH` and `HOME`; tests that change them take turns.
static ENV: Mutex<()> = Mutex::const_new(());

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// Runs `detect` with an empty directory as the whole `PATH` and an empty `HOME`.
async fn detect_with(configured: Option<&Path>) -> Result<Install, DetectError> {
    let bin = tempfile::tempdir().unwrap();
    detect_on(configured, bin.path()).await
}

/// Runs `detect` with `bin` as the whole `PATH` and an empty `HOME`.
async fn detect_on(configured: Option<&Path>, bin: &Path) -> Result<Install, DetectError> {
    detect_timed(configured, bin).await.0
}

/// As `detect_on`, also returning how long `detect` itself took (not the wait for the lock).
async fn detect_timed(
    configured: Option<&Path>,
    bin: &Path,
) -> (Result<Install, DetectError>, Duration) {
    let _guard = ENV.lock().await;
    let home = tempfile::tempdir().unwrap();
    let saved: Vec<(&str, Option<OsString>)> = ["PATH", "HOME"]
        .into_iter()
        .map(|key| (key, std::env::var_os(key)))
        .collect();
    // SAFETY: every test that touches the environment holds `ENV`.
    unsafe {
        std::env::set_var("PATH", bin);
        std::env::set_var("HOME", home.path());
    }
    let started = Instant::now();
    let result = detect(configured).await;
    let took = started.elapsed();
    for (key, value) in saved {
        // SAFETY: as above.
        unsafe {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
    (result, took)
}

#[tokio::test]
async fn configured_missing_is_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let result = detect_with(Some(&dir.path().join("nope"))).await;
    assert_eq!(result, Err(DetectError::NotFound));
}

#[tokio::test]
async fn non_executable_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let path = script(dir.path(), "mailcraft", "echo 'mailcraft 0.18.0 (x)'");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        detect_with(Some(&path)).await,
        Err(DetectError::NotExecutable(path))
    );
}

#[tokio::test]
async fn old_version_is_too_old() {
    let dir = tempfile::tempdir().unwrap();
    let path = script(dir.path(), "mailcraft", "echo 'mailcraft 0.17.4 (x)'");
    assert_eq!(
        detect_with(Some(&path)).await,
        Err(DetectError::TooOld {
            found: Version(0, 17, 4),
            need: "0.18.0"
        })
    );
}

#[test]
fn parses_desktop_and_cli_versions() {
    assert_eq!(
        parse_version("mailcraft 0.18.0 (b7136c82)\n"),
        Some(Version(0, 18, 0))
    );
    assert_eq!(
        parse_version("mailcraft-cli 0.18.0"),
        Some(Version(0, 18, 0))
    );
    assert_eq!(
        parse_version("mailcraft 1.2.10-rc1"),
        Some(Version(1, 2, 10))
    );
    assert!(Version(0, 18, 0) > Version(0, 9, 9));
}

#[tokio::test]
async fn garbage_version_is_unreadable() {
    let dir = tempfile::tempdir().unwrap();
    for body in ["echo hello", "echo mailcraft nightly", "exit 3"] {
        let path = script(dir.path(), "mailcraft", body);
        assert!(
            matches!(
                detect_with(Some(&path)).await,
                Err(DetectError::VersionUnreadable(_))
            ),
            "{body}"
        );
    }
}

#[tokio::test]
async fn a_working_configured_path_is_detected() {
    let dir = tempfile::tempdir().unwrap();
    let path = script(
        dir.path(),
        "mailcraft",
        "echo 'mailcraft 0.18.0 (b7136c82)'",
    );
    let install = detect_with(Some(&path)).await.unwrap();
    assert_eq!(install.launch, Launch::Native(path));
    assert_eq!(install.version, Version(0, 18, 0));
    assert_eq!(install.cli, None);
}

#[tokio::test]
async fn cli_is_optional() {
    let bin = tempfile::tempdir().unwrap();
    script(bin.path(), "mailcraft", "echo 'mailcraft 0.18.0 (x)'");
    let install = detect_on(None, bin.path()).await.unwrap();
    assert_eq!(install.cli, None);
    assert_eq!(install.launch, Launch::Native(bin.path().join("mailcraft")));

    let cli = script(bin.path(), "mailcraft-cli", "echo 'mailcraft-cli 0.18.0'");
    assert_eq!(detect_on(None, bin.path()).await.unwrap().cli, Some(cli));
}

#[tokio::test]
async fn nothing_on_path_is_not_found() {
    let bin = tempfile::tempdir().unwrap();
    assert_eq!(
        detect_on(None, bin.path()).await,
        Err(DetectError::NotFound)
    );
}

#[tokio::test]
async fn flatpak_is_used_when_it_knows_the_app() {
    let bin = tempfile::tempdir().unwrap();
    script(
        bin.path(),
        "flatpak",
        r#"case "$1" in
  info) [ "$2" = io.github.billsecond.mailcraft ] ;;
  run) echo 'mailcraft 0.18.1 (abc)' ;;
  *) exit 2 ;;
esac"#,
    );
    let install = detect_on(None, bin.path()).await.unwrap();
    assert_eq!(
        install.launch,
        Launch::Flatpak {
            app_id: "io.github.billsecond.mailcraft".into()
        }
    );
    assert_eq!(install.version, Version(0, 18, 1));
    assert_eq!(install.cli, None);
}

#[tokio::test]
async fn flatpak_without_the_app_is_not_found() {
    let bin = tempfile::tempdir().unwrap();
    script(bin.path(), "flatpak", "exit 1");
    assert_eq!(
        detect_on(None, bin.path()).await,
        Err(DetectError::NotFound)
    );
}

#[tokio::test]
async fn hanging_version_times_out() {
    let dir = tempfile::tempdir().unwrap();
    let path = script(dir.path(), "mailcraft", "/bin/sleep 30");
    let bin = tempfile::tempdir().unwrap();
    let (result, took) = detect_timed(Some(&path), bin.path()).await;
    assert!(
        matches!(&result, Err(DetectError::VersionUnreadable(m)) if m == "timed out"),
        "{result:?}"
    );
    assert!(
        took >= Duration::from_secs(4) && took < Duration::from_secs(6),
        "{took:?}"
    );
}

#[tokio::test]
async fn unusable_cli_is_dropped_not_an_error() {
    let bin = tempfile::tempdir().unwrap();
    script(bin.path(), "mailcraft", "echo 'mailcraft 0.18.0 (x)'");
    script(bin.path(), "mailcraft-cli", "echo 'mailcraft-cli 0.17.0'");
    let install = detect_on(None, bin.path()).await.unwrap();
    assert_eq!(install.cli, None);

    script(bin.path(), "mailcraft-cli", "echo nonsense");
    assert_eq!(detect_on(None, bin.path()).await.unwrap().cli, None);
}

#[tokio::test]
async fn hanging_cli_is_dropped_within_the_timeout() {
    let bin = tempfile::tempdir().unwrap();
    script(bin.path(), "mailcraft", "echo 'mailcraft 0.18.0 (x)'");
    script(bin.path(), "mailcraft-cli", "/bin/sleep 30");
    let (result, took) = detect_timed(None, bin.path()).await;
    assert_eq!(result.unwrap().cli, None);
    assert!(
        took >= Duration::from_secs(4) && took < Duration::from_secs(6),
        "{took:?}"
    );
}
