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
fn release_of_a_file_that_never_came_removes_only_its_empty_slot() {
    let (dir, staging) = staging();
    let path = staging.slot("a.txt").unwrap();
    let root = path.parent().unwrap().parent().unwrap().to_path_buf();
    staging.release(&path).unwrap();
    assert!(!path.parent().unwrap().exists());
    assert!(root.exists());

    // A slot that holds something else stays as it is.
    let busy = staging.slot("b.txt").unwrap();
    let other = busy.with_file_name("other.txt");
    fs::write(&other, b"x").unwrap();
    assert!(staging.release(&busy).is_err());
    assert!(other.exists());

    // An empty folder outside the root, the root itself, and a slot that links out stay.
    let elsewhere = dir.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    assert!(staging.release(&elsewhere.join("missing.txt")).is_err());
    assert!(staging.release(&root.join("missing.txt")).is_err());
    #[cfg(unix)]
    {
        let linked = root.join("linked-slot");
        std::os::unix::fs::symlink(&elsewhere, &linked).unwrap();
        assert!(staging.release(&linked.join("missing.txt")).is_err());
        assert!(linked.symlink_metadata().is_ok());
    }
    assert!(elsewhere.exists());
    assert!(root.exists());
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

#[test]
fn discard_removes_a_whole_slot_whatever_it_holds_and_nothing_else() {
    let (dir, staging) = staging();
    let outside = dir.path().join("outside.txt");
    fs::write(&outside, b"x").unwrap();
    let neighbour = staging.slot("n.txt").unwrap();
    fs::write(&neighbour, b"x").unwrap();

    let slot = staging.slot("a.txt").unwrap();
    fs::write(slot.with_file_name("other.txt"), b"x").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, &slot).unwrap();
    staging.discard(&slot).unwrap();
    assert!(!slot.parent().unwrap().exists());
    assert!(outside.exists(), "a link's target was removed");
    assert!(neighbour.exists());

    // Not a slot of this area: the root, a folder elsewhere, a slot that links out.
    let root = neighbour.parent().unwrap().parent().unwrap().to_path_buf();
    assert!(staging.discard(&root.join("missing.txt")).is_err());
    assert!(staging.discard(&outside).is_err());
    #[cfg(unix)]
    {
        let elsewhere = dir.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        fs::write(elsewhere.join("keep.txt"), b"x").unwrap();
        let linked = root.join("linked-slot");
        std::os::unix::fs::symlink(&elsewhere, &linked).unwrap();
        assert!(staging.discard(&linked.join("keep.txt")).is_err());
        assert!(elsewhere.join("keep.txt").exists());
    }
}
