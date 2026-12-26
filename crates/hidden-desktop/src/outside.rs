//! What the program starts must open on the user's real desktop, not on the hidden one: web pages
//! go to Teams, everything else to the real `xdg-open` and the like with the real environment.
//! Also takes out of the program's environment what must not reach it here.
//!
//! The program looks for a browser in `BROWSER` and for the openers in `PATH`, so both lead to
//! small scripts in the hidden desktop's folder. The script behind `BROWSER` puts the address into
//! a file of its own and the name of that file into a pipe: a name goes through the pipe in one
//! piece, a long address would not. An address is never part of a command, a pattern or a log.

use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File, Metadata, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsFd as _, BorrowedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rustix::fs::{Access, CWD, Mode, access, mkfifoat};

use crate::MARKER;

/// What a desktop program starts to open a file, a folder or an address, or to ask something.
const WRAPPED: [&str; 8] = [
    "xdg-open",
    "gio",
    "kde-open",
    "kde-open5",
    "gnome-open",
    "x-www-browser",
    "www-browser",
    "zenity",
];

/// What opens an address when the user named no browser, with the words before the address.
const OPENERS: [(&str, &[&str]); 7] = [
    ("xdg-open", &[]),
    ("gio", &["open"]),
    ("kde-open", &[]),
    ("kde-open5", &[]),
    ("gnome-open", &[]),
    ("x-www-browser", &[]),
    ("www-browser", &[]),
];

/// Differ between the two desktops. The real programs get the user's values back.
const OF_A_DESKTOP: [&str; 5] = [
    "PATH",
    "WAYLAND_DISPLAY",
    "DISPLAY",
    "BROWSER",
    "XDG_SESSION_TYPE",
];

/// Mean one connection or one start only, so they are never handed on.
const OF_ONE_START: [&str; 4] = [
    "WAYLAND_SOCKET",
    "XDG_ACTIVATION_TOKEN",
    "DESKTOP_STARTUP_ID",
    MARKER,
];

/// Where programs are looked for when `PATH` is not set.
const DEFAULT_PATH: &str = "/bin:/usr/bin";

/// The names in the folder, as the script has them.
const WRAPPERS: &str = "bin";
const BROWSER: &str = "browser";
const ASKED: &str = "asked";
const PAGE: &[u8] = b"page.";
/// With what `mktemp` puts behind it.
const LONGEST_NAME: usize = PAGE.len() + 10;

/// As much as one argument of a program can hold, so nothing that was asked for is longer.
const LONGEST_ADDRESS: u64 = 128 * 1024;

/// The script behind `BROWSER`, up to the folder and the helper's process id, and what follows.
/// `<>` opens the pipe without waiting for a reader. Everything `give` sets stays in its own
/// shell: the real program must not find a variable of the user changed.
const GIVE: &[u8] = br#"#!/bin/sh
# A web page is given to Teams. What Teams does not take opens with the real program.
give() (
    kill -0 "$2" && page=$(mktemp "$1/page.XXXXXXXXXX") || exit 1
    printf '%s' "$3" >"$page" && printf '%s\n' "${page##*/}" 1<>"$1/asked" && exit 0
    rm -f "$page"
    exit 1
) 2>/dev/null
case "$#:$1" in
    1:[Hh][Tt][Tt][Pp]://* | 1:[Hh][Tt][Tt][Pp][Ss]://*)
        give "#;
const GIVEN: &[u8] = br#" "$1" && exit 0 ;;
esac
"#;

/// The scripts in the hidden desktop's private folder and what comes back through them.
pub(crate) struct Outside {
    folder: PathBuf,
    env: Vec<(OsString, OsString)>,
    /// A script that opens its arguments with the user's own browser on the real desktop.
    real_browser: Option<Vec<u8>>,
    asked: File,
    /// Read from `asked` and not yet looked at: names of files, each with a line end.
    names: Vec<u8>,
}

impl Outside {
    /// Writes the scripts into `folder`, which is private to the user and goes with the helper.
    /// `real` is the environment the program would have on the user's own desktop, `display` the
    /// name or path of the hidden desktop's socket.
    pub(crate) fn prepare(
        folder: &Path,
        real: &[(OsString, OsString)],
        display: &OsStr,
    ) -> io::Result<Outside> {
        check(folder)?;
        let wrappers = folder.join(WRAPPERS);
        DirBuilder::new().mode(0o700).create(&wrappers)?;
        let ours = fs::metadata(&wrappers)?;
        let real_path = value(real, "PATH").unwrap_or(OsStr::new(DEFAULT_PATH));

        let restore = restore(real);
        for name in WRAPPED {
            if let Some(program) = find(OsStr::new(name), real_path, &ours) {
                let script = [b"#!/bin/sh\n", &restore[..], &exec(&program, &[])].concat();
                write_script(&wrappers.join(name), &script)?;
            }
        }
        let real_browser = browser_command(real, real_path, &ours)
            .map(|command| [&restore[..], &command[..]].concat());

        let browser = folder.join(BROWSER);
        let otherwise = real_browser.as_deref().unwrap_or(b"exit 127\n");
        write_script(
            &browser,
            &browser_script(folder, std::process::id(), otherwise),
        )?;
        // A folder on a file system without programs would send every page to the hidden desktop.
        access(&browser, Access::EXEC_OK)?;

        let pipe = folder.join(ASKED);
        mkfifoat(CWD, &pipe, Mode::RUSR | Mode::WUSR)?;
        // Also open for writing: a pipe whose last writer has gone would never be quiet again.
        let asked = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&pipe)?;

        let mut path = wrappers.into_os_string();
        path.push(":");
        path.push(real_path);
        let mut env: Vec<_> = real
            .iter()
            .filter(|(name, _)| {
                let gone = OF_A_DESKTOP.iter().chain(&OF_ONE_START);
                !gone.into_iter().any(|gone| name == gone)
            })
            .cloned()
            .collect();
        env.extend([
            ("PATH".into(), path),
            ("WAYLAND_DISPLAY".into(), display.to_owned()),
            ("XDG_SESSION_TYPE".into(), "wayland".into()),
            ("BROWSER".into(), browser.into_os_string()),
            (MARKER.into(), std::process::id().to_string().into()),
        ]);
        Ok(Outside {
            folder: folder.to_owned(),
            env,
            real_browser,
            asked,
            names: Vec::new(),
        })
    }

    /// The whole environment for the program.
    pub(crate) fn env(&self) -> Vec<(OsString, OsString)> {
        self.env.clone()
    }

    /// Readable when [`Outside::pages`] has something new.
    pub(crate) fn wake(&self) -> BorrowedFd<'_> {
        self.asked.as_fd()
    }

    /// The addresses of the web pages the program asked for since the last call, in order.
    pub(crate) fn pages(&mut self) -> Vec<String> {
        let mut pages = Vec::new();
        let mut chunk = [0; 4096];
        // As much as the pipe holds. Whoever writes on and on must not hold up everything else.
        for _ in 0..16 {
            // An error is only ever "nothing more now".
            let Ok(read @ 1..) = (&self.asked).read(&mut chunk) else {
                break;
            };
            self.names.extend_from_slice(&chunk[..read]);
            while let Some(end) = self.names.iter().position(|byte| *byte == b'\n') {
                let name: Vec<u8> = self.names.drain(..=end).collect();
                match self.page(&name[..end]) {
                    Some(address) => pages.push(address),
                    None => {
                        log::warn!("hidden desktop: something that is no web page was not opened")
                    }
                }
            }
            // The rest is a name that has not come whole yet, or nothing of ours.
            if self.names.len() > LONGEST_NAME {
                self.names.clear();
            }
        }
        pages
    }

    /// Reads and removes the file the script wrote.
    fn page(&self, name: &[u8]) -> Option<String> {
        let own = name.strip_prefix(PAGE)?;
        if !own.iter().all(u8::is_ascii_alphanumeric) {
            return None;
        }
        let path = self.folder.join(OsStr::from_bytes(name));
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .ok()?;
        let mut address = Vec::new();
        let read = file.take(LONGEST_ADDRESS + 1).read_to_end(&mut address);
        let _ = fs::remove_file(&path);
        read.ok()?;
        web_page(address)
    }

    /// Opens a page with the user's real browser, for when Teams is gone.
    pub(crate) fn open_page(&self, address: &str) -> io::Result<()> {
        let script = self.real_browser.as_ref().ok_or(io::ErrorKind::NotFound)?;
        // Not from a file: the folder may go before the shell has read it.
        let mut browser = Command::new("/bin/sh")
            .arg("-c")
            .arg(OsStr::from_bytes(script))
            .arg("sh")
            .arg(address)
            .env_clear()
            .envs(self.env.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()?;
        // Reaped when it is done. Without the thread it stays a zombie until the helper ends.
        let _ = std::thread::Builder::new()
            .name("browser".into())
            .spawn(move || browser.wait());
        Ok(())
    }
}

/// Only the user may be able to write a script here, and the name must survive `BROWSER` and
/// `PATH`: programs split the first at colons and spaces and replace `%s` in it.
fn check(folder: &Path) -> io::Result<()> {
    let plain = folder.to_str().is_some_and(|name| {
        !name.contains(|c: char| c == ':' || c.is_whitespace() || c.is_control())
            && !name.contains("%s")
    });
    if !plain || !folder.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let data = fs::symlink_metadata(folder)?;
    let private = data.is_dir()
        && data.uid() == rustix::process::geteuid().as_raw()
        && data.mode() & 0o077 == 0;
    if private {
        Ok(())
    } else {
        Err(io::ErrorKind::PermissionDenied.into())
    }
}

fn write_script(path: &Path, script: &[u8]) -> io::Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(path)?
        .write_all(script)
}

fn value<'a>(env: &'a [(OsString, OsString)], name: &str) -> Option<&'a OsStr> {
    // As for a program: the last one counts.
    let found = env.iter().rfind(|(known, _)| known == name);
    found.map(|(_, value)| value.as_os_str())
}

/// Where the user's own `PATH` has this program. Not in `ours`, the folder of the wrappers: a
/// wrapper would start itself for ever.
fn find(name: &OsStr, path: &OsStr, ours: &Metadata) -> Option<PathBuf> {
    let runs = |program: &PathBuf| {
        fs::metadata(program).is_ok_and(|data| data.is_file())
            && access(program, Access::EXEC_OK).is_ok()
    };
    std::env::split_paths(path)
        // The program may run in another folder than the helper.
        .filter(|folder| folder.is_absolute())
        .filter(|folder| {
            fs::metadata(folder)
                .is_ok_and(|data| (data.dev(), data.ino()) != (ours.dev(), ours.ino()))
        })
        .map(|folder| folder.join(name))
        .find(runs)
}

/// A value as one word of a shell script, whatever is in it.
fn quote(value: &[u8]) -> Vec<u8> {
    let mut word = Vec::with_capacity(value.len() + 2);
    word.push(b'\'');
    for &byte in value {
        if byte == b'\'' {
            word.extend_from_slice(br"'\''");
        } else {
            word.push(byte);
        }
    }
    word.push(b'\'');
    word
}

/// The lines of a script that give the user's own desktop back.
fn restore(real: &[(OsString, OsString)]) -> Vec<u8> {
    let mut script = Vec::new();
    for name in OF_ONE_START {
        script.extend_from_slice(format!("unset {name}\n").as_bytes());
    }
    for name in OF_A_DESKTOP {
        match value(real, name) {
            Some(value) => {
                script.extend_from_slice(format!("export {name}=").as_bytes());
                script.extend_from_slice(&quote(value.as_bytes()));
                script.push(b'\n');
            }
            None => script.extend_from_slice(format!("unset {name}\n").as_bytes()),
        }
    }
    script
}

/// The last line of a script: becomes `program` with these words and the script's own arguments,
/// which stand where a word says `%s`, otherwise at the end.
fn exec(program: &Path, words: &[&[u8]]) -> Vec<u8> {
    const ARGUMENTS: &[u8] = br#""$@""#;
    let mut line = b"exec ".to_vec();
    line.extend_from_slice(&quote(program.as_os_str().as_bytes()));
    let mut placed = false;
    for mut word in words.iter().copied() {
        line.push(b' ');
        while let Some(at) = word.windows(2).position(|two| two == b"%s") {
            line.extend_from_slice(&quote(&word[..at]));
            line.extend_from_slice(ARGUMENTS);
            word = &word[at + 2..];
            placed = true;
        }
        line.extend_from_slice(&quote(word));
    }
    if !placed {
        line.push(b' ');
        line.extend_from_slice(ARGUMENTS);
    }
    line.push(b'\n');
    line
}

/// The first browser of the user's own `BROWSER` that is installed (programs divided by colons,
/// their words by spaces), otherwise the desktop's opener.
fn browser_command(
    real: &[(OsString, OsString)],
    path: &OsStr,
    ours: &Metadata,
) -> Option<Vec<u8>> {
    let chosen = value(real, "BROWSER").unwrap_or_default().as_bytes();
    let chosen = chosen.split(|byte| *byte == b':').find_map(|entry| {
        let words: Vec<_> = entry
            .split(u8::is_ascii_whitespace)
            .filter(|word| !word.is_empty())
            .collect();
        let (program, words) = words.split_first()?;
        Some(exec(&find(OsStr::from_bytes(program), path, ours)?, words))
    });
    chosen.or_else(|| {
        OPENERS.iter().find_map(|(name, words)| {
            let words: Vec<_> = words.iter().map(|word| word.as_bytes()).collect();
            Some(exec(&find(OsStr::new(name), path, ours)?, &words))
        })
    })
}

/// What `BROWSER` names. `helper` is the process that takes the pages, `real_browser` the script
/// for everything it does not take.
fn browser_script(folder: &Path, helper: u32, real_browser: &[u8]) -> Vec<u8> {
    [
        GIVE,
        &quote(folder.as_os_str().as_bytes()),
        format!(" {helper}").as_bytes(),
        GIVEN,
        real_browser,
    ]
    .concat()
}

/// The address, when it is one of a web page and nothing in it can fool whoever gets it next.
fn web_page(address: Vec<u8>) -> Option<String> {
    if address.len() as u64 > LONGEST_ADDRESS {
        return None;
    }
    let address = String::from_utf8(address).ok()?;
    let (scheme, rest) = address.split_once("://")?;
    let web = scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https");
    (web && !rest.is_empty() && !address.contains(char::is_control)).then_some(address)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;
    use std::os::unix::ffi::OsStringExt as _;
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use std::path::PathBuf;
    use std::process::{Command, Output, Stdio};
    use std::sync::{Mutex, MutexGuard};
    use std::time::{Duration, Instant};

    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use tempfile::TempDir;

    use super::*;

    /// A script cannot be started while any process has it open for writing, and a program started
    /// by another test has for a moment every file this process has open. So one test at a time.
    static ALONE: Mutex<()> = Mutex::new(());

    /// Stands for every real program: notes what it was given, then answers like `cat`.
    const FAKE: &str = r#"#!/bin/sh
if [ $# -gt 0 ]; then printf '%s\0' "$@"; fi >"$0.args"
/bin/cat "/proc/$$/stat" >"$0.stat"
/bin/cat "/proc/$$/environ" >"$0.part"
/bin/mv "$0.part" "$0.env"
/bin/cat
echo heard >&2
exit 7
"#;

    /// Quotes, a dollar, backticks, a newline: all of it may be in the name of a folder.
    const NASTY: &str = "it's \"$HOME\" `id` \\ *\n;x";

    struct Seen {
        args: Vec<OsString>,
        env: HashMap<OsString, OsString>,
        leads_its_group: bool,
    }

    impl Seen {
        fn var(&self, name: &str) -> Option<&OsStr> {
            self.env.get(OsStr::new(name)).map(OsString::as_os_str)
        }
    }

    struct Desk {
        _alone: MutexGuard<'static, ()>,
        root: TempDir,
        real: Vec<(OsString, OsString)>,
    }

    impl Desk {
        /// A computer on which only `programs` are installed.
        fn with(programs: &[&str]) -> Desk {
            let alone = ALONE.lock().unwrap_or_else(|broken| broken.into_inner());
            let root = tempfile::tempdir().unwrap();
            fs::create_dir(root.path().join(NASTY)).unwrap();
            fs::create_dir(root.path().join("tools")).unwrap();
            fs::create_dir(root.path().join("hidden")).unwrap();
            fs::set_permissions(
                root.path().join("hidden"),
                fs::Permissions::from_mode(0o700),
            )
            .unwrap();
            for tool in ["mktemp", "rm"] {
                symlink(
                    Path::new("/usr/bin").join(tool),
                    root.path().join("tools").join(tool),
                )
                .unwrap();
            }
            let mut path = root.path().join(NASTY).into_os_string();
            path.push(":");
            path.push(root.path().join("tools"));
            let mut desk = Desk {
                _alone: alone,
                root,
                real: Vec::new(),
            };
            for program in programs {
                let file = desk.program(program);
                fs::write(&file, FAKE).unwrap();
                fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
            }
            desk.set("PATH", path);
            desk.set("WAYLAND_DISPLAY", "wayland-real");
            desk.set("DISPLAY", ":7");
            desk.set("XDG_SESSION_TYPE", "the user's");
            desk.set("XDG_ACTIVATION_TOKEN", "old");
            desk.set("DESKTOP_STARTUP_ID", "old");
            desk.set("WAYLAND_SOCKET", "9");
            desk.set("ODD", OsString::from_vec(b"\xff'\n$x".to_vec()));
            desk
        }

        fn set(&mut self, name: &str, value: impl Into<OsString>) {
            self.unset(name);
            self.real.push((name.into(), value.into()));
        }

        fn unset(&mut self, name: &str) {
            self.real.retain(|(known, _)| known != name);
        }

        fn real(&self, name: &str) -> Option<&OsStr> {
            let found = self.real.iter().find(|(known, _)| known == name);
            found.map(|(_, value)| value.as_os_str())
        }

        fn hidden(&self) -> PathBuf {
            self.root.path().join("hidden")
        }

        fn program(&self, name: &str) -> PathBuf {
            self.root.path().join(NASTY).join(name)
        }

        fn prepare(&self) -> io::Result<Outside> {
            Outside::prepare(
                &self.hidden(),
                &self.real,
                OsStr::new("/run/hidden/wayland"),
            )
        }

        /// What the program `name` saw. It may still be starting.
        fn seen(&self, name: &str) -> Seen {
            let note = |kind: &str| self.program(&format!("{name}.{kind}"));
            let start = Instant::now();
            while !note("env").exists() {
                assert!(
                    start.elapsed() < Duration::from_secs(10),
                    "{name} was not started"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            let list = |kind| {
                let mut all: Vec<_> = fs::read(note(kind))
                    .unwrap()
                    .split(|byte| *byte == 0)
                    .map(|one| OsString::from_vec(one.to_vec()))
                    .collect();
                all.pop();
                all
            };
            let env = list("env").into_iter().map(|line| {
                let line = line.as_bytes();
                let at = line.iter().position(|byte| *byte == b'=').unwrap();
                let part = |bytes: &[u8]| OsString::from_vec(bytes.to_vec());
                (part(&line[..at]), part(&line[at + 1..]))
            });
            let stat = fs::read_to_string(note("stat")).unwrap();
            let pid = stat.split(' ').next();
            let group = stat.rsplit(") ").next().unwrap().split(' ').nth(2);
            Seen {
                args: list("args"),
                env: env.collect(),
                leads_its_group: pid == group,
            }
        }

        fn was_started(&self, name: &str) -> bool {
            self.program(&format!("{name}.args")).exists()
        }

        fn assert_real_desktop(&self, seen: &Seen) {
            for name in [
                "PATH",
                "WAYLAND_DISPLAY",
                "DISPLAY",
                "BROWSER",
                "XDG_SESSION_TYPE",
                "ODD",
            ] {
                assert_eq!(seen.var(name), self.real(name), "{name}");
            }
            for name in [
                "WAYLAND_SOCKET",
                "XDG_ACTIVATION_TOKEN",
                "DESKTOP_STARTUP_ID",
                crate::MARKER,
            ] {
                assert_eq!(seen.var(name), None, "{name}");
            }
        }
    }

    fn var(outside: &Outside, name: &str) -> Option<OsString> {
        let env = outside.env();
        let mut all = env.into_iter().filter(|(known, _)| known == name);
        let value = all.next().map(|(_, value)| value);
        assert!(all.next().is_none(), "{name} twice");
        value
    }

    /// Runs what the program would find under this name, the way the program would.
    fn run(outside: &Outside, name: &str, args: &[&OsStr], typed: &[u8]) -> Output {
        let program = if name == "BROWSER" {
            PathBuf::from(var(outside, "BROWSER").unwrap())
        } else {
            let path = var(outside, "PATH").unwrap();
            std::env::split_paths(&path).next().unwrap().join(name)
        };
        let mut child = Command::new(program)
            .args(args)
            .env_clear()
            .envs(outside.env())
            .env("XDG_ACTIVATION_TOKEN", "of the hidden desktop")
            .env("DESKTOP_STARTUP_ID", "of the hidden desktop")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // The BROWSER script never reads, so it may be gone already.
        let _ = child.stdin.take().unwrap().write_all(typed);
        child.wait_with_output().unwrap()
    }

    fn browse(outside: &Outside, address: &str) -> Option<i32> {
        run(outside, "BROWSER", &[address.as_ref()], b"")
            .status
            .code()
    }

    fn is_awake(outside: &Outside) -> bool {
        let mut fds = [PollFd::from_borrowed_fd(outside.wake(), PollFlags::IN)];
        poll(&mut fds, Some(&Timespec::default())).unwrap() == 1
    }

    #[test]
    fn the_real_x_server_is_out_of_reach() {
        let mut desk = Desk::with(&["xdg-open"]);
        desk.set("BROWSER", "firefox");
        let outside = desk.prepare().unwrap();
        for name in [
            "DISPLAY",
            "WAYLAND_SOCKET",
            "XDG_ACTIVATION_TOKEN",
            "DESKTOP_STARTUP_ID",
        ] {
            assert_eq!(var(&outside, name), None, "{name}");
        }
        let expect = |name, value: &OsStr| assert_eq!(var(&outside, name).unwrap(), value);
        expect("WAYLAND_DISPLAY", OsStr::new("/run/hidden/wayland"));
        expect("XDG_SESSION_TYPE", OsStr::new("wayland"));
        expect(crate::MARKER, OsStr::new(&std::process::id().to_string()));
        expect("ODD", desk.real("ODD").unwrap());
        let browser = PathBuf::from(var(&outside, "BROWSER").unwrap());
        assert!(browser.starts_with(desk.hidden()));

        let path = var(&outside, "PATH").unwrap();
        let folders: Vec<_> = std::env::split_paths(&path).collect();
        assert!(folders[0].starts_with(desk.hidden()));
        let real: Vec<_> = std::env::split_paths(desk.real("PATH").unwrap()).collect();
        assert_eq!(folders[1..], real);
    }

    #[test]
    fn a_web_page_goes_to_teams() {
        let desk = Desk::with(&["xdg-open"]);
        let mut outside = desk.prepare().unwrap();
        assert!(!is_awake(&outside));
        assert!(outside.pages().is_empty());

        let long = format!("https://a.test/?q={}", "x".repeat(100_000));
        let asked = [
            "https://a.test/1",
            "http://a.test/$(id)`id`'\"%s\\n*?a=b&c;d|e#f",
            &long,
            "HTTPS://a.test/ü 2",
            "https://a.test/1",
        ];
        for address in asked {
            assert_eq!(browse(&outside, address), Some(0));
        }
        assert!(is_awake(&outside));
        assert_eq!(outside.pages(), asked);
        assert!(!is_awake(&outside));
        assert!(outside.pages().is_empty());
        assert!(!desk.was_started("xdg-open"));

        let left = fs::read_dir(desk.hidden()).unwrap();
        let left = left.filter(|entry| {
            let name = entry.as_ref().unwrap().file_name();
            name.as_bytes().starts_with(b"page.")
        });
        assert_eq!(left.count(), 0, "a page was left behind");
    }

    #[test]
    fn pages_asked_for_at_once_arrive_whole() {
        let desk = Desk::with(&[]);
        let mut outside = desk.prepare().unwrap();
        let mut asked: Vec<_> = (0..24)
            .map(|page| format!("https://a.test/{page:02}/{}", "y".repeat(9_000)))
            .collect();
        std::thread::scope(|scope| {
            for address in &asked {
                let outside = &outside;
                scope.spawn(move || assert_eq!(browse(outside, address), Some(0)));
            }
        });
        let mut pages = outside.pages();
        pages.sort();
        asked.sort();
        assert!(pages == asked);
    }

    #[test]
    fn only_a_sane_web_page_is_handed_on() {
        let desk = Desk::with(&[]);
        let mut outside = desk.prepare().unwrap();
        let ask = |name: &str| {
            let asked = fs::OpenOptions::new()
                .write(true)
                .open(desk.hidden().join("asked"));
            asked
                .unwrap()
                .write_all(format!("{name}\n").as_bytes())
                .unwrap();
        };
        // The script lets these through; the check here does not.
        assert_eq!(
            browse(&outside, "https://a.test/\nhttps://b.test/"),
            Some(0)
        );
        assert_eq!(browse(&outside, "https://a.test/\u{1b}[2J"), Some(0));
        assert_eq!(browse(&outside, "https://"), Some(0));
        for (name, address) in [
            ("page.file", "file:///etc/passwd".to_owned()),
            ("page.option", "--version".to_owned()),
            (
                "page.endless",
                format!("https://a.test/{}", "x".repeat(1 << 20)),
            ),
        ] {
            fs::write(desk.hidden().join(name), address).unwrap();
            ask(name);
        }
        // Names that are none of the script's.
        fs::write(desk.root.path().join("elsewhere"), "https://a.test/").unwrap();
        symlink(
            desk.root.path().join("elsewhere"),
            desk.hidden().join("page.link"),
        )
        .unwrap();
        for name in [
            "page.link",
            "../elsewhere",
            "page./../../elsewhere",
            "page.none",
            "",
        ] {
            ask(name);
        }
        assert_eq!(browse(&outside, "https://good.test/"), Some(0));
        assert_eq!(outside.pages(), ["https://good.test/"]);
        assert!(desk.root.path().join("elsewhere").exists());
    }

    #[test]
    fn what_never_ends_a_line_is_not_kept() {
        let desk = Desk::with(&[]);
        let mut outside = desk.prepare().unwrap();
        let asked = fs::OpenOptions::new()
            .write(true)
            .open(desk.hidden().join(ASKED));
        let mut asked = asked.unwrap();
        for _ in 0..8 {
            asked.write_all(&[b'x'; 60_000]).unwrap();
            assert!(outside.pages().is_empty());
        }
        assert!(
            outside.names.len() <= LONGEST_NAME,
            "{}",
            outside.names.len()
        );
        assert_eq!(browse(&outside, "https://a.test/"), Some(0));
        assert_eq!(outside.pages(), ["https://a.test/"]);
        // A name that has not come whole yet is kept, as long as the script makes them.
        asked.write_all(b"\npage.01234").unwrap();
        assert!(outside.pages().is_empty());
        fs::write(desk.hidden().join("page.0123456789"), "https://b.test/").unwrap();
        asked.write_all(b"56789\n").unwrap();
        assert_eq!(outside.pages(), ["https://b.test/"]);
    }

    #[test]
    fn with_teams_gone_the_page_opens_with_the_real_program() {
        let address = "https://a.test/?a='b' \"$c\"`d`&e";
        let desk = Desk::with(&["xdg-open"]);
        let outside = desk.prepare().unwrap();
        outside.open_page(address).unwrap();
        let seen = desk.seen("xdg-open");
        assert_eq!(seen.args, [address]);
        assert!(seen.leads_its_group);
        desk.assert_real_desktop(&seen);
    }

    #[test]
    fn the_browser_the_user_chose_is_the_real_program() {
        let mut desk = Desk::with(&["xdg-open", "my-browser"]);
        desk.set(
            "BROWSER",
            "not-installed:my-browser --at=%s! $HOME *:xdg-open",
        );
        let outside = desk.prepare().unwrap();
        outside.open_page("https://a.test/ 1").unwrap();
        let seen = desk.seen("my-browser");
        assert_eq!(seen.args, ["--at=https://a.test/ 1!", "$HOME", "*"]);
        desk.assert_real_desktop(&seen);
        assert!(!desk.was_started("xdg-open"));
    }

    #[test]
    fn without_any_real_program_opening_a_page_fails() {
        let desk = Desk::with(&[]);
        let outside = desk.prepare().unwrap();
        let error = outside.open_page("https://a.test/").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(browse(&outside, "mailto:a@a.test"), Some(127));
    }

    #[test]
    fn a_page_nobody_takes_opens_with_the_real_program() {
        let desk = Desk::with(&["xdg-open"]);
        let outside = desk.prepare().unwrap();
        let mut gone = Command::new("/bin/true").spawn().unwrap();
        gone.wait().unwrap();
        let script = browser_script(&desk.hidden(), gone.id(), b"exec xdg-open \"$@\"\n");
        fs::write(var(&outside, "BROWSER").unwrap(), script).unwrap();
        assert_eq!(browse(&outside, "https://a.test/"), Some(7));
        assert_eq!(desk.seen("xdg-open").args, ["https://a.test/"]);
    }

    #[test]
    fn other_addresses_go_to_the_real_program() {
        for args in [
            &["mailto:a@a.test?subject=it's%20$x"][..],
            &["tel:+123"],
            &["--new-window", "https://a.test/"],
            &["https:a.test"],
            &[],
        ] {
            let mut desk = Desk::with(&["my-browser"]);
            desk.set("BROWSER", "my-browser");
            let mut outside = desk.prepare().unwrap();
            let args: Vec<_> = args.iter().map(OsStr::new).collect();
            assert_eq!(run(&outside, "BROWSER", &args, b"").status.code(), Some(7));
            let seen = desk.seen("my-browser");
            assert_eq!(seen.args, args);
            desk.assert_real_desktop(&seen);
            assert!(outside.pages().is_empty());
        }
    }

    #[test]
    fn a_wrapper_gives_the_real_desktop_back() {
        let mut desk = Desk::with(&["xdg-open", "gio"]);
        desk.set("BROWSER", "it's \"$HOME\" `id`\n%s");
        let outside = desk.prepare().unwrap();
        let args = [
            OsStr::new("info"),
            OsStr::new("--"),
            OsStr::new("/a b/it's \"$HOME\" `id` \\ *\nnext"),
            OsStr::new(""),
            OsStr::from_bytes(b"-\xff"),
        ];
        for name in ["xdg-open", "gio"] {
            let output = run(&outside, name, &args, b"typed\0in");
            assert_eq!(output.stdout, b"typed\0in");
            assert_eq!(output.stderr, b"heard\n");
            assert_eq!(output.status.code(), Some(7));
            let seen = desk.seen(name);
            assert_eq!(seen.args, args);
            desk.assert_real_desktop(&seen);
        }
    }

    #[test]
    fn a_variable_that_was_not_set_stays_unset() {
        let mut desk = Desk::with(&["xdg-open"]);
        desk.unset("DISPLAY");
        desk.unset("XDG_SESSION_TYPE");
        desk.set("WAYLAND_DISPLAY", "");
        let outside = desk.prepare().unwrap();
        run(&outside, "xdg-open", &[], b"");
        let seen = desk.seen("xdg-open");
        for name in ["DISPLAY", "XDG_SESSION_TYPE", "BROWSER"] {
            assert_eq!(seen.var(name), None, "{name}");
        }
        assert_eq!(seen.var("WAYLAND_DISPLAY"), Some(OsStr::new("")));
        assert!(seen.args.is_empty());
    }

    #[test]
    fn only_a_program_that_exists_gets_a_wrapper() {
        let mut desk = Desk::with(&["zenity", "gio"]);
        fs::set_permissions(desk.program("gio"), fs::Permissions::from_mode(0o644)).unwrap();
        fs::create_dir(desk.program("kde-open")).unwrap();
        // The wrappers' own folder in the user's PATH, as when Teams was started from in here.
        let mut path = desk.hidden().join("bin").into_os_string();
        path.push(":");
        path.push(desk.real("PATH").unwrap());
        desk.set("PATH", path);
        let outside = desk.prepare().unwrap();
        let wrappers = fs::read_dir(desk.hidden().join("bin")).unwrap();
        let wrappers: Vec<_> = wrappers.map(|entry| entry.unwrap().file_name()).collect();
        assert_eq!(wrappers, ["zenity"]);
        run(&outside, "zenity", &[], b"");
        desk.assert_real_desktop(&desk.seen("zenity"));
        // Removed since.
        fs::remove_file(desk.program("zenity")).unwrap();
        assert_eq!(run(&outside, "zenity", &[], b"").status.code(), Some(127));
    }

    #[test]
    fn only_a_private_folder_is_used() {
        let desk = Desk::with(&["xdg-open"]);
        let refused = |folder: &Path| {
            let made = Outside::prepare(folder, &desk.real, OsStr::new("wayland-9"));
            made.map(|_| ()).unwrap_err().kind()
        };
        fs::set_permissions(desk.hidden(), fs::Permissions::from_mode(0o750)).unwrap();
        assert_eq!(refused(&desk.hidden()), io::ErrorKind::PermissionDenied);
        fs::set_permissions(desk.hidden(), fs::Permissions::from_mode(0o700)).unwrap();
        symlink(desk.hidden(), desk.root.path().join("link")).unwrap();
        assert_eq!(
            refused(&desk.root.path().join("link")),
            io::ErrorKind::PermissionDenied
        );
        // `BROWSER` is split at colons and spaces, and `PATH` at colons.
        for name in ["a b", "a:b", "a%sb"] {
            let folder = desk.root.path().join(name);
            fs::create_dir(&folder).unwrap();
            fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(refused(&folder), io::ErrorKind::InvalidInput);
        }
        assert_eq!(refused(Path::new("hidden")), io::ErrorKind::InvalidInput);

        let _outside = desk.prepare().unwrap();
        let mut folders = vec![desk.hidden()];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder).unwrap() {
                let entry = entry.unwrap();
                let data = entry.metadata().unwrap();
                assert_eq!(data.permissions().mode() & 0o077, 0, "{:?}", entry.path());
                if data.is_dir() {
                    folders.push(entry.path());
                }
            }
        }
    }

    #[test]
    fn a_quoted_value_is_one_word_to_the_shell() {
        let _alone = ALONE.lock().unwrap_or_else(|broken| broken.into_inner());
        let every_byte: Vec<u8> = (1..=255).collect();
        for value in [&every_byte[..], b"", b"'", b"''a'", b"-n", NASTY.as_bytes()] {
            let script = [b"printf '%s|' ", &quote(value)[..]].concat();
            let output = Command::new("/bin/sh")
                .arg("-c")
                .arg(OsStr::from_bytes(&script))
                .output()
                .unwrap();
            assert_eq!(output.stdout, [value, b"|"].concat());
        }
    }
}
