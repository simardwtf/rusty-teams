use omp::{BinaryError, Version, locate};
use std::path::Path;

#[cfg(unix)]
fn script(dir: &Path, out: &str, mode: u32) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join("omp");
    std::fs::write(&p, format!("#!/bin/sh\necho {out}\n")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
    p
}

#[tokio::test]
async fn missing_binary_is_not_found() {
    let tmp = tempfile::tempdir().unwrap();
    let r = locate(Some(&tmp.path().join("nope"))).await;
    assert!(matches!(r, Err(BinaryError::NotFound)));
}

#[cfg(unix)]
#[tokio::test]
async fn non_executable_file_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let p = script(tmp.path(), "omp/19.7.1", 0o644);
    let r = locate(Some(&p)).await;
    assert!(matches!(r, Err(BinaryError::NotExecutable(_))));
}

#[cfg(unix)]
#[tokio::test]
async fn older_version_is_too_old() {
    let tmp = tempfile::tempdir().unwrap();
    let p = script(tmp.path(), "omp/19.6.0", 0o755);
    match locate(Some(&p)).await {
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
    let b = locate(Some(&p)).await.unwrap();
    assert_eq!(b.version, Version::parse("19.7.1").unwrap());
    assert_eq!(b.version.to_string(), "19.7.1");
}
