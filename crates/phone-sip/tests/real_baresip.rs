//! Runs the real baresip. Skipped unless `BARESIP_BIN` names the binary. Linux-only checks use
//! `strace` and `ss`. Everything happens in temporary directories with `HOME` pointing at an
//! empty temporary directory; no SIP server is contacted.
#![cfg(all(feature = "fake-baresip", target_os = "linux"))]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use phone_core::{Scrubber, Secret};
use phone_sip::{
    AccountLine, EngineState, PrivateProfile, ProfileConfig, Supervisor, locate, pick_loopback_port,
};

fn bin() -> Option<PathBuf> {
    let Some(p) = std::env::var_os("BARESIP_BIN") else {
        eprintln!("BARESIP_BIN not set: skipping");
        return None;
    };
    Some(PathBuf::from(p))
}

/// The real home directory, captured before this process's `HOME` is replaced.
fn real_home() -> &'static Option<PathBuf> {
    static HOME: OnceLock<Option<PathBuf>> = OnceLock::new();
    HOME.get_or_init(|| std::env::var_os("HOME").map(PathBuf::from))
}

/// An empty temporary `HOME`, installed in this process's environment once.
fn fake_home() -> &'static Path {
    static HOME: OnceLock<tempfile::TempDir> = OnceLock::new();
    let _ = real_home();
    HOME.get_or_init(|| {
        let d = tempfile::tempdir().unwrap();
        // SAFETY: runs once, before either test starts a child or reads HOME.
        unsafe { std::env::set_var("HOME", d.path()) };
        d
    })
    .path()
}

fn profile(root: &Path, port: u16) -> PrivateProfile {
    let mut cfg = ProfileConfig::new(port);
    // Headless: no sound card is needed to load this module.
    cfg.audio_module = "aufile.so".into();
    PrivateProfile::create(root, &cfg).unwrap()
}

fn listening(port: u16) -> bool {
    std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()
}

#[test]
fn isolation_reads_nothing_under_real_home() {
    let Some(bin) = bin() else { return };
    let home = fake_home();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("profile");
    let port = pick_loopback_port().unwrap();
    profile(&root, port);
    let log = dir.path().join("strace.log");

    let mut child = Command::new("strace")
        .args([
            "-f",
            "-e",
            "trace=openat,open,stat,newfstatat,access,mkdir",
            "-o",
        ])
        .arg(&log)
        .arg(&bin)
        .arg("-f")
        .arg(&root)
        .env("HOME", home)
        // cargo's library search path points into the real home; it is loader noise here.
        .env_remove("LD_LIBRARY_PATH")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("strace is installed");
    let start = Instant::now();
    let mut stream = loop {
        if let Ok(s) = std::net::TcpStream::connect(("127.0.0.1", port)) {
            break s;
        }
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "baresip did not listen"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    stream
        .write_all(&phone_sip::encode(
            &serde_json::json!({"command":"quit","token":"1"}),
        ))
        .unwrap();
    let quit_deadline = Instant::now() + Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > quit_deadline {
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.wait();

    let trace = std::fs::read_to_string(&log).unwrap();
    assert!(
        trace.contains(&root.join("config").to_string_lossy().to_string()),
        "baresip read the private profile"
    );
    // Nothing named `.baresip` was touched anywhere, so neither the temporary HOME nor the real one.
    let offending: Vec<&str> = trace.lines().filter(|l| l.contains(".baresip")).collect();
    assert!(offending.is_empty(), "{offending:#?}");
    if let Some(real) = real_home() {
        let real = real.to_string_lossy().to_string();
        let under_home: Vec<&str> = trace
            .lines()
            .filter(|l| l.contains("openat(") && l.contains(&format!("\"{real}/")))
            .collect();
        assert!(under_home.is_empty(), "{under_home:#?}");
        assert!(!Path::new(&real).join(".baresip").exists());
    }
    assert_eq!(
        std::fs::read_dir(home).unwrap().count(),
        0,
        "HOME stayed empty"
    );
}

#[tokio::test]
async fn ctrl_port_is_loopback_only() {
    let Some(path) = bin() else { return };
    let _ = fake_home();
    let binary = locate(Some(&path)).expect("BARESIP_BIN is a usable baresip");
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("profile");
    let prof = profile(&root, 1);

    let secret = "fictional-sip-password-77";
    let mut scrubber = Scrubber::default();
    scrubber.add(&Secret::new(secret.into()));
    // A fictional account on the loopback address: registration fails fast, nothing leaves the host.
    let account = AccountLine::new("owner", "127.0.0.1").unwrap();
    let (handle, _events, mut state) = Supervisor::start(
        binary,
        prof,
        vec![(account, Secret::new(secret.into()))],
        scrubber,
    );
    tokio::time::timeout(
        Duration::from_secs(20),
        state.wait_for(|s| *s == EngineState::Running),
    )
    .await
    .expect("Running in time")
    .unwrap();

    let port: u16 = std::fs::read_to_string(root.join("config"))
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix("ctrl_tcp_listen 127.0.0.1:"))
        .unwrap()
        .parse()
        .unwrap();
    assert!(listening(port));
    let ss = Command::new("ss").arg("-ltn").output().unwrap();
    let ss = String::from_utf8_lossy(&ss.stdout);
    let on_port: Vec<&str> = ss
        .lines()
        .filter(|l| {
            l.split_whitespace()
                .any(|c| c.ends_with(&format!(":{port}")))
        })
        .collect();
    assert!(!on_port.is_empty(), "ss shows the ctrl port:\n{ss}");
    for l in &on_port {
        assert!(
            l.split_whitespace()
                .any(|c| c == format!("127.0.0.1:{port}")),
            "{l}"
        );
    }
    assert!(!ss.contains(&format!("0.0.0.0:{port}")));
    assert!(!ss.contains(&format!("*:{port}")));
    assert!(!ss.contains(&format!("]:{port}")));

    // The password is neither on disk in the profile nor in the captured output.
    assert!(
        !std::fs::read_to_string(root.join("accounts"))
            .unwrap()
            .contains("auth_pass")
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!handle.stderr_tail().join("\n").contains(secret));
    handle.shutdown().await;
    assert!(!listening(port));
}
