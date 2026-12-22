#![cfg(feature = "fake-baresip")]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::time::Duration;

use phone_sip::{
    AccountLine, NetstringDecoder, PrivateProfile, ProfileConfig, encode, pick_loopback_port,
};
use serde_json::{Value, json};

const FAKE: &str = env!("CARGO_BIN_EXE_fake_baresip");

struct Rig {
    _dir: tempfile::TempDir,
    root: std::path::PathBuf,
    home: tempfile::TempDir,
    port: u16,
}

fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("profile é");
    let port = pick_loopback_port().unwrap();
    PrivateProfile::create(&root, &ProfileConfig::new(port)).unwrap();
    Rig {
        _dir: dir,
        root,
        home: tempfile::tempdir().unwrap(),
        port,
    }
}

fn spawn(r: &Rig, script: &str, record: &std::path::Path) -> std::process::Child {
    let script_path = r._dir.path().join("script.jsonl");
    std::fs::write(&script_path, script).unwrap();
    Command::new(FAKE)
        .arg("-f")
        .arg(&r.root)
        .env("HOME", r.home.path())
        .env("FAKE_BARESIP_SCRIPT", &script_path)
        .env("FAKE_BARESIP_RECORD", record)
        .stdout(Stdio::null())
        .spawn()
        .unwrap()
}

fn connect(port: u16) -> TcpStream {
    for _ in 0..200 {
        if let Ok(s) = TcpStream::connect(("127.0.0.1", port)) {
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            return s;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("fake_baresip did not listen");
}

/// The next `N` frames. One read can hold several of them, or a part of one.
fn read_frames<const N: usize>(s: &mut TcpStream) -> [Value; N] {
    let mut decoder = NetstringDecoder::new();
    let mut frames = Vec::new();
    while frames.len() < N {
        let mut buf = [0u8; 1024];
        let n = s.read(&mut buf).unwrap();
        assert!(n > 0, "closed");
        frames.extend(decoder.push(&buf[..n]).into_iter().map(Result::unwrap));
    }
    frames.try_into().unwrap()
}

#[test]
fn replays_script_records_load_state_and_touches_nothing_else() {
    let r = rig();
    // A password-bearing accounts file is copied into the record as it was at load time.
    let line = AccountLine::new("owner", "montreal1.voip.ms").unwrap();
    let pw = phone_core::Secret::new("pw".into());
    PrivateProfile::create(&r.root, &ProfileConfig::new(r.port))
        .unwrap()
        .write_accounts(&[(&line, Some(&pw))])
        .unwrap();
    let record = r._dir.path().join("record.json");
    let mut child = spawn(
        &r,
        concat!(
            "{\"expect\":{\"command\":\"hold\",\"params\":\"abc\"}}\n",
            "{\"emit\":{\"response\":true,\"ok\":true,\"data\":\"\",\"token\":\"$token\"}}\n",
            "{\"emit\":{\"event\":true,\"type\":\"CALL_RINGING\",\"id\":\"abc\"}}\n",
        ),
        &record,
    );
    let mut s = connect(r.port);
    s.write_all(&encode(
        &json!({"command":"hold","params":"abc","token":"9"}),
    ))
    .unwrap();
    let [answer, event] = read_frames(&mut s);
    assert_eq!(
        answer,
        json!({"response":true,"ok":true,"data":"","token":"9"})
    );
    assert_eq!(event["type"], "CALL_RINGING");
    drop(s);
    assert!(child.wait().unwrap().success());

    let rec: Value = serde_json::from_str(&std::fs::read_to_string(&record).unwrap()).unwrap();
    assert_eq!(rec["argv"][0], "-f");
    assert!(
        rec["accounts"]
            .as_str()
            .unwrap()
            .contains("auth_pass=\"pw\"")
    );
    assert!(rec["env"]["FAKE_BARESIP_SCRIPT"].is_string());
    // Nothing under the (fake) HOME, nothing new in the profile.
    assert_eq!(std::fs::read_dir(r.home.path()).unwrap().count(), 0);
    let mut names: Vec<_> = std::fs::read_dir(&r.root)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["accounts", "config", "voipms-ca.pem"]);
}

#[test]
fn mismatch_and_exit_steps() {
    let r = rig();
    let record = r._dir.path().join("record.json");
    let mut child = spawn(&r, "{\"expect\":{\"command\":\"hold\"}}\n", &record);
    let mut s = connect(r.port);
    s.write_all(&encode(&json!({"command":"resume","token":"1"})))
        .unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(3));

    let r = rig();
    let mut child = spawn(&r, "{\"exit\":7}\n", &record);
    let _s = connect(r.port);
    assert_eq!(child.wait().unwrap().code(), Some(7));
}

#[test]
fn missing_accounts_template_is_created_inside_the_profile_only() {
    let r = rig();
    std::fs::remove_file(r.root.join("accounts")).unwrap();
    let record = r._dir.path().join("record.json");
    let mut child = spawn(&r, "", &record);
    drop(connect(r.port));
    assert!(child.wait().unwrap().success());
    assert!(r.root.join("accounts").is_file());
    assert_eq!(std::fs::read_dir(r.home.path()).unwrap().count(), 0);
}

#[test]
fn dash_h_prints_the_banner_like_baresip() {
    let out = Command::new(FAKE).arg("-h").output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("baresip v1.1.0"));
    assert!(!out.status.success());
}
