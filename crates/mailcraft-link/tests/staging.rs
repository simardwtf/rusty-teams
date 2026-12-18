use std::fs;
use std::time::{Duration, SystemTime};

use mailcraft_link::{Staging, sanitize_name};

fn staging() -> (tempfile::TempDir, Staging) {
    let dir = tempfile::tempdir().unwrap();
    let staging = Staging::new(dir.path().join("stage"));
    (dir, staging)
}

#[cfg(unix)]
#[test]
fn slot_dir_is_0700_and_unique() {
    use std::os::unix::fs::PermissionsExt;
    let (_dir, staging) = staging();
    let a = staging.slot("a.pdf").unwrap();
    let b = staging.slot("a.pdf").unwrap();
    assert_ne!(a.parent(), b.parent());
    assert_eq!(a.file_name().unwrap(), "a.pdf");
    for slot in [&a, &b] {
        let mode = fs::metadata(slot.parent().unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }
    let root = fs::metadata(a.parent().unwrap().parent().unwrap()).unwrap();
    assert_eq!(root.permissions().mode() & 0o077, 0);
}

#[test]
fn sanitize_strips_separators_controls_and_leading_dots() {
    assert_eq!(sanitize_name("../x/..\\y\u{7}.pdf"), "y.pdf");
    assert_eq!(sanitize_name(""), "file");
    assert_eq!(sanitize_name("..."), "file");
    assert_eq!(sanitize_name("a/"), "file");
    assert_eq!(sanitize_name(".hidden"), "hidden");
    let long = format!("{}.pdf", "a".repeat(296));
    assert_eq!(long.len(), 300);
    let out = sanitize_name(&long);
    assert!(out.len() <= 200);
    assert!(out.ends_with(".pdf"));
    let umlauts = format!("{}.txt", "ä".repeat(150));
    let out = sanitize_name(&umlauts);
    assert!(out.len() <= 200 && out.ends_with(".txt"));
}

#[test]
fn release_removes_file_and_slot_dir() {
    let (_dir, staging) = staging();
    let path = staging.slot("a.txt").unwrap();
    fs::write(&path, b"x").unwrap();
    staging.release(&path).unwrap();
    assert!(!path.exists());
    assert!(!path.parent().unwrap().exists());
    assert!(path.parent().unwrap().parent().unwrap().exists());
}

#[test]
fn release_refuses_paths_outside_root() {
    let (dir, staging) = staging();
    let slot = staging.slot("a.txt").unwrap();
    fs::write(&slot, b"x").unwrap();

    let outside = dir.path().join("outside.txt");
    fs::write(&outside, b"x").unwrap();
    assert!(staging.release(&outside).is_err());
    assert!(outside.exists());

    let dotdot = slot
        .parent()
        .unwrap()
        .join("..")
        .join("..")
        .join("outside.txt");
    assert!(staging.release(&dotdot).is_err());
    assert!(outside.exists());

    // The slot directory itself, and the root, are not files to release.
    assert!(staging.release(slot.parent().unwrap()).is_err());
    assert!(
        staging
            .release(slot.parent().unwrap().parent().unwrap())
            .is_err()
    );
    assert!(slot.exists());

    #[cfg(unix)]
    {
        let link = slot.parent().unwrap().join("link.txt");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(staging.release(&link).is_err());
        assert!(link.symlink_metadata().is_ok());
        assert!(outside.exists());
    }
}

#[test]
fn sweep_removes_only_old_slots() {
    let (_dir, staging) = staging();
    let old = staging.slot("old.txt").unwrap();
    let new = staging.slot("new.txt").unwrap();
    fs::write(&old, b"x").unwrap();
    fs::write(&new, b"x").unwrap();
    let hour_ago = SystemTime::now() - Duration::from_secs(3600);
    fs::File::open(old.parent().unwrap())
        .unwrap()
        .set_modified(hour_ago)
        .unwrap();
    assert_eq!(staging.sweep(Duration::from_secs(60)), 1);
    assert!(!old.parent().unwrap().exists());
    assert!(new.exists());
}
