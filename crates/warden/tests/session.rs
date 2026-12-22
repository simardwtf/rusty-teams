//! The vault browser against static pages on a loopback server. Every test uses a temporary
//! HOME, XDG folders and profile; none touches a real vault, server, keyring or browser profile.
//! Tests skip, with a reason on stderr, when no Chromium is installed.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use surface::{Button, Cursor, Event, Input, Modifiers, Size};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc::Receiver;
use warden::{Config, ServerAddress, Session, StartError};

const PAGES: &[(&str, &str)] = &[
    ("typing.html", include_str!("pages/typing.html")),
    ("copy.html", include_str!("pages/copy.html")),
    ("cut.html", include_str!("pages/cut.html")),
    ("frame.html", include_str!("pages/frame.html")),
    ("foreign.html", include_str!("pages/foreign.html")),
    ("sameorigin.html", include_str!("pages/sameorigin.html")),
    ("file.html", include_str!("pages/file.html")),
    ("download.html", include_str!("pages/download.html")),
    ("keys.html", include_str!("pages/keys.html")),
    ("select.html", include_str!("pages/select.html")),
];
const DOWNLOAD: &[u8] = b"\x00attachment bytes\xff\x01";
const WAIT: Duration = Duration::from_secs(15);

struct Site {
    port: u16,
    log: Arc<Mutex<Vec<String>>>,
    /// Connections the "foreign" server got: it must stay at zero.
    foreign_port: u16,
    foreign_connections: Arc<AtomicUsize>,
}

fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = text.get(i + 1..i + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn serve() -> Site {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let foreign = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let foreign_port = foreign.local_addr().unwrap().port();
    let log = Arc::new(Mutex::new(Vec::new()));
    let foreign_connections = Arc::new(AtomicUsize::new(0));
    let counter = foreign_connections.clone();
    tokio::spawn(async move {
        while let Ok((_stream, _)) = foreign.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
        }
    });
    let shared = log.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let log = shared.clone();
            tokio::spawn(async move {
                let mut buffer = vec![0; 8192];
                let Ok(count) = stream.read(&mut buffer).await else {
                    return;
                };
                let head = String::from_utf8_lossy(&buffer[..count]).into_owned();
                let target = head.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let (status, kind, extra, body): (&str, &str, &str, Vec<u8>) = if let Some(entry) =
                    target.strip_prefix("/log?")
                {
                    log.lock().unwrap().push(decode(entry));
                    ("204 No Content", "text/plain", "", Vec::new())
                } else if target == "/dl.bin" {
                    (
                        "200 OK",
                        "application/octet-stream",
                        "Content-Disposition: attachment; filename=\"att-up.bin\"\r\n",
                        DOWNLOAD.to_vec(),
                    )
                } else if let Some((_, page)) =
                    PAGES.iter().find(|(name, _)| target == format!("/{name}"))
                {
                    let page = page.replace("{{FOREIGN}}", &format!("127.0.0.1:{foreign_port}"));
                    ("200 OK", "text/html; charset=utf-8", "", page.into_bytes())
                } else {
                    ("404 Not Found", "text/plain", "", b"no".to_vec())
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n{extra}Connection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&body).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    Site {
        port,
        log,
        foreign_port,
        foreign_connections,
    }
}

struct Harness {
    _home: tempfile::TempDir,
    profile: PathBuf,
    site: Site,
    session: Session,
    events: Receiver<Event>,
    seen: Vec<Event>,
}

fn config(home: &Path, address: &str) -> Config {
    let env = |key: &str, value: PathBuf| (key.into(), value.into_os_string());
    Config {
        executable: None,
        profile: home.join("profile"),
        address: ServerAddress::parse(address, false).unwrap(),
        scale: 1.0,
        test_spki: None,
        env: vec![
            env("HOME", home.join("home")),
            env("XDG_CONFIG_HOME", home.join("home/.config")),
            env("XDG_CACHE_HOME", home.join("home/.cache")),
            env("XDG_DATA_HOME", home.join("home/.local/share")),
        ],
    }
}

fn have_browser() -> bool {
    if browser::find_chromium().is_none() {
        eprintln!("skipped: no Chromium-family browser on PATH");
        return false;
    }
    true
}

/// Starts a browser on `page` of a fresh loopback site, sized 640x400 at scale 1.
async fn open(page: &str) -> Option<Harness> {
    if !have_browser() {
        return None;
    }
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("home")).unwrap();
    let site = serve().await;
    let address = format!("http://127.0.0.1:{}/{page}", site.port);
    let config = config(home.path(), &address);
    let profile = config.profile.clone();
    let (session, events) = Session::start(config).await.expect("the browser starts");
    session.resize(Size {
        width: 640,
        height: 400,
        scale: 1.0,
    });
    Some(Harness {
        _home: home,
        profile,
        site,
        session,
        events,
        seen: Vec::new(),
    })
}

impl Harness {
    /// The first later event `pick` accepts; everything else is kept in `seen`.
    async fn next<T>(&mut self, pick: impl Fn(&Event) -> Option<T>) -> T {
        tokio::time::timeout(WAIT, async {
            loop {
                let event = self.events.recv().await.expect("the session ended");
                if let Some(found) = pick(&event) {
                    return found;
                }
                if !matches!(event, Event::Frame(_)) {
                    self.seen.push(event);
                }
            }
        })
        .await
        .expect("the event did not arrive in time")
    }

    /// Waits for the first picture of the page, so input is not sent to a page still loading.
    async fn ready(&mut self, marker: &str) {
        self.wait_log(marker).await;
        self.next(|event| matches!(event, Event::Frame(_)).then_some(()))
            .await;
    }

    async fn wait_log(&self, wanted: &str) {
        self.wait_log_where(|entries| entries.iter().any(|entry| entry == wanted))
            .await;
    }

    async fn wait_log_where(&self, test: impl Fn(&[String]) -> bool) {
        tokio::time::timeout(WAIT, async {
            loop {
                if test(&self.site.log.lock().unwrap()) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "the page never reported it; log: {:?}",
                self.site.log.lock().unwrap()
            )
        });
    }

    fn click(&self, x: f32, y: f32) {
        let modifiers = Modifiers::default();
        self.session.send(Input::Move { x, y, modifiers });
        for down in [true, false] {
            self.session.send(Input::Button {
                x,
                y,
                button: Button::Left,
                down,
                modifiers,
            });
        }
    }

    fn key(&self, name: &str, down: bool) {
        self.session.send(Input::Key {
            name: name.into(),
            modifiers: Modifiers::default(),
            down,
        });
    }

    async fn pause(&self, millis: u64) {
        tokio::time::sleep(Duration::from_millis(millis)).await;
    }
}

fn processes_of(profile: &Path) -> Vec<u32> {
    let needle = format!("--user-data-dir={}", profile.display());
    std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| {
            std::fs::read(format!("/proc/{pid}/cmdline"))
                .is_ok_and(|bytes| String::from_utf8_lossy(&bytes).contains(&needle))
        })
        .collect()
}

fn listening_sockets() -> HashSet<u64> {
    let mut inodes = HashSet::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        for line in std::fs::read_to_string(table)
            .unwrap_or_default()
            .lines()
            .skip(1)
        {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.get(3) == Some(&"0A")
                && let Some(inode) = fields.get(9).and_then(|inode| inode.parse().ok())
            {
                inodes.insert(inode);
            }
        }
    }
    inodes
}

fn sockets_of(pid: u32) -> HashSet<u64> {
    std::fs::read_dir(format!("/proc/{pid}/fd"))
        .into_iter()
        .flatten()
        .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
        .filter_map(|target| {
            let target = target.to_string_lossy().into_owned();
            target
                .strip_prefix("socket:[")?
                .strip_suffix(']')?
                .parse()
                .ok()
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_profile_is_private_and_no_port_listens() {
    use std::os::unix::fs::PermissionsExt;
    let Some(h) = open("typing.html").await else {
        return;
    };
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&h.profile), 0o700);
    let preferences = std::fs::read_to_string(h.profile.join("Default/Preferences")).unwrap();
    assert!(preferences.contains("\"password_manager_enabled\":false"));
    assert_eq!(mode(&h.profile.join("Default/Preferences")) & 0o077, 0);
    let pids = processes_of(&h.profile);
    assert!(!pids.is_empty(), "no browser process found for the profile");
    let listening = listening_sockets();
    for pid in &pids {
        assert!(
            sockets_of(*pid).is_disjoint(&listening),
            "browser process {pid} listens on a TCP port"
        );
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let cmdline = String::from_utf8_lossy(&cmdline);
        assert!(!cmdline.contains("--remote-debugging-port"));
        assert!(!cmdline.contains("--password-store=gnome") && !cmdline.contains("kwallet"));
    }
    h.session.close().await;
}

/// The typing page, shown at 640x400, with its text field focused.
async fn typing_page() -> Option<Harness> {
    let mut h = open("typing.html").await?;
    // A picture of the resized page arrives.
    h.next(|event| match event {
        Event::Frame(frame) if frame.width == 640 && frame.height == 400 => {
            assert_eq!(frame.bgra.len(), 640 * 400 * 4);
            Some(())
        }
        _ => None,
    })
    .await;
    h.pause(300).await;
    h.click(100.0, 30.0);
    h.pause(300).await;
    Some(h)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typed_and_composed_text_reaches_the_page_once() {
    let Some(h) = typing_page().await else {
        return;
    };
    h.key("a", true);
    h.session.send(Input::Text("a".into()));
    h.key("a", false);
    h.session.send(Input::Preedit("^".into()));
    h.session.send(Input::Text("ê".into()));
    h.wait_log("v:aê").await;
    h.pause(300).await;
    let log = h.site.log.lock().unwrap().clone();
    assert_eq!(log, ["kd:a", "v:a", "v:a^", "v:aê"]);
    h.session.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_burst_of_input_reaches_the_page_in_the_order_sent() {
    let Some(h) = typing_page().await else {
        return;
    };
    let mut value = String::new();
    let mut expected = Vec::new();
    let mut send = |input: Input, typed: &str, shown: &str| {
        h.session.send(input);
        value.push_str(typed);
        expected.push(format!("v:{value}{shown}"));
    };
    for letter in ["v", "a", "u", "l", "t"] {
        send(Input::Text(letter.into()), letter, "");
    }
    send(Input::Preedit("´".into()), "", "´");
    send(Input::Text("é".into()), "é", "");
    send(Input::Paste("-warden".into()), "-warden", "");
    for digit in ["4", "2"] {
        send(Input::Text(digit.into()), digit, "");
    }
    h.wait_log(&format!("v:{value}")).await;
    h.pause(300).await;
    assert_eq!(*h.site.log.lock().unwrap(), expected);
    h.session.close().await;
}

/// A named key sent down and up back to back, with no time between, still does what it does:
/// the warden side drops none of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_named_key_pressed_and_released_at_once_takes_effect() {
    let Some(h) = typing_page().await else {
        return;
    };
    h.session.send(Input::Text("abc".into()));
    h.wait_log("v:abc").await;
    for _ in 0..2 {
        h.key("Backspace", true);
        h.key("Backspace", false);
    }
    h.wait_log("v:a").await;
    h.key("Tab", true);
    h.key("Tab", false);
    h.wait_log("focus:g").await;
    let log = h.site.log.lock().unwrap().clone();
    assert_eq!(
        log,
        [
            "v:abc",
            "kd:Backspace",
            "v:ab",
            "kd:Backspace",
            "v:a",
            "kd:Tab",
            "focus:g"
        ]
    );
    h.session.close().await;
}

/// A tab out of sight draws no pictures, but its page goes on: typed text still arrives, and the
/// picture comes back with the tab.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_surface_out_of_sight_sends_no_pictures_and_keeps_its_page() {
    let Some(mut h) = typing_page().await else {
        return;
    };
    h.session.set_visible(false);
    // Pictures made before may still be on their way: read until none comes for a while. A
    // focused field's caret blinks, so a screencast that still ran would never be quiet.
    let quiet = tokio::time::timeout(WAIT, async {
        while let Ok(Some(_)) =
            tokio::time::timeout(Duration::from_millis(1500), h.events.recv()).await
        {}
    })
    .await;
    assert!(quiet.is_ok(), "pictures keep coming while out of sight");
    h.session.send(Input::Text("hidden".into()));
    h.wait_log("v:hidden").await;
    h.pause(1000).await;
    while let Ok(event) = h.events.try_recv() {
        assert!(
            !matches!(event, Event::Frame(_)),
            "a picture while out of sight"
        );
    }
    h.session.set_visible(true);
    h.next(|event| matches!(event, Event::Frame(_)).then_some(()))
        .await;
    h.session.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_on_the_page_arrives_as_copy() {
    let Some(mut h) = open("copy.html").await else {
        return;
    };
    h.pause(800).await;
    // The iframe's own copy must not be believed; the top frame's is.
    h.click(100.0, 130.0);
    h.pause(300).await;
    h.click(100.0, 35.0);
    let text = h
        .next(|event| match event {
            Event::Copy(secret) => Some(secret.expose().to_owned()),
            _ => None,
        })
        .await;
    assert_eq!(text, "p4ss-w0rd");
    h.session.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_of_nothing_is_not_reported() {
    let Some(mut h) = open("copy.html").await else {
        return;
    };
    h.pause(800).await;
    // Nothing is selected: an empty copy must not replace what the user has on the clipboard.
    h.click(100.0, 275.0);
    h.pause(500).await;
    h.click(100.0, 35.0);
    let text = h
        .next(|event| match event {
            Event::Copy(secret) => Some(secret.expose().to_owned()),
            _ => None,
        })
        .await;
    assert_eq!(text, "p4ss-w0rd", "the empty copy was reported first");
    h.session.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_x_arrives_as_one_copy() {
    let Some(mut h) = open("cut.html").await else {
        return;
    };
    h.pause(800).await;
    h.click(100.0, 30.0);
    h.pause(300).await;
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::default()
    };
    for name in ["a", "x"] {
        h.session.send(Input::Key {
            name: name.into(),
            modifiers: ctrl,
            down: true,
        });
        h.session.send(Input::Key {
            name: name.into(),
            modifiers: ctrl,
            down: false,
        });
    }
    let text = h
        .next(|event| match event {
            Event::Copy(secret) => Some(secret.expose().to_owned()),
            _ => None,
        })
        .await;
    assert_eq!(text, "cut-me");
    h.pause(500).await;
    while let Ok(event) = h.events.try_recv() {
        assert!(
            !matches!(event, Event::Copy(_)),
            "the same copy was reported twice"
        );
    }
    h.session.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_foreign_link_is_reported_and_not_loaded() {
    let Some(mut h) = open("foreign.html").await else {
        return;
    };
    h.ready("foreign-page-loaded").await;
    h.pause(300).await;
    // Hovering a link shows the pointer.
    h.session.send(Input::Move {
        x: 100.0,
        y: 30.0,
        modifiers: Modifiers::default(),
    });
    h.next(|event| matches!(event, Event::Cursor(Cursor::Pointer)).then_some(()))
        .await;
    h.click(100.0, 30.0);
    let url = h
        .next(|event| match event {
            Event::OpenUrl(url) => Some(url.clone()),
            _ => None,
        })
        .await;
    assert_eq!(url, format!("https://127.0.0.1:{}/x", h.site.foreign_port));
    // Plain http elsewhere is dropped silently.
    h.click(100.0, 80.0);
    h.pause(1000).await;
    assert!(
        h.seen
            .iter()
            .all(|event| !matches!(event, Event::OpenUrl(_) | Event::Gone(_))),
        "{:?}",
        h.seen
    );
    assert_eq!(
        h.site.foreign_connections.load(Ordering::SeqCst),
        0,
        "a foreign server was contacted"
    );
    // The page stayed where it was and still answers input.
    assert_eq!(
        h.site
            .log
            .lock()
            .unwrap()
            .iter()
            .filter(|entry| *entry == "foreign-page-loaded")
            .count(),
        1
    );
    h.session.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_window_link_is_closed_and_reported() {
    let Some(mut h) = open("foreign.html").await else {
        return;
    };
    h.ready("foreign-page-loaded").await;
    h.pause(300).await;
    h.click(100.0, 130.0);
    let url = h
        .next(|event| match event {
            Event::OpenUrl(url) => Some(url.clone()),
            _ => None,
        })
        .await;
    assert_eq!(
        url,
        format!("https://127.0.0.1:{}/blank", h.site.foreign_port)
    );
    h.pause(1000).await;
    // A same-origin new window loads in the one page, not in a window of its own.
    h.click(100.0, 180.0);
    h.wait_log_where(|log| log.iter().any(|entry| entry.starts_with("same:")))
        .await;
    h.pause(500).await;
    let log = h.site.log.lock().unwrap().clone();
    let same: Vec<&String> = log
        .iter()
        .filter(|entry| entry.starts_with("same:"))
        .collect();
    assert_eq!(same, ["same:opener=no"], "{log:?}");
    assert_eq!(h.site.foreign_connections.load(Ordering::SeqCst), 0);
    h.session.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_input_asks_for_files() {
    let Some(mut h) = open("file.html").await else {
        return;
    };
    h.pause(800).await;
    h.click(100.0, 30.0);
    let (id, multiple) = h
        .next(|event| match event {
            Event::PickFiles { id, multiple } => Some((*id, *multiple)),
            _ => None,
        })
        .await;
    assert!(!multiple);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("hello.txt");
    std::fs::write(&file, b"hello").unwrap();
    h.session.files_picked(id, vec![file]);
    h.wait_log("file:hello.txt:5").await;
    h.session.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_download_lands_in_the_temp_folder() {
    let Some(mut h) = open("download.html").await else {
        return;
    };
    h.pause(800).await;
    h.click(100.0, 30.0);
    let (name, temp) = h
        .next(|event| match event {
            Event::SaveFile { name, temp, .. } => Some((name.clone(), temp.clone())),
            _ => None,
        })
        .await;
    assert_eq!(name, "att-up.bin");
    assert_eq!(std::fs::read(&temp).unwrap(), DOWNLOAD);
    assert!(
        !temp.starts_with(&h.profile),
        "downloads must not land in the profile"
    );
    let folder = temp.parent().unwrap().to_owned();
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&folder).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "the download folder must be private");
    }
    h.session.close().await;
    assert!(!folder.exists(), "the download folder outlived the session");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn focus_lost_releases_held_keys() {
    let Some(h) = open("keys.html").await else {
        return;
    };
    h.pause(800).await;
    h.click(300.0, 300.0);
    h.pause(300).await;
    h.key("a", true);
    h.wait_log("kd:a").await;
    h.pause(200).await;
    assert!(
        !h.site
            .log
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry == "ku:a")
    );
    h.session.send(Input::FocusLost);
    h.wait_log("ku:a").await;
    h.session.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_native_select_is_reported_and_set() {
    let Some(mut h) = open("select.html").await else {
        return;
    };
    h.pause(800).await;
    h.click(100.0, 30.0);
    let (id, options, selected, rect) = h
        .next(|event| match event {
            Event::Select {
                id,
                options,
                selected,
                rect,
            } => Some((*id, options.clone(), *selected, *rect)),
            _ => None,
        })
        .await;
    assert_eq!(options, ["One", "Two", "Three"]);
    assert_eq!(selected, 0);
    assert_eq!(rect, [10.0, 10.0, 200.0, 40.0]);
    h.session.selected(id, Some(2));
    h.wait_log("sel:Three:2").await;
    // A stale answer changes nothing.
    h.session.selected(id, Some(1));
    h.pause(500).await;
    assert!(
        !h.site
            .log
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry == "sel:Two:1")
    );
    h.session.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_leaves_no_browser_process() {
    let Some(h) = open("typing.html").await else {
        return;
    };
    h.pause(500).await;
    let profile = h.profile.clone();
    assert!(!processes_of(&profile).is_empty());
    h.session.close().await;
    for _ in 0..100 {
        if processes_of(&profile).is_empty() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("browser processes remain: {:?}", processes_of(&profile));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_killer_ends_the_browser_and_is_harmless_after_the_close() {
    let Some(h) = open("typing.html").await else {
        return;
    };
    h.pause(500).await;
    let profile = h.profile.clone();
    let kill = h.session.killer();
    kill();
    for _ in 0..100 {
        if processes_of(&profile).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(processes_of(&profile).is_empty(), "the browser survived");
    h.session.close().await;
    // Reaped: a late kill does nothing (and hits no other process).
    kill();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_server_is_gone_not_a_browser_error_page() {
    if !have_browser() {
        return;
    }
    let closed = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("home")).unwrap();
    let config = config(home.path(), &format!("http://127.0.0.1:{closed}/"));
    let (session, mut events) = Session::start(config).await.unwrap();
    let reason = tokio::time::timeout(WAIT, async {
        loop {
            if let Event::Gone(reason) = events.recv().await.expect("ended without Gone") {
                return reason;
            }
        }
    })
    .await
    .expect("no Gone");
    assert!(!reason.contains(&closed.to_string()), "{reason}");
    // No picture of the browser's own error page follows.
    let after = tokio::time::timeout(Duration::from_millis(800), events.recv()).await;
    assert!(!matches!(after, Ok(Some(Event::Frame(_)))), "{after:?}");
    session.close().await;
}

#[tokio::test]
async fn a_missing_browser_is_reported() {
    let home = tempfile::tempdir().unwrap();
    let mut config = config(home.path(), "https://vault.example.test");
    config.executable = Some(home.path().join("no-such-browser"));
    assert!(matches!(
        Session::start(config).await,
        Err(StartError::NoBrowser)
    ));
    assert!(!home.path().join("profile").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scaled_surface_gives_sharp_frames_and_a_new_scale_keeps_the_browser() {
    if !have_browser() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("home")).unwrap();
    let site = serve().await;
    let mut config = config(
        home.path(),
        &format!("http://127.0.0.1:{}/typing.html", site.port),
    );
    config.scale = 1.5;
    let profile = config.profile.clone();
    let (session, mut events) = Session::start(config).await.unwrap();
    let mut wait_for = async |width: u32, height: u32| {
        tokio::time::timeout(WAIT, async {
            loop {
                match events.recv().await.expect("ended") {
                    Event::Frame(frame) if frame.width == width && frame.height == height => return,
                    _ => {}
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no {width}x{height} frame"));
    };
    session.resize(Size {
        width: 960,
        height: 600,
        scale: 1.5,
    });
    wait_for(960, 600).await;
    let before = processes_of(&profile);
    session.resize(Size {
        width: 1920,
        height: 1080,
        scale: 1.5,
    });
    wait_for(1920, 1080).await;
    // The window moved to a screen of scale 3: the same CSS area (640x360) is drawn at the
    // scale the browser started with, which the page draws over that area.
    session.resize(Size {
        width: 1920,
        height: 1080,
        scale: 3.0,
    });
    wait_for(960, 540).await;
    assert!(
        processes_of(&profile).contains(&before[0]),
        "the browser was replaced"
    );
    session.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_download_folder_of_ours_is_swept_on_start() {
    if !have_browser() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("home")).unwrap();
    let site = serve().await;
    let config = config(
        home.path(),
        &format!("http://127.0.0.1:{}/typing.html", site.port),
    );
    let stale = home.path().join("profile.downloads");
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::write(stale.join("leftover"), b"old").unwrap();
    let (session, _events) = Session::start(config).await.unwrap();
    assert!(
        !stale.join("leftover").exists(),
        "a leftover download survived the start"
    );
    session.close().await;
    assert!(!stale.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn close_returns_with_an_undrained_receiver() {
    let Some(h) = open("typing.html").await else {
        return;
    };
    // Never read an event: pictures and requests pile up against a full queue.
    for i in 0..40 {
        h.session.resize(Size {
            width: 600 + i,
            height: 400,
            scale: 1.0,
        });
        h.pause(50).await;
    }
    tokio::time::timeout(Duration::from_secs(20), h.session.close())
        .await
        .expect("close hung on a full event queue");
    assert!(
        processes_of(&h.profile).is_empty() || {
            tokio::time::sleep(Duration::from_secs(2)).await;
            processes_of(&h.profile).is_empty()
        }
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_browser_cannot_reach_the_desktop() {
    if !have_browser() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("home")).unwrap();
    let site = serve().await;
    let mut config = config(
        home.path(),
        &format!("http://127.0.0.1:{}/typing.html", site.port),
    );
    config.env.push(("DISPLAY".into(), ":99".into()));
    config
        .env
        .push(("WAYLAND_DISPLAY".into(), "wayland-99".into()));
    let profile = config.profile.clone();
    let (session, _events) = Session::start(config).await.unwrap();
    let pids = processes_of(&profile);
    assert!(!pids.is_empty());
    for pid in pids {
        let environ = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
        for entry in environ.split(|byte| *byte == 0) {
            let entry = String::from_utf8_lossy(entry);
            assert!(
                !entry.starts_with("DISPLAY=") && !entry.starts_with("WAYLAND_DISPLAY="),
                "process {pid} sees the desktop: {entry}"
            );
        }
    }
    session.close().await;
}

#[tokio::test]
async fn an_explicit_browser_path_that_is_no_file_is_no_browser() {
    let home = tempfile::tempdir().unwrap();
    let mut config = config(home.path(), "https://vault.example.test");
    config.executable = Some(home.path().to_owned());
    assert!(matches!(
        Session::start(config).await,
        Err(StartError::NoBrowser)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_start_on_a_live_profile_is_refused_and_harms_nothing() {
    let Some(h) = open("download.html").await else {
        return;
    };
    h.pause(800).await;
    let mut h = h;
    h.click(100.0, 30.0);
    let temp = h
        .next(|event| match event {
            Event::SaveFile { temp, .. } => Some(temp.clone()),
            _ => None,
        })
        .await;
    let mut second = config(
        h._home.path(),
        &format!("http://127.0.0.1:{}/typing.html", h.site.port),
    );
    second.profile = h.profile.clone();
    assert!(matches!(
        Session::start(second).await,
        Err(StartError::InUse)
    ));
    assert!(
        temp.exists(),
        "the refused start swept the live session's download"
    );
    h.session.close().await;
    // Once the first session is gone the profile is free again.
    let again = config(
        h._home.path(),
        &format!("http://127.0.0.1:{}/typing.html", h.site.port),
    );
    let (session, _events) = Session::start(again).await.expect("the profile is free");
    session.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_the_receiver_stops_the_browser_on_an_idle_page() {
    let Some(h) = open("keys.html").await else {
        return;
    };
    let Harness {
        session,
        events,
        profile,
        _home,
        ..
    } = h;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!processes_of(&profile).is_empty());
    drop(events);
    for _ in 0..200 {
        if processes_of(&profile).is_empty() {
            drop(session);
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the browser outlived its event receiver");
}
