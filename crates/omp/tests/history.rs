use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use omp::{SessionSummary, scan_sessions};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sessions")
}

fn copy_dir(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let to = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &to);
        } else {
            fs::copy(entry.path(), to).unwrap();
        }
    }
}

fn set_mtime(path: &Path, secs: u64) {
    let file = fs::File::options().write(true).open(path).unwrap();
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
        .unwrap();
}

fn find_by_id<'a>(all: &'a [SessionSummary], suffix: &str) -> &'a SessionSummary {
    all.iter()
        .find(|s| s.id.ends_with(suffix))
        .unwrap_or_else(|| panic!("no session ending {suffix}"))
}

/// Copies the real fixtures into a temp dir with controlled mtimes.
fn staged() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    copy_dir(&fixtures(), tmp.path());
    let stamps = [
        (
            "--work-proj--",
            "_01a2861c-30e3-7067-bb24-0000000000a1.jsonl",
            1_000,
        ),
        (
            "--work-proj--",
            "_01a2861c-30e3-7067-bb24-202f07fd34cf.jsonl",
            2_000,
        ),
        (
            "--work-proj--",
            "_01a2861c-30e3-7067-bb24-0000000000b2.jsonl",
            3_000,
        ),
        ("--work-proj--", "_not-a-session.jsonl", 4_000),
        (
            "--work-my proj-été--",
            "_01a2861c-1fcb-715f-b139-86ce9fdba780.jsonl",
            5_000,
        ),
        (
            "--work-my proj-été--",
            "_01a2861c-a8d3-749c-b701-aefe45882b68.jsonl",
            6_000,
        ),
    ];
    for (dir, suffix, secs) in stamps {
        let d = tmp.path().join(dir);
        let file = fs::read_dir(&d)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.to_string_lossy().ends_with(suffix))
            .unwrap();
        set_mtime(&file, secs);
    }
    tmp
}

#[test]
fn titled_and_legacy_files_are_listed_newest_first() {
    let tmp = staged();
    let all = scan_sessions(tmp.path());
    let titles: Vec<_> = all.iter().map(|s| s.title.as_deref()).collect();
    assert_eq!(
        titles,
        [
            Some("Été résumé"),
            Some("My titled session"),
            Some("My titled session"),
            Some("Legacy header title"),
        ]
    );
    assert!(all.windows(2).all(|w| w[0].modified >= w[1].modified));
    let legacy = find_by_id(&all, "0000000000a1");
    assert_eq!(legacy.cwd, Path::new("/work/proj"));
    assert!(
        legacy
            .path
            .ends_with("2026-12-16T09-00-00-000Z_01a2861c-30e3-7067-bb24-0000000000a1.jsonl")
    );
    let slot = find_by_id(&all, "202f07fd34cf");
    assert_eq!(slot.id, "01a2861c-30e3-7067-bb24-202f07fd34cf");
    assert_eq!(
        slot.modified,
        SystemTime::UNIX_EPOCH + Duration::from_secs(2_000)
    );
}

#[test]
fn untitled_empty_stub_is_skipped() {
    let tmp = staged();
    let all = scan_sessions(tmp.path());
    assert!(
        all.iter()
            .all(|s| !s.id.ends_with("aefe45882b68") || s.title.is_some())
    );
    assert!(
        all.iter()
            .all(|s| s.id != "01a2861c-1fcb-715f-b139-86ce9fdba780")
    );
}

#[test]
fn untitled_session_with_a_message_is_listed() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("b");
    fs::create_dir(&dir).unwrap();
    let slot = format!(
        "{{\"type\":\"title\",\"v\":1,\"title\":\"\",\"pad\":\"{}\"}}\n",
        " ".repeat(256 - 43)
    );
    assert_eq!(slot.len(), 256);
    let body = format!(
        "{slot}{{\"type\":\"session\",\"version\":3,\"id\":\"x1\",\"timestamp\":\"t\",\"cwd\":\"/w\"}}\n\
         {{\"type\":\"message\",\"id\":\"m\",\"message\":{{\"role\":\"user\",\"content\":\"{}\"}}}}\n",
        "a".repeat(10_000)
    );
    fs::write(dir.join("t_x1.jsonl"), body).unwrap();
    let all = scan_sessions(tmp.path());
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].title, None);
}

#[test]
fn malformed_file_is_skipped_not_fatal() {
    let tmp = staged();
    let all = scan_sessions(tmp.path());
    assert!(
        all.iter()
            .all(|s| !s.path.to_string_lossy().contains("not-a-session"))
    );
    assert_eq!(all.len(), 4);
}

#[test]
fn hostile_content_never_panics_and_is_skipped() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("b");
    fs::create_dir(&dir).unwrap();
    let mut truncated = "{\"type\":\"session\",\"id\":\"x\",\"cwd\":\"/w\",\"title\":\"é"
        .as_bytes()
        .to_vec();
    truncated.pop(); // cut inside the two-byte é
    let giant = format!(
        "{{\"type\":\"session\",\"id\":\"g\",\"cwd\":\"/w\",\"title\":\"{}\"}}\n",
        "z".repeat(1 << 20)
    );
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("empty", vec![]),
        ("binary", (0..=255u8).cycle().take(9_000).collect()),
        ("truncated_utf8", truncated),
        ("giant", giant.into_bytes()),
        (
            "no_newline",
            b"{\"type\":\"title\",\"title\":\"t\"}".to_vec(),
        ),
        ("array", b"[1,2,3]\n[4]\n".to_vec()),
        (
            "slot_only",
            b"{\"type\":\"title\",\"title\":\"t\"}\n".to_vec(),
        ),
        (
            "wrong_types",
            b"{\"type\":\"session\",\"id\":7,\"cwd\":null}\n".to_vec(),
        ),
    ];
    for (name, bytes) in cases {
        fs::write(dir.join(format!("{name}.jsonl")), bytes).unwrap();
    }
    fs::write(dir.join("notes.txt"), b"not a session").unwrap();
    fs::create_dir(dir.join("sub.jsonl")).unwrap();
    assert!(scan_sessions(tmp.path()).is_empty());
}

#[test]
fn non_ascii_and_spaced_cwd_round_trips() {
    let tmp = staged();
    let all = scan_sessions(tmp.path());
    let s = find_by_id(&all, "aefe45882b68");
    assert_eq!(s.cwd, Path::new("/work/my proj/été"));
    assert_eq!(s.title.as_deref(), Some("Été résumé"));
    assert!(s.path.to_string_lossy().contains("my proj-été"));
}

#[test]
fn missing_dir_is_empty() {
    let tmp = tempfile::tempdir().unwrap();
    assert!(scan_sessions(&tmp.path().join("nope")).is_empty());
}

#[test]
fn parent_session_is_reported() {
    let tmp = staged();
    let all = scan_sessions(tmp.path());
    let child = find_by_id(&all, "0000000000b2");
    assert_eq!(
        child.parent.as_deref(),
        Some("01a2861c-30e3-7067-bb24-202f07fd34cf")
    );
    assert_eq!(find_by_id(&all, "202f07fd34cf").parent, None);
}

/// Real stub fixture (slot + header + real custom entries) with `extra` appended.
fn stub_with(extra: &[u8]) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("b");
    fs::create_dir(&dir).unwrap();
    let real = fixtures().join(
        "--work-my proj-été--/2026-12-17T22-25-19-819Z_01a2861c-1fcb-715f-b139-86ce9fdba780.jsonl",
    );
    let mut bytes = fs::read(real).unwrap();
    bytes.extend_from_slice(extra);
    fs::write(dir.join("t_stub.jsonl"), bytes).unwrap();
    tmp
}

fn custom_preamble(min_bytes: usize) -> Vec<u8> {
    let line = format!(
        "{{\"type\":\"custom\",\"customType\":\"date-cwd-reminder\",\"id\":\"ab12cd34\",\"parentId\":null,\"timestamp\":\"2026-12-17T22:25:19.829Z\",\"data\":{{\"text\":\"{}\"}}}}\n",
        "r".repeat(1000)
    );
    line.as_bytes().repeat(min_bytes / line.len() + 1)
}

#[test]
fn untitled_session_with_a_message_after_a_large_custom_preamble_is_listed() {
    let mut extra = custom_preamble(44_000);
    extra.extend_from_slice(
        b"{\"type\":\"message\",\"id\":\"m1\",\"parentId\":null,\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
    );
    let tmp = stub_with(&extra);
    let all = scan_sessions(tmp.path());
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].title, None);
    assert_eq!(all[0].id, "01a2861c-1fcb-715f-b139-86ce9fdba780");
}

#[test]
fn header_only_stub_with_custom_entries_is_still_skipped() {
    let tmp = stub_with(&custom_preamble(44_000));
    assert!(scan_sessions(tmp.path()).is_empty());
}

#[test]
fn huge_single_line_does_not_blow_memory_or_panic() {
    // A 64 MiB line after the header: skipped in bounded memory; the file
    // exceeds the scan bound without a message, so it counts as non-empty.
    let mut extra = b"{\"type\":\"custom\",\"data\":\"".to_vec();
    extra.extend(std::iter::repeat_n(b'x', 64 << 20));
    extra.extend_from_slice(b"\"}\n");
    let tmp = stub_with(&extra);
    assert_eq!(scan_sessions(tmp.path()).len(), 1);
}
