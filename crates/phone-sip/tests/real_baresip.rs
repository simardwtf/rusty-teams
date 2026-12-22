//! Runs the real baresip. Skipped unless `BARESIP_BIN` names the binary. Linux-only checks use
//! `strace` and `ss`. Everything happens in temporary directories with `HOME` pointing at an
//! empty temporary directory; no SIP server is contacted. The registration probe listens on
//! loopback only and uses a fake password.
#![cfg(all(feature = "fake-baresip", target_os = "linux"))]

use std::io::Read;
use std::io::Write;
use std::net::{TcpListener, UdpSocket};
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

const LOOPBACK_PASSWORD: &str = "loopback-fake-sip-password";

struct ChildGuard(Option<std::process::Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn bind_capture(port: u16) -> std::io::Result<(UdpSocket, TcpListener)> {
    let udp = UdpSocket::bind(("127.0.0.1", port))?;
    let tcp = TcpListener::bind(("127.0.0.1", port))?;
    udp.set_read_timeout(Some(Duration::from_millis(200)))?;
    tcp.set_nonblocking(true)?;
    Ok((udp, tcp))
}

fn capture_sockets() -> (UdpSocket, TcpListener, u16) {
    if let Ok(pair) = bind_capture(5060) {
        return (pair.0, pair.1, 5060);
    }
    let port = pick_loopback_port().expect("a free loopback port");
    let (udp, tcp) = bind_capture(port).expect("bind the high capture port");
    (udp, tcp, port)
}

fn is_sip(buf: &[u8]) -> bool {
    let text = String::from_utf8_lossy(buf);
    text.contains("SIP/2.0") || text.contains("REGISTER")
}

/// A generated account must not emit a cleartext REGISTER. The account line is
/// [`AccountLine::render`] (host `127.0.0.1`, `;transport=tls`). SIP bytes on the UDP or TCP
/// listener fail the test. A TLS ClientHello is not SIP. The log must show a registration
/// attempt, so a process that never registers cannot pass.
#[test]
fn registration_does_not_emit_register_on_udp_or_tcp() {
    let Some(bin) = bin() else { return };
    let real_baresip = std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".baresip"));
    let existed = real_baresip.as_ref().is_some_and(|path| path.exists());
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("profile");
    let (udp, tcp, port) = capture_sockets();
    let ctrl = pick_loopback_port().unwrap();
    let mut listen = pick_loopback_port().unwrap();
    if listen == port || listen == ctrl {
        listen = pick_loopback_port().unwrap();
    }
    let prof = profile(&root, ctrl);
    let mut config = std::fs::read_to_string(prof.config_path()).unwrap();
    if !config.ends_with('\n') {
        config.push('\n');
    }
    // Keep baresip's own SIP socket off the capture port.
    config.push_str(&format!("sip_listen 127.0.0.1:{listen}\n"));
    std::fs::write(prof.config_path(), &config).unwrap();
    let rendered = AccountLine::new("owner", "127.0.0.1")
        .unwrap()
        .with_regint(60)
        .render(Some(&Secret::new(LOOPBACK_PASSWORD.into())))
        .unwrap();
    let rendered = if port == 5060 {
        rendered
    } else {
        rendered.replacen("@127.0.0.1", &format!("@127.0.0.1:{port}"), 1)
    };
    std::fs::write(prof.accounts_path(), format!("{rendered}\n")).unwrap();

    let mut child = Command::new(&bin)
        .args(["-4", "-f"])
        .arg(&root)
        .env("HOME", home.path())
        .env_remove("LD_LIBRARY_PATH")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn baresip");
    let stdout = child.stdout.take().expect("stdout");
    let stderr = child.stderr.take().expect("stderr");
    let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    for mut stream in [Box::new(stdout) as Box<dyn Read + Send>, Box::new(stderr)] {
        let logged = log.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 1024];
            loop {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => logged.lock().unwrap().extend_from_slice(&buf[..n]),
                }
            }
        });
    }
    let guard = ChildGuard(Some(child));

    let start = Instant::now();
    let mut started_at = None;
    let mut udp_sip = Vec::new();
    let mut tcp_sip = Vec::new();
    let mut saw_attempt = false;
    while start.elapsed() < Duration::from_secs(12) {
        if started_at.is_none() && listening(ctrl) {
            started_at = Some(Instant::now());
        }
        let mut buf = [0u8; 2048];
        match udp.recv(&mut buf) {
            Ok(n) if is_sip(&buf[..n]) => udp_sip.push(n),
            Ok(_) | Err(_) => {}
        }
        match tcp.accept() {
            Ok((mut stream, _)) => {
                stream
                    .set_read_timeout(Some(Duration::from_millis(400)))
                    .ok();
                let mut got = [0u8; 4096];
                let n = stream.read(&mut got).unwrap_or(0);
                if is_sip(&got[..n]) {
                    tcp_sip.push(n);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => {}
        }
        let locked = log.lock().unwrap();
        let logged = String::from_utf8_lossy(&locked);
        saw_attempt = logged.contains("Register:");
        if started_at.is_some_and(|at| at.elapsed() >= Duration::from_secs(3)) && saw_attempt {
            break;
        }
    }
    drop(guard);
    let err_log =
        String::from_utf8_lossy(&log.lock().unwrap()).replace(LOOPBACK_PASSWORD, "[redacted]");
    assert!(
        started_at.is_some(),
        "baresip did not listen on the ctrl port: {err_log}"
    );
    assert!(
        saw_attempt,
        "baresip did not attempt registration: {err_log}"
    );
    assert!(
        udp_sip.is_empty() && tcp_sip.is_empty(),
        "cleartext REGISTER on loopback port {port}: udp payloads {udp_sip:?}, tcp payloads {tcp_sip:?}"
    );
    if !existed && let Some(path) = real_baresip {
        assert!(!path.exists(), "the test created ~/.baresip");
    }
}
