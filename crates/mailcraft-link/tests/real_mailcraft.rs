//! Runs the control client against a real MailCraft, only when `MAILCRAFT_BIN`
//! names the binary.
//!
//! The owner's own MailCraft may be running on the machine, so this test
//! shares nothing with it: a temporary `HOME` and XDG folders, no Wayland and
//! no session bus, a private Xvfb display, `--sample` data and a port that
//! this test picked. It only ever kills the two processes it started and
//! only ever connects to the port it chose. It never sends a message.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use hmac::{Hmac, Mac};
use mailcraft_link::{ControlClient, key_path};
use serde_json::{Value, json};
use sha2::Sha256;

/// Kills the processes this test started, and only those.
struct Started(Vec<Child>);

impl Drop for Started {
    fn drop(&mut self) {
        for child in self.0.iter_mut().rev() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn private_dir(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// Starts Xvfb on a display number it chose itself (`-displayfd`).
fn start_xvfb() -> Option<(Child, String)> {
    let mut child = Command::new("Xvfb")
        .args([
            "-displayfd",
            "1",
            "-screen",
            "0",
            "1280x800x24",
            "-nolisten",
            "tcp",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .ok()?;
    let number = line.trim().to_owned();
    if number.is_empty() {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    Some((child, format!(":{number}")))
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.local_addr().unwrap().port()
}

/// `app.quit` over a raw connection that does the challenge check itself
/// before it sends the key.
fn quit(port: u16, key_file: &Path) {
    let key = std::fs::read_to_string(key_file).unwrap();
    let key = key.trim();
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    let mut exchange = |request: Value| -> Value {
        writeln!(writer, "{request}").unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };

    let nonce = "00112233445566778899aabbccddeeff";
    let reply = exchange(json!({"id": 0, "method": "auth.challenge", "params": {"nonce": nonce}}));
    let mut mac = Hmac::<Sha256>::new_from_slice(key.as_bytes()).unwrap();
    mac.update(format!("mailcraft-control-v1 {nonce}").as_bytes());
    let expected: String = mac
        .finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(
        reply["result"]["proof"], expected,
        "the listener did not prove itself"
    );

    assert_eq!(
        exchange(json!({"id": 1, "method": "auth", "key": key}))["ok"],
        true
    );
    assert_eq!(exchange(json!({"id": 2, "method": "app.quit"}))["ok"], true);
}

#[tokio::test]
async fn real_mailcraft_end_to_end() {
    let Some(bin) = std::env::var_os("MAILCRAFT_BIN") else {
        eprintln!("MAILCRAFT_BIN is not set: skipping the real MailCraft test");
        return;
    };
    let Some((xvfb, display)) = start_xvfb() else {
        eprintln!("Xvfb is not available: skipping the real MailCraft test");
        return;
    };
    let mut started = Started(vec![xvfb]);

    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let config = root.path().join("config");
    for dir in [
        "home", "config", "data", "cache", "state", "runtime", "scratch",
    ] {
        private_dir(&root.path().join(dir));
    }
    let scratch = root.path().join("scratch").join("probe.txt");
    std::fs::write(&scratch, "0123456789").unwrap();

    let port = free_port();
    let settings = config.join("mailcraft");
    let before = ControlClient::new(port, &settings).key_mark();
    let mailcraft = Command::new(&bin)
        .args(["--sample", "--control", &port.to_string()])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_DATA_HOME", root.path().join("data"))
        .env("XDG_CACHE_HOME", root.path().join("cache"))
        .env("XDG_STATE_HOME", root.path().join("state"))
        .env("XDG_RUNTIME_DIR", root.path().join("runtime"))
        .env("DISPLAY", &display)
        .env("LIBGL_ALWAYS_SOFTWARE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("MAILCRAFT_BIN could not be started");
    started.0.push(mailcraft);

    let client = ControlClient::new(port, &settings);
    assert!(
        client.wait_key(&before, Duration::from_secs(15)).await,
        "no key file"
    );
    assert!(client.key_present());
    client.wait_open(Duration::from_secs(60)).await.unwrap();

    let caps = client.capabilities().await.unwrap();
    assert!(
        caps.compose && caps.attach_path && caps.pop_out && caps.unread,
        "{caps:?}"
    );
    assert_eq!(client.inbox_unread().await.unwrap(), 4);

    let out = client
        .compose_with_files("probe.txt", std::slice::from_ref(&scratch))
        .await
        .unwrap();
    assert!(out.compose_id > 0);
    assert_eq!(out.attached, ["probe.txt"]);
    assert!(out.popped_out);

    let key_file = key_path(&settings, port);
    quit(port, &key_file);
    let deadline = Instant::now() + Duration::from_secs(10);
    let child = started.0.last_mut().unwrap();
    while child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "MailCraft did not quit");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(!key_file.exists(), "the key file outlived MailCraft");
}
