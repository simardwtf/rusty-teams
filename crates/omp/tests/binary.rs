use omp::{BinaryError, ProfileDir, Version, locate};
use std::path::Path;

#[cfg(unix)]
fn script(dir: &Path, out: &str, mode: u32) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join("omp");
    std::fs::write(&p, format!("#!/bin/sh\necho {out}\n")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
    p
}

fn profile(dir: &Path) -> ProfileDir {
    ProfileDir::new(dir.join("profile"))
}

#[tokio::test]
async fn missing_binary_is_not_found() {
    let tmp = tempfile::tempdir().unwrap();
    let r = locate(Some(&tmp.path().join("nope")), &profile(tmp.path())).await;
    assert!(matches!(r, Err(BinaryError::NotFound)));
}

#[cfg(unix)]
#[tokio::test]
async fn non_executable_file_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let p = script(tmp.path(), "omp/19.7.1", 0o644);
    let r = locate(Some(&p), &profile(tmp.path())).await;
    assert!(matches!(r, Err(BinaryError::NotExecutable(_))));
}

#[cfg(unix)]
#[tokio::test]
async fn older_version_is_too_old() {
    let tmp = tempfile::tempdir().unwrap();
    let p = script(tmp.path(), "omp/19.6.0", 0o755);
    match locate(Some(&p), &profile(tmp.path())).await {
        Err(BinaryError::TooOld { found, need }) => {
            assert_eq!(found, "19.6.0");
            assert_eq!(need, "19.7.1");
        }
        other => panic!("{other:?}"),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn parses_omp_slash_version() {
    let tmp = tempfile::tempdir().unwrap();
    let p = script(tmp.path(), "omp/19.7.1", 0o755);
    let b = locate(Some(&p), &profile(tmp.path())).await.unwrap();
    assert_eq!(b.version, Version::parse("19.7.1").unwrap());
    assert_eq!(b.version.to_string(), "19.7.1");
}

/// `omp --version` is a child like any other: it gets the profile's
/// environment, without the `TEAMS_*` variables (the MCP token among them).
#[cfg(unix)]
#[tokio::test]
async fn the_version_check_runs_in_the_childs_environment() {
    use omp::locate_with_env;
    use std::ffi::OsString;
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let seen = tmp.path().join("env.txt");
    let bin = tmp.path().join("omp");
    std::fs::write(
        &bin,
        format!(
            "#!/bin/sh\n/usr/bin/env > '{}'\necho omp/19.7.1\n",
            seen.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let profile = profile(tmp.path());
    let parent = [
        ("PATH", "/usr/bin:/bin"),
        ("TEAMS_MCP_TOKEN", "tok-secret"),
        ("teams_page_fetch", "1"),
        ("OMP_PROFILE", "elsewhere"),
        ("KEEP_ME", "1"),
    ]
    .map(|(k, v)| (OsString::from(k), OsString::from(v)));
    locate_with_env(Some(&bin), &profile, parent.to_vec())
        .await
        .unwrap();
    let env = std::fs::read_to_string(&seen).unwrap();
    let agent = format!("PI_CODING_AGENT_DIR={}", profile.agent_dir().display());
    assert!(env.lines().any(|l| l == agent), "{env}");
    assert!(env.lines().any(|l| l == "KEEP_ME=1"), "{env}");
    for gone in ["tok-secret", "teams_page_fetch", "OMP_PROFILE"] {
        assert!(!env.contains(gone), "{gone} reached omp --version: {env}");
    }
}
