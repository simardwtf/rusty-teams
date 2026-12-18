#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use phone_sip::{BinaryError, MIN_BARESIP_VERSION, locate_in};

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

fn banner(dir: &Path, v: &str) -> PathBuf {
    script(
        dir,
        "baresip",
        &format!(
            "echo 'baresip v{v} Copyright (C) 2010 - 2021 Alfred E. Heggestad et al.'\necho 'Usage: baresip [options]' >&2\nexit 254"
        ),
    )
}

#[test]
fn min_version_is_the_spike_verdict() {
    assert_eq!(MIN_BARESIP_VERSION, "1.1.0");
}

#[test]
fn missing_configured_and_unsearched() {
    let d = tempfile::tempdir().unwrap();
    assert_eq!(
        locate_in(Some(&d.path().join("nope")), &[]),
        Err(BinaryError::NotFound)
    );
    assert_eq!(
        locate_in(None, &[d.path().to_path_buf()]),
        Err(BinaryError::NotFound)
    );
}

#[test]
fn not_executable() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("baresip");
    std::fs::write(&p, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        locate_in(Some(&p), &[]),
        Err(BinaryError::NotExecutable(p.clone()))
    );
    // A non-executable file on the search path is skipped, not reported.
    assert_eq!(
        locate_in(None, &[d.path().to_path_buf()]),
        Err(BinaryError::NotFound)
    );
}

#[test]
fn parses_banner_from_stdout_despite_nonzero_exit() {
    let d = tempfile::tempdir().unwrap();
    let p = banner(d.path(), "1.1.0");
    let found = locate_in(Some(&p), &[]).unwrap();
    assert_eq!(found.version, "1.1.0");
    assert_eq!(found.path, p);
    // A newer one is fine too.
    let d2 = tempfile::tempdir().unwrap();
    assert_eq!(
        locate_in(Some(&banner(d2.path(), "1.10.2")), &[])
            .unwrap()
            .version,
        "1.10.2"
    );
}

#[test]
fn too_old() {
    let d = tempfile::tempdir().unwrap();
    let p = banner(d.path(), "1.0.0");
    assert_eq!(
        locate_in(Some(&p), &[]),
        Err(BinaryError::TooOld {
            found: "1.0.0".into(),
            need: "1.1.0".into()
        })
    );
    let d2 = tempfile::tempdir().unwrap();
    assert!(matches!(
        locate_in(Some(&banner(d2.path(), "0.6.9")), &[]),
        Err(BinaryError::TooOld { .. })
    ));
}

#[test]
fn unreadable_version() {
    let d = tempfile::tempdir().unwrap();
    let p = script(d.path(), "baresip", "echo hello");
    assert_eq!(
        locate_in(Some(&p), &[]),
        Err(BinaryError::VersionUnreadable)
    );
}

#[test]
fn search_dirs_are_tried_in_order() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    banner(b.path(), "1.2.0");
    let found = locate_in(None, &[a.path().to_path_buf(), b.path().to_path_buf()]).unwrap();
    assert_eq!(found.path, b.path().join("baresip"));
}

#[test]
fn probe_runs_with_empty_home_and_without_teams_vars() {
    let d = tempfile::tempdir().unwrap();
    // The banner is only printed when HOME is an empty directory and TEAMS_* is unset.
    let p = script(
        d.path(),
        "baresip",
        "[ -d \"$HOME\" ] && [ -z \"$(ls -A \"$HOME\")\" ] && [ -z \"$TEAMS_PROBE_SECRET\" ] && echo 'baresip v1.1.0 x'",
    );
    // Only Rust code reads the environment concurrently here (std holds a lock for it).
    unsafe { std::env::set_var("TEAMS_PROBE_SECRET", "x") };
    let r = locate_in(Some(&p), &[]);
    unsafe { std::env::remove_var("TEAMS_PROBE_SECRET") };
    assert_eq!(r.unwrap().version, "1.1.0");
}

#[test]
fn hanging_binary_times_out() {
    let d = tempfile::tempdir().unwrap();
    let p = script(d.path(), "baresip", "exec sleep 30");
    let t = std::time::Instant::now();
    assert_eq!(
        locate_in(Some(&p), &[]),
        Err(BinaryError::VersionUnreadable)
    );
    assert!(t.elapsed() < std::time::Duration::from_secs(9));
}

#[test]
fn search_skips_non_executable_empty_and_relative_entries() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let p = a.path().join("baresip");
    std::fs::write(&p, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
    banner(b.path(), "1.1.0");
    let found = locate_in(None, &[a.path().to_path_buf(), b.path().to_path_buf()]).unwrap();
    assert_eq!(found.path, b.path().join("baresip"));

    // A `baresip` in the working directory must not be picked up through `""` or `.`.
    let cwd = std::env::current_dir().unwrap();
    let rel = cwd.join("baresip");
    assert!(!rel.exists());
    assert_eq!(
        locate_in(
            None,
            &[PathBuf::new(), PathBuf::from("."), PathBuf::from("rel/bin")]
        ),
        Err(BinaryError::NotFound)
    );
}
