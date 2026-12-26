//! The vault browser: Chromium on a debugging pipe, one tab, shown as a `surface`.
//!
//! Nothing here logs typed text, copied text, pictures or addresses beyond the origin.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use browser::PipeConnection;
use serde_json::{Value, json};
use surface::{Cursor as Pointer, Ended, Event, Frame, Input, Secret, Size};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::address::ServerAddress;
use crate::input::InputState;

const PAGE_SCRIPT: &str = include_str!("page_script.js");
const BINDING: &str = "__wardenReport";
const SETUP_TIMEOUT: Duration = Duration::from_secs(20);
const EVENT_QUEUE: usize = 2;
/// The most text a page may copy or list in one report.
const MAX_COPY: usize = 4 * 1024 * 1024;
const MAX_OPTIONS: usize = 2000;
const MAX_OPTION_LABEL: usize = 500;
const START_SIZE: (u32, u32) = (1280, 800);

pub struct Config {
    /// The Chromium-family browser to start; `None` looks one up on `PATH`.
    pub executable: Option<PathBuf>,
    /// The browser's profile folder: the web vault's own session and encrypted data. Created
    /// private (mode 0700).
    pub profile: PathBuf,
    pub address: ServerAddress,
    /// The device scale factor the browser starts with; it cannot change without a restart.
    pub scale: f32,
    /// A certificate public key (base64 SHA-256 of its SPKI) the browser trusts besides its own
    /// roots. Only the demo and tests on loopback set it.
    pub test_spki: Option<String>,
    /// Extra environment for the browser process (tests give it a temporary HOME).
    pub env: Vec<(OsString, OsString)>,
}

#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("the Warden tab is not supported in a Flatpak")]
    Unsupported,
    #[error("another session already uses this browser profile")]
    InUse,
    #[error("no Chromium-family browser is installed")]
    NoBrowser,
    #[error("the browser profile cannot be prepared: {0}")]
    Profile(std::io::Error),
    #[error("the browser could not be started: {0}")]
    Launch(std::io::Error),
    #[error("the browser did not start properly: {0}")]
    Setup(String),
}

enum Command {
    Resize(Size),
    Input(Input),
    FilesPicked(u64, Vec<PathBuf>),
    Selected(u64, Option<usize>),
    Visible(bool),
    Close(oneshot::Sender<()>),
}

/// A running vault browser. Dropping it stops the browser; [`Session::close`] also waits.
pub struct Session {
    commands: mpsc::UnboundedSender<Command>,
    task: JoinHandle<()>,
    /// A handle on the browser process that stays valid for it alone: a kill through it can never
    /// hit another process that got the pid after the browser was reaped.
    pidfd: Option<Arc<std::os::fd::OwnedFd>>,
}

impl Session {
    /// Starts the browser and loads the server address. Problems reaching the server arrive as
    /// [`Event::Gone`]. Must run inside a Tokio runtime.
    pub async fn start(config: Config) -> Result<(Session, mpsc::Receiver<Event>), StartError> {
        // The host's desktop cannot be cleared from inside a Flatpak, and downloads are not
        // shared with the host.
        if browser::in_flatpak() {
            return Err(StartError::Unsupported);
        }
        // A path the caller names must be a file; one found on PATH is trusted as found.
        let executable = match &config.executable {
            Some(path) => Some(path.clone()).filter(|path| path.is_file()),
            None => browser::find_chromium(),
        }
        .ok_or(StartError::NoBrowser)?;
        // Before anything is touched: a second session on the profile must not sweep the
        // first one's downloads.
        let lock = lock_profile(&config.profile)?;
        prepare_profile(&config.profile).map_err(StartError::Profile)?;
        let downloads = Downloads::create(&config.profile).map_err(StartError::Profile)?;
        let args = arguments(&config);
        let (child, pipe) =
            browser::spawn_chromium_on_pipe(&executable, &args, &config.env, WITHOUT_DESKTOP)
                .map_err(StartError::Launch)?;
        let pidfd = pidfd_open(child.id());
        let mut running = Running { child, pipe };
        let page = match tokio::time::timeout(
            SETUP_TIMEOUT,
            setup(&running.pipe, downloads.path(), config.scale),
        )
        .await
        {
            Ok(Ok(page)) => page,
            Ok(Err(reason)) => {
                running.stop().await;
                return Err(StartError::Setup(reason));
            }
            Err(_) => {
                running.stop().await;
                return Err(StartError::Setup("no answer in time".into()));
            }
        };
        let (public, receiver) = mpsc::channel(EVENT_QUEUE);
        let (control, control_receiver) = mpsc::unbounded_channel();
        let (picture, picture_receiver) = mpsc::channel(1);
        spawn_pump(control_receiver, picture_receiver, public);
        let (commands, command_receiver) = mpsc::unbounded_channel();
        let quiet = Arc::new(AtomicBool::new(false));
        let frames = spawn_frames(
            &running.pipe,
            &page.session,
            config.scale,
            picture,
            quiet.clone(),
        );
        let calls = spawn_ordered_calls(&running.pipe, &page.session);
        let (internal, internal_receiver) = mpsc::unbounded_channel();
        let actor = Actor {
            running,
            _lock: lock,
            control,
            address: config.address,
            session: page.session,
            window: page.window,
            scale: config.scale,
            target: page.target,
            known_targets: page.known,
            input: InputState::default(),
            downloads,
            contexts: HashMap::new(),
            choosers: HashMap::new(),
            pending_downloads: HashMap::new(),
            select: None,
            next_id: 1,
            gone: false,
            visible: true,
            quiet,
            frames,
            calls,
            internal,
        };
        let task = tokio::spawn(actor.run(
            command_receiver,
            page.events,
            page.browser_events,
            internal_receiver,
        ));
        Ok((
            Session {
                commands,
                task,
                pidfd,
            },
            receiver,
        ))
    }

    /// A handle that ends the browser process at once, without closing it properly: for a quit
    /// that cannot wait. After the session has finished it does nothing: it holds the process's
    /// pidfd, which never names another process.
    pub fn killer(&self) -> impl Fn() + Send + Sync + 'static {
        let pidfd = self.pidfd.clone();
        move || {
            if let Some(pidfd) = &pidfd {
                kill_process(pidfd);
            }
        }
    }

    /// The area the surface is shown in changed.
    pub fn resize(&self, size: Size) {
        let _ = self.commands.send(Command::Resize(size));
    }

    pub fn send(&self, input: Input) {
        let _ = self.commands.send(Command::Input(input));
    }

    /// The answer to [`Event::PickFiles`]; no paths cancels the prompt.
    pub fn files_picked(&self, id: u64, paths: Vec<PathBuf>) {
        let _ = self.commands.send(Command::FilesPicked(id, paths));
    }

    /// The answer to [`Event::Select`]: the chosen option, or `None` to close the list.
    pub fn selected(&self, id: u64, choice: Option<usize>) {
        let _ = self.commands.send(Command::Selected(id, choice));
    }

    /// Whether the surface is in sight. Out of sight no pictures are made; the page goes on, and
    /// its current picture comes when it is back. It starts in sight.
    pub fn set_visible(&self, visible: bool) {
        let _ = self.commands.send(Command::Visible(visible));
    }

    /// Stops the browser and waits until its process has ended and the download folder is gone.
    pub async fn close(self) {
        let (done, finished) = oneshot::channel();
        let _ = self.commands.send(Command::Close(done));
        let _ = finished.await;
        let _ = self.task.await;
    }
}

fn pidfd_open(pid: u32) -> Option<Arc<std::os::fd::OwnedFd>> {
    use std::os::fd::FromRawFd;
    // SAFETY: pidfd_open(2) returns a new descriptor that nothing else owns, or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
    // SAFETY: `fd` is a fresh, valid descriptor.
    (fd >= 0).then(|| Arc::new(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as i32) }))
}

/// SIGKILL through the pidfd: after the browser was reaped this fails with ESRCH, harmlessly.
fn kill_process(pidfd: &std::os::fd::OwnedFd) {
    use std::os::fd::AsRawFd;
    // SAFETY: pidfd_send_signal(2) on a descriptor we own; no siginfo.
    unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            libc::SIGKILL,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
}

/// Google's domains do not resolve: the browser contacts them on its own (time, optimization
/// hints, sign-in) whatever the background-networking switches say. The vault's own host is
/// excluded first, so a vault served from one of these domains still works; the hosts the web
/// vault itself uses stay reachable.
fn resolver_rules(address: &ServerAddress) -> String {
    let mut rules = vec![format!("EXCLUDE {}", address.host())];
    for domain in [
        "google.com",
        "googleapis.com",
        "gstatic.com",
        "gvt1.com",
        "googleusercontent.com",
    ] {
        rules.push(format!("MAP {domain} ~NOTFOUND"));
        rules.push(format!("MAP *.{domain} ~NOTFOUND"));
    }
    rules.join(", ")
}

fn arguments(config: &Config) -> Vec<OsString> {
    let mut args: Vec<OsString> = [
        "--headless=new",
        "--remote-debugging-pipe",
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-extensions",
        "--disable-sync",
        "--disable-background-networking",
        "--disable-component-update",
        "--disable-breakpad",
        "--no-pings",
        // Never the desktop keyring: a headless browser would wait for a prompt nobody sees.
        "--password-store=basic",
        "--disable-save-password-bubble",
        "--disable-features=PasswordManagerOnboarding,Translate,MediaRouter,NavigationPredictor,Prerender2,SpeculationRulesPrefetch",
        // No guessing at links the user has not opened: a hovered foreign link is not contacted.
        "--dns-prefetch-disable",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    args.push(format!("--host-resolver-rules={}", resolver_rules(&config.address)).into());
    let mut user_data = OsString::from("--user-data-dir=");
    user_data.push(&config.profile);
    args.push(user_data);
    args.push(format!("--window-size={},{}", START_SIZE.0, START_SIZE.1).into());
    args.push(format!("--force-device-scale-factor={}", config.scale).into());
    if let Some(spki) = &config.test_spki {
        args.push(format!("--ignore-certificate-errors-spki-list={spki}").into());
    }
    args
}

/// The exclusive lock on `<profile>.lock` that a session holds while it uses the profile. A caller
/// that changes the profile folder takes it first: it fails with [`StartError::InUse`] while a
/// browser has the profile. Held until the returned file is dropped or the process ends.
pub fn lock_profile(profile: &Path) -> Result<std::fs::File, StartError> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let mut name = profile
        .file_name()
        .ok_or_else(|| {
            StartError::Profile(std::io::Error::other("the profile folder has no name"))
        })?
        .to_owned();
    name.push(".lock");
    let path = profile.with_file_name(name);
    // Before the lock file: on a first run the folders above the profile do not exist.
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .map_err(StartError::Profile)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&path)
        .map_err(StartError::Profile)?;
    // SAFETY: flock(2) on a descriptor this function owns.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let error = std::io::Error::last_os_error();
        return Err(if error.kind() == std::io::ErrorKind::WouldBlock {
            StartError::InUse
        } else {
            StartError::Profile(error)
        });
    }
    Ok(file)
}

/// Creates the profile folder private, and turns Chromium's password saving and autofill off in
/// its preferences so it never offers to store what is typed into the vault.
fn prepare_profile(profile: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(profile)?;
    std::fs::set_permissions(profile, std::fs::Permissions::from_mode(0o700))?;
    let default = profile.join("Default");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&default)?;
    let file = default.join("Preferences");
    let mut preferences: Value = std::fs::read(&file)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    let wanted = json!({
        "credentials_enable_service": false,
        "credentials_enable_autosignin": false,
        "profile": {"password_manager_enabled": false},
        "autofill": {"profile_enabled": false, "credit_card_enabled": false},
        "net": {"network_prediction_options": 2},
    });
    merge(&mut preferences, wanted);
    let temporary = default.join("Preferences.warden");
    std::fs::write(&temporary, serde_json::to_vec(&preferences)?)?;
    std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600))?;
    std::fs::rename(temporary, file)
}

fn merge(into: &mut Value, from: Value) {
    match (into, from) {
        (Value::Object(into), Value::Object(from)) => {
            for (key, value) in from {
                merge(into.entry(key).or_insert(Value::Null), value);
            }
        }
        (into, from) => *into = from,
    }
}

/// The environment that would let a headless browser reach the desktop: its clipboard, or a
/// window.
const WITHOUT_DESKTOP: &[&str] = &["DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY"];

/// The private folder downloads land in, next to the profile (`<profile>.downloads`), so a
/// leftover of an earlier run is ours and is swept on the next start. Removed when dropped.
struct Downloads(PathBuf);

impl Downloads {
    fn create(profile: &Path) -> std::io::Result<Downloads> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let mut name = profile
            .file_name()
            .ok_or_else(|| std::io::Error::other("the profile folder has no name"))?
            .to_owned();
        name.push(".downloads");
        let path = profile.with_file_name(name);
        if std::fs::remove_dir_all(&path).is_err() {
            let _ = std::fs::remove_file(&path);
        }
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        Ok(Downloads(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Downloads {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The browser process and its pipe.
struct Running {
    child: Child,
    pipe: PipeConnection,
}

impl Drop for Running {
    /// A browser nobody stopped properly is killed and reaped, never left behind.
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

impl Running {
    /// Asks the browser to quit, then closes its command stream, then SIGTERM, then SIGKILL;
    /// returns when the process is gone and reaped.
    async fn stop(&mut self) {
        let _ = tokio::time::timeout(
            Duration::from_secs(1),
            self.pipe.call("Browser.close", json!({}), None),
        )
        .await;
        self.pipe.shutdown();
        if self.exited_within(Duration::from_secs(3)).await {
            return;
        }
        // SAFETY: plain kill(2) on our own child, which only this value waits for.
        unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM) };
        if self.exited_within(Duration::from_secs(3)).await {
            return;
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    async fn exited_within(&mut self, limit: Duration) -> bool {
        let give_up = Instant::now() + limit;
        loop {
            if matches!(self.child.try_wait(), Ok(Some(_)) | Err(_)) {
                return true;
            }
            if Instant::now() >= give_up {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

struct PageHandle {
    target: String,
    session: String,
    window: i64,
    known: HashSet<String>,
    events: mpsc::UnboundedReceiver<Value>,
    browser_events: mpsc::UnboundedReceiver<Value>,
}

async fn cdp(
    pipe: &PipeConnection,
    method: &str,
    params: Value,
    session: Option<&str>,
) -> Result<Value, String> {
    pipe.call(method, params, session)
        .await
        .map_err(|error| format!("{method}: {error}"))
}

async fn setup(pipe: &PipeConnection, downloads: &Path, scale: f32) -> Result<PageHandle, String> {
    let browser_events = pipe.subscribe_browser();
    cdp(
        pipe,
        "Target.setDiscoverTargets",
        json!({"discover": true}),
        None,
    )
    .await?;
    let created = cdp(
        pipe,
        "Target.createTarget",
        json!({"url": "about:blank"}),
        None,
    )
    .await?;
    let target = created["targetId"].as_str().ok_or("no target")?.to_owned();
    let known: HashSet<String> = cdp(pipe, "Target.getTargets", json!({}), None)
        .await?
        .pointer("/targetInfos")
        .and_then(Value::as_array)
        .map(|infos| {
            infos
                .iter()
                .filter_map(|info| info["targetId"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let attached = cdp(
        pipe,
        "Target.attachToTarget",
        json!({"targetId": target, "flatten": true}),
        None,
    )
    .await?;
    let session = attached["sessionId"]
        .as_str()
        .ok_or("no session")?
        .to_owned();
    let events = pipe.subscribe_session(&session);
    // New windows start paused, so they can be closed before they load anything. A window is a
    // new top-level target: only the browser's own auto-attach sees it.
    cdp(
        pipe,
        "Target.setAutoAttach",
        json!({"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true}),
        None,
    )
    .await?;
    let on = Some(session.as_str());
    for method in ["Page.enable", "Runtime.enable", "DOM.enable"] {
        cdp(pipe, method, json!({}), on).await?;
    }
    cdp(pipe, "Runtime.addBinding", json!({"name": BINDING}), on).await?;
    cdp(
        pipe,
        "Page.addScriptToEvaluateOnNewDocument",
        json!({"source": PAGE_SCRIPT}),
        on,
    )
    .await?;
    cdp(
        pipe,
        "Page.setInterceptFileChooserDialog",
        json!({"enabled": true}),
        on,
    )
    .await?;
    cdp(
        pipe,
        "Browser.setDownloadBehavior",
        json!({"behavior": "allowAndName", "downloadPath": downloads, "eventsEnabled": true}),
        None,
    )
    .await?;
    cdp(
        pipe,
        "Fetch.enable",
        json!({"patterns": [{"resourceType": "Document", "requestStage": "Request"}]}),
        on,
    )
    .await?;
    // Without a window of its own the page would count as unfocused: no caret, no focus styles.
    let _ = cdp(
        pipe,
        "Emulation.setFocusEmulationEnabled",
        json!({"enabled": true}),
        on,
    )
    .await;
    let window = cdp(
        pipe,
        "Browser.getWindowForTarget",
        json!({"targetId": target}),
        None,
    )
    .await?["windowId"]
        .as_i64()
        .ok_or("no window")?;
    for (method, params, browser_level) in viewport_calls(window, scale, START_SIZE.0, START_SIZE.1)
    {
        cdp(pipe, method, params, if browser_level { None } else { on }).await?;
    }
    cdp(pipe, "Page.startScreencast", screencast(), on).await?;
    Ok(PageHandle {
        target,
        session,
        window,
        known,
        events,
        browser_events,
    })
}

/// The parameters of `Page.startScreencast`.
fn screencast() -> Value {
    json!({"format": "png", "everyNthFrame": 1})
}

/// The calls that make the page lay out at `width` by `height` CSS pixels, each with whether it
/// goes to the browser instead of the page. The window must be as big as the picture, or the
/// page is cut to it. The device scale stays the browser's own (`scale`): screencast frames
/// ignore an emulated one.
fn viewport_calls(
    window: i64,
    scale: f32,
    width: u32,
    height: u32,
) -> [(&'static str, Value, bool); 2] {
    let device = |css: u32| (css as f32 * scale).ceil() as u32;
    [
        (
            "Browser.setWindowBounds",
            json!({"windowId": window,
                   "bounds": {"windowState": "normal", "width": device(width), "height": device(height)}}),
            true,
        ),
        (
            "Emulation.setDeviceMetricsOverride",
            json!({"width": width, "height": height, "deviceScaleFactor": 0, "mobile": false}),
            false,
        ),
    ]
}

/// Decodes screencast frames in order into a queue of one, and acknowledges each one only once
/// it is in the queue: a slow consumer slows the browser instead of piling up pictures, and
/// never holds back the control events, which have a queue of their own. Every picture has the
/// scale the browser started with: it keeps that while it runs, whatever the window's does.
fn spawn_frames(
    pipe: &PipeConnection,
    session: &str,
    scale: f32,
    pictures: mpsc::Sender<Frame>,
    quiet: Arc<AtomicBool>,
) -> mpsc::UnboundedSender<(i64, String)> {
    let (sender, mut receiver) = mpsc::unbounded_channel::<(i64, String)>();
    let pipe = pipe.clone();
    let session = session.to_owned();
    tokio::spawn(async move {
        while let Some((ack, data)) = receiver.recv().await {
            if !quiet.load(Ordering::Relaxed) {
                let decoded = tokio::task::spawn_blocking(move || decode_png(&data, scale)).await;
                // The decode takes a while; the session may have ended meanwhile.
                if let Ok(Some(frame)) = decoded
                    && !quiet.load(Ordering::Relaxed)
                    && pictures.send(frame).await.is_err()
                {
                    break;
                }
            }
            let _ = pipe
                .call(
                    "Page.screencastFrameAck",
                    json!({"sessionId": ack}),
                    Some(&session),
                )
                .await;
        }
    });
    sender
}

/// Merges the control events and the pictures into the consumer's queue. Control events go first;
/// after `Gone` no picture follows. Only this task waits for the consumer.
fn spawn_pump(
    mut control: mpsc::UnboundedReceiver<Event>,
    mut pictures: mpsc::Receiver<Frame>,
    out: mpsc::Sender<Event>,
) {
    tokio::spawn(async move {
        let mut gone = false;
        loop {
            tokio::select! {
                biased;
                // The consumer is gone: end, so the browser stops even on an idle page.
                () = out.closed() => break,
                event = control.recv() => {
                    let Some(event) = event else { break };
                    gone |= matches!(event, Event::Gone(_));
                    if out.send(event).await.is_err() {
                        break;
                    }
                    if gone {
                        pictures.close();
                    }
                }
                Some(frame) = pictures.recv(), if !gone => {
                    if out.send(Event::Frame(frame)).await.is_err() {
                        break;
                    }
                }
            }
        }
    });
}

/// Runs the calls it is given one after the other, so keystrokes and pointer moves reach the page
/// in order without the actor waiting for the page to answer each one: a page stuck in a dialog
/// holds its answers back.
fn spawn_ordered_calls(
    pipe: &PipeConnection,
    session: &str,
) -> mpsc::UnboundedSender<(&'static str, Value, bool)> {
    let (sender, mut receiver) = mpsc::unbounded_channel::<(&'static str, Value, bool)>();
    let pipe = pipe.clone();
    let session = session.to_owned();
    tokio::spawn(async move {
        while let Some((method, params, browser_level)) = receiver.recv().await {
            let target = if browser_level {
                None
            } else {
                Some(session.as_str())
            };
            if pipe.call(method, params, target).await.is_err() && pipe.is_closed() {
                break;
            }
        }
    });
    sender
}

fn decode_png(data: &str, scale: f32) -> Option<Frame> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .ok()?;
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buffer = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buffer).ok()?;
    buffer.truncate(info.buffer_size());
    let bgra = match info.color_type {
        png::ColorType::Rgba => {
            for pixel in buffer.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
            buffer
        }
        png::ColorType::Rgb => {
            let mut bgra = Vec::with_capacity(buffer.len() / 3 * 4);
            for pixel in buffer.as_chunks::<3>().0 {
                bgra.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 255]);
            }
            bgra
        }
        _ => return None,
    };
    Some(Frame {
        width: info.width,
        height: info.height,
        scale,
        bgra,
    })
}

enum Internal {
    Navigated(Result<Value, String>),
}

struct Context {
    frame: String,
    default: bool,
    origin: String,
}

struct Actor {
    running: Running,
    control: mpsc::UnboundedSender<Event>,
    address: ServerAddress,
    session: String,
    window: i64,
    scale: f32,
    target: String,
    known_targets: HashSet<String>,
    input: InputState,
    downloads: Downloads,
    contexts: HashMap<i64, Context>,
    choosers: HashMap<u64, i64>,
    pending_downloads: HashMap<String, String>,
    select: Option<u64>,
    next_id: u64,
    gone: bool,
    /// Whether the screencast should run: the surface is in sight.
    visible: bool,
    quiet: Arc<AtomicBool>,
    frames: mpsc::UnboundedSender<(i64, String)>,
    calls: mpsc::UnboundedSender<(&'static str, Value, bool)>,
    internal: mpsc::UnboundedSender<Internal>,
    /// Held while the session lives; the lock goes with the file. Last, so it is dropped
    /// after the download folder.
    _lock: std::fs::File,
}

impl Actor {
    async fn run(
        mut self,
        mut commands: mpsc::UnboundedReceiver<Command>,
        mut page: mpsc::UnboundedReceiver<Value>,
        mut browser: mpsc::UnboundedReceiver<Value>,
        mut internal: mpsc::UnboundedReceiver<Internal>,
    ) {
        let mut closing = None;
        self.navigate_first(self.address.start_url().to_owned());
        loop {
            tokio::select! {
                command = commands.recv() => match command {
                    None => break,
                    Some(Command::Close(done)) => {
                        closing = Some(done);
                        break;
                    }
                    Some(command) => self.command(command),
                },
                event = page.recv() => match event {
                    Some(event) => self.page_event(event).await,
                    None => {
                        self.gone(Ended::Stopped).await;
                        break;
                    }
                },
                event = browser.recv() => match event {
                    Some(event) => self.browser_event(event).await,
                    None => {
                        self.gone(Ended::Stopped).await;
                        break;
                    }
                },
                Some(Internal::Navigated(result)) = internal.recv() => self.navigated(result).await,
                () = self.control.closed() => break,
            }
        }
        self.quiet.store(true, Ordering::Relaxed);
        self.running.stop().await;
        drop(self.downloads);
        if let Some(done) = closing {
            let _ = done.send(());
        }
    }

    /// Runs after the calls queued before it, in order.
    fn queue(&self, method: &'static str, params: Value) {
        let _ = self.calls.send((method, params, false));
    }

    /// Runs at once, not behind the queue: for answers a stuck page waits for.
    fn now(&self, method: &'static str, params: Value) {
        let pipe = self.running.pipe.clone();
        let session = self.session.clone();
        tokio::spawn(async move {
            let _ = pipe.call(method, params, Some(&session)).await;
        });
    }

    /// Stops and starts the screencast, in that order, behind the calls queued before. Starting
    /// sends the page's current picture even when nothing on it changes. Out of sight nothing
    /// starts.
    fn restart_screencast(&self) {
        if self.gone || !self.visible {
            return;
        }
        self.queue("Page.stopScreencast", json!({}));
        self.queue("Page.startScreencast", screencast());
    }

    /// A later navigation; its failure is not the server being unreachable.
    fn navigate(&self, url: String) {
        self.now("Page.navigate", json!({ "url": url }));
    }

    /// The first navigation: if it fails, the server cannot be reached.
    fn navigate_first(&self, url: String) {
        let pipe = self.running.pipe.clone();
        let session = self.session.clone();
        let internal = self.internal.clone();
        tokio::spawn(async move {
            let result = cdp(
                &pipe,
                "Page.navigate",
                json!({ "url": url }),
                Some(&session),
            )
            .await;
            let _ = internal.send(Internal::Navigated(result));
        });
    }

    async fn navigated(&mut self, result: Result<Value, String>) {
        match result {
            Ok(value) => {
                if let Some(error) = value["errorText"].as_str() {
                    self.gone(navigation_failed(error)).await;
                }
            }
            Err(_) => self.gone(Ended::LoadFailed).await,
        }
    }

    /// Never waits: a consumer that does not read must not stop the browser from closing.
    fn emit(&self, event: Event) {
        let _ = self.control.send(event);
    }

    async fn gone(&mut self, reason: Ended) {
        if self.gone {
            return;
        }
        self.gone = true;
        self.quiet.store(true, Ordering::Relaxed);
        self.queue("Page.stopScreencast", json!({}));
        self.emit(Event::Gone(reason));
    }

    fn command(&mut self, command: Command) {
        if self.gone {
            return;
        }
        match command {
            Command::Resize(size) => {
                let scale = if size.scale > 0.0 { size.scale } else { 1.0 };
                let width = ((size.width as f32 / scale).round() as u32).max(1);
                let height = ((size.height as f32 / scale).round() as u32).max(1);
                for (method, params, browser_level) in
                    viewport_calls(self.window, self.scale, width, height)
                {
                    let _ = self.calls.send((method, params, browser_level));
                }
            }
            Command::Input(input) => {
                for call in self.input.translate(input, Instant::now()) {
                    self.queue(call.method, call.params);
                }
            }
            Command::FilesPicked(id, paths) => {
                if let Some(node) = self.choosers.remove(&id) {
                    let files: Vec<&str> = paths.iter().filter_map(|path| path.to_str()).collect();
                    self.now(
                        "DOM.setFileInputFiles",
                        json!({"files": files, "backendNodeId": node}),
                    );
                }
            }
            Command::Selected(id, choice) => {
                if self.select == Some(id) {
                    self.select = None;
                    if let Some(index) = choice {
                        self.queue(
                            "Runtime.evaluate",
                            json!({"expression": format!("window.__wardenPick({index})"),
                                   "userGesture": true}),
                        );
                    }
                }
            }
            Command::Visible(visible) => {
                if self.visible != visible {
                    self.visible = visible;
                    if visible {
                        self.restart_screencast();
                    } else {
                        self.queue("Page.stopScreencast", json!({}));
                    }
                }
            }
            Command::Close(_) => {}
        }
    }

    async fn page_event(&mut self, event: Value) {
        let params = &event["params"];
        match event["method"].as_str().unwrap_or_default() {
            "Page.screencastFrame" => {
                if let (Some(ack), Some(data)) =
                    (params["sessionId"].as_i64(), params["data"].as_str())
                {
                    let _ = self.frames.send((ack, data.to_owned()));
                }
            }
            "Runtime.executionContextCreated" => {
                let context = &params["context"];
                if let Some(id) = context["id"].as_i64() {
                    self.contexts.insert(
                        id,
                        Context {
                            frame: context["auxData"]["frameId"]
                                .as_str()
                                .unwrap_or_default()
                                .to_owned(),
                            default: context["auxData"]["isDefault"].as_bool().unwrap_or(false),
                            origin: context["origin"].as_str().unwrap_or_default().to_owned(),
                        },
                    );
                }
            }
            "Runtime.executionContextDestroyed" => {
                if let Some(id) = params["executionContextId"].as_i64() {
                    self.contexts.remove(&id);
                }
            }
            "Runtime.executionContextsCleared" => self.contexts.clear(),
            "Runtime.bindingCalled" => self.binding(params).await,
            "Fetch.requestPaused" => self.request_paused(params).await,
            "Page.windowOpen" => {
                if let Some(url) = params["url"].as_str() {
                    self.leave_for(url).await;
                }
            }
            "Page.frameNavigated" => {
                let frame = &params["frame"];
                if frame["id"].as_str() == Some(&self.target) && frame.get("parentId").is_none() {
                    let url = frame["url"].as_str().unwrap_or_default();
                    if url.starts_with("chrome-error:") {
                        self.gone(Ended::Unreachable).await;
                    } else if url != "about:blank" && !self.address.allows(url) {
                        self.navigate(self.address.start_url().to_owned());
                    }
                }
            }
            // Each new document gets a renderer of its own and the screencast follows it there,
            // but it can miss the new document's first paints: a page that then stays still
            // never sends a picture. Restarting it once the document has loaded sends one.
            "Page.loadEventFired" => self.restart_screencast(),
            "Page.fileChooserOpened" => {
                if let Some(node) = params["backendNodeId"].as_i64() {
                    let id = self.take_id();
                    self.choosers.insert(id, node);
                    let multiple = params["mode"].as_str() == Some("selectMultiple");
                    self.emit(Event::PickFiles { id, multiple });
                }
            }
            // A dialog holds the page (and its answers to input) until someone closes it; the
            // vault uses none, so close it unanswered.
            "Page.javascriptDialogOpening" => {
                self.now("Page.handleJavaScriptDialog", json!({"accept": false}));
            }
            "Inspector.targetCrashed" => self.gone(Ended::Crashed).await,
            _ => {}
        }
    }

    async fn browser_event(&mut self, event: Value) {
        let params = &event["params"];
        match event["method"].as_str().unwrap_or_default() {
            "Target.targetCreated" => {
                let info = &params["targetInfo"];
                let id = info["targetId"].as_str().unwrap_or_default();
                if info["type"].as_str() == Some("page")
                    && !id.is_empty()
                    && !self.known_targets.contains(id)
                {
                    // A new window: never shown. `Page.windowOpen` told us where it went.
                    let pipe = self.running.pipe.clone();
                    let id = id.to_owned();
                    tokio::spawn(async move {
                        let _ = pipe
                            .call("Target.closeTarget", json!({"targetId": id}), None)
                            .await;
                    });
                }
            }
            "Target.attachedToTarget" => self.attached(params),
            "Target.targetCrashed" => {
                if params["targetId"].as_str() == Some(&self.target) {
                    self.gone(Ended::Crashed).await;
                }
            }
            "Target.detachedFromTarget" => {
                if params["sessionId"].as_str() == Some(&self.session) {
                    self.gone(Ended::Closed).await;
                }
            }
            "Browser.downloadWillBegin" => {
                if let Some(guid) = params["guid"].as_str() {
                    if download_allowed(&self.address, params["url"].as_str().unwrap_or_default()) {
                        let name =
                            clean_file_name(params["suggestedFilename"].as_str().unwrap_or(""));
                        self.pending_downloads.insert(guid.to_owned(), name);
                    } else {
                        let pipe = self.running.pipe.clone();
                        let guid = guid.to_owned();
                        tokio::spawn(async move {
                            let _ = pipe
                                .call("Browser.cancelDownload", json!({"guid": guid}), None)
                                .await;
                        });
                    }
                }
            }
            "Browser.downloadProgress" => {
                let guid = params["guid"].as_str().unwrap_or_default();
                match params["state"].as_str() {
                    Some("completed") => {
                        if let Some(name) = self.pending_downloads.remove(guid) {
                            let id = self.take_id();
                            let temp = self.downloads.path().join(guid);
                            self.emit(Event::SaveFile { id, name, temp });
                        }
                    }
                    Some("canceled") => {
                        self.pending_downloads.remove(guid);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// A target the page opened, paused before it runs. A window is closed unseen; a frame of
    /// another site or a worker has to be let go on, or it would wait for a debugger forever.
    fn attached(&self, params: &Value) {
        let pipe = self.running.pipe.clone();
        let info = &params["targetInfo"];
        if info["type"].as_str() == Some("page") {
            let id = info["targetId"]
                .as_str()
                .filter(|id| !self.known_targets.contains(*id));
            if let Some(id) = id {
                let id = id.to_owned();
                tokio::spawn(async move {
                    let _ = pipe
                        .call("Target.closeTarget", json!({"targetId": id}), None)
                        .await;
                });
            }
        } else if params["waitingForDebugger"].as_bool().unwrap_or(false)
            && let Some(session) = params["sessionId"].as_str()
        {
            let session = session.to_owned();
            tokio::spawn(async move {
                let _ = pipe
                    .call("Runtime.runIfWaitingForDebugger", json!({}), Some(&session))
                    .await;
            });
        }
    }

    fn take_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// The page wants to go to `url` in a window of its own, or the top frame wants to leave:
    /// the server's own origin loads here, another https address goes to the system browser,
    /// anything else is dropped.
    async fn leave_for(&mut self, url: &str) {
        if self.address.allows(url) {
            self.navigate(url.to_owned());
        } else if url.starts_with("https://") {
            self.emit(Event::OpenUrl(url.to_owned()));
        }
    }

    async fn request_paused(&mut self, params: &Value) {
        let Some(request) = params["requestId"].as_str() else {
            return;
        };
        let url = params["request"]["url"].as_str().unwrap_or_default();
        let top = params["frameId"].as_str() == Some(&self.target);
        if top && !self.address.allows(url) {
            // An empty answer makes the navigation a no-op: the page stays where it is.
            self.now(
                "Fetch.fulfillRequest",
                json!({"requestId": request, "responseCode": 204, "responseHeaders": []}),
            );
            if url.starts_with("https://") {
                self.emit(Event::OpenUrl(url.to_owned()));
            }
        } else {
            self.now("Fetch.continueRequest", json!({"requestId": request}));
        }
    }

    /// A report of the page script. Only the server's own top frame is believed.
    async fn binding(&mut self, params: &Value) {
        if params["name"].as_str() != Some(BINDING) {
            return;
        }
        let trusted = params["executionContextId"]
            .as_i64()
            .and_then(|id| self.contexts.get(&id))
            .is_some_and(|context| {
                context.default
                    && context.frame == self.target
                    && context.origin == self.address.origin()
            });
        if !trusted {
            return;
        }
        let Some(report) = params["payload"]
            .as_str()
            .filter(|payload| payload.len() <= MAX_COPY + 1024)
            .and_then(|payload| serde_json::from_str::<Value>(payload).ok())
        else {
            return;
        };
        match report["k"].as_str() {
            Some("copy") => {
                // A copy of nothing would only wipe what the user has on the clipboard.
                if let Some(text) = report["text"]
                    .as_str()
                    .filter(|text| !text.is_empty() && text.len() <= MAX_COPY)
                {
                    self.emit(Event::Copy(Secret::new(text.to_owned())));
                }
            }
            Some("cursor") => {
                let cursor = pointer(report["v"].as_str().unwrap_or_default());
                self.emit(Event::Cursor(cursor));
            }
            Some("ime") => {
                let area = rect(&report["rect"]);
                self.emit(Event::ImeArea(area));
            }
            Some("select") => {
                let (Some(options), Some(rect)) =
                    (report["options"].as_array(), rect(&report["rect"]))
                else {
                    return;
                };
                let options: Vec<String> = options
                    .iter()
                    .take(MAX_OPTIONS)
                    .map(|label| {
                        label
                            .as_str()
                            .unwrap_or_default()
                            .chars()
                            .take(MAX_OPTION_LABEL)
                            .collect()
                    })
                    .collect();
                let selected = report["selected"].as_u64().unwrap_or(0) as usize;
                let id = self.take_id();
                self.select = Some(id);
                self.emit(Event::Select {
                    id,
                    options,
                    selected,
                    rect,
                });
            }
            _ => {}
        }
    }
}

/// Only the server's own downloads are kept: its origin, or a `blob:` its page made.
fn download_allowed(address: &ServerAddress, url: &str) -> bool {
    address.allows(url)
        || url
            .strip_prefix("blob:")
            .is_some_and(|inner| address.allows(inner))
}

/// Why the first load failed, from the browser's error text (`net::ERR_...`): an untrusted
/// certificate, or a server that cannot be reached.
fn navigation_failed(error: &str) -> Ended {
    if error.starts_with("net::ERR_CERT_") {
        Ended::Certificate
    } else {
        Ended::Unreachable
    }
}

fn rect(value: &Value) -> Option<[f32; 4]> {
    let numbers = value.as_array()?;
    if numbers.len() != 4 {
        return None;
    }
    let mut out = [0.0; 4];
    for (slot, number) in out.iter_mut().zip(numbers) {
        *slot = number.as_f64().filter(|number| number.is_finite())? as f32;
    }
    Some(out)
}

fn pointer(css: &str) -> Pointer {
    match css {
        "pointer" => Pointer::Pointer,
        "text" | "vertical-text" => Pointer::Text,
        "crosshair" => Pointer::Crosshair,
        "grab" => Pointer::Grab,
        "grabbing" => Pointer::Grabbing,
        "col-resize" | "ew-resize" | "e-resize" | "w-resize" => Pointer::ResizeColumn,
        "row-resize" | "ns-resize" | "n-resize" | "s-resize" => Pointer::ResizeRow,
        "not-allowed" | "no-drop" => Pointer::NotAllowed,
        "none" => Pointer::None,
        _ => Pointer::Default,
    }
}

/// A file name the server suggested, reduced to a plain name: no folders, no control characters.
fn clean_file_name(suggested: &str) -> String {
    let name: String = Path::new(suggested)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let name = name.trim().trim_start_matches('.').to_owned();
    if name.is_empty() {
        "download".to_owned()
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(test_spki: Option<&str>) -> Config {
        Config {
            executable: None,
            profile: PathBuf::from("/tmp/p"),
            address: ServerAddress::parse("https://vault.example.test", false).unwrap(),
            scale: 1.5,
            test_spki: test_spki.map(str::to_owned),
            env: Vec::new(),
        }
    }

    #[test]
    fn a_download_is_accepted_only_from_the_servers_own_origin() {
        let address = ServerAddress::parse("https://vault.example.test", false).unwrap();
        for url in [
            "https://vault.example.test/api/attachments/1",
            "blob:https://vault.example.test/1234-abcd",
        ] {
            assert!(download_allowed(&address, url), "{url}");
        }
        for url in [
            "https://evil.test/x.bin",
            "blob:https://evil.test/1234",
            "blob:https://vault.example.test.evil.test/1",
            "data:text/plain,hi",
            "http://vault.example.test/x",
            "",
        ] {
            assert!(!download_allowed(&address, url), "{url}");
        }
    }

    #[test]
    fn the_browser_is_started_on_a_pipe_without_keyring_or_port() {
        let args: Vec<String> = arguments(&config(None))
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"--remote-debugging-pipe".to_owned()));
        assert!(args.contains(&"--password-store=basic".to_owned()));
        assert!(args.contains(&"--force-device-scale-factor=1.5".to_owned()));
        assert!(args.contains(&"--user-data-dir=/tmp/p".to_owned()));
        assert!(!args.iter().any(|arg| arg.contains("remote-debugging-port")));
        assert!(!args.iter().any(|arg| arg.contains("spki")));
        let with: Vec<String> = arguments(&config(Some("abc=")))
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(with.contains(&"--ignore-certificate-errors-spki-list=abc=".to_owned()));
    }

    fn resolver_rules(address: &str) -> String {
        let mut config = config(None);
        config.address = ServerAddress::parse(address, false).unwrap();
        arguments(&config)
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .find_map(|arg| {
                arg.strip_prefix("--host-resolver-rules=")
                    .map(str::to_owned)
            })
            .expect("the browser starts with resolver rules")
    }

    #[test]
    fn googles_domains_do_not_resolve_but_the_vault_host_always_does() {
        let rules = resolver_rules("https://vault.example.test");
        for domain in [
            "google.com",
            "googleapis.com",
            "gstatic.com",
            "gvt1.com",
            "googleusercontent.com",
        ] {
            assert!(
                rules.contains(&format!("MAP {domain} ~NOTFOUND")),
                "{domain}"
            );
            assert!(
                rules.contains(&format!("MAP *.{domain} ~NOTFOUND")),
                "*.{domain}"
            );
        }
        assert!(rules.contains("EXCLUDE vault.example.test"));
        // The vault on one of those domains: its exclusion comes before the blocks.
        let rules = resolver_rules("https://vault.googleusercontent.com:8443/");
        let exclude = rules.find("EXCLUDE vault.googleusercontent.com").unwrap();
        assert!(exclude < rules.find("MAP ").unwrap());
        assert!(!rules.contains("8443"));
    }

    #[test]
    fn a_suggested_download_name_cannot_leave_its_folder() {
        assert_eq!(clean_file_name("../../etc/passwd"), "passwd");
        assert_eq!(clean_file_name("/abs/x.txt"), "x.txt");
        assert_eq!(clean_file_name(".."), "download");
        assert_eq!(clean_file_name(""), "download");
        assert_eq!(clean_file_name("att-up.bin"), "att-up.bin");
        assert_eq!(clean_file_name(".bashrc"), "bashrc");
    }

    #[test]
    fn a_failed_first_load_says_whether_the_certificate_or_the_server_is_at_fault() {
        for error in [
            "net::ERR_CERT_AUTHORITY_INVALID",
            "net::ERR_CERT_COMMON_NAME_INVALID",
            "net::ERR_CERT_DATE_INVALID",
        ] {
            assert_eq!(navigation_failed(error), Ended::Certificate, "{error}");
        }
        for error in [
            "net::ERR_CONNECTION_REFUSED",
            "net::ERR_NAME_NOT_RESOLVED",
            "net::ERR_CONNECTION_TIMED_OUT",
            "",
        ] {
            assert_eq!(navigation_failed(error), Ended::Unreachable, "{error}");
        }
    }
}

#[cfg(test)]
mod lock_tests {
    #[test]
    fn locking_a_profile_creates_the_folders_above_it() {
        let dir = tempfile::tempdir().unwrap();
        assert!(super::lock_profile(&dir.path().join("a/b/profile")).is_ok());
    }
}

#[cfg(test)]
mod order_tests {
    use super::*;
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

    /// The next NUL-ended frame the app wrote to the browser's end of the pipe.
    async fn next_frame(reader: &mut (impl AsyncRead + Unpin), buffer: &mut Vec<u8>) -> Value {
        loop {
            if let Some(end) = buffer.iter().position(|byte| *byte == 0) {
                let frame: Vec<u8> = buffer.drain(..=end).collect();
                return serde_json::from_slice(&frame[..end]).unwrap();
            }
            let mut chunk = [0; 4096];
            let count = reader.read(&mut chunk).await.unwrap();
            assert!(count > 0, "the pipe closed");
            buffer.extend_from_slice(&chunk[..count]);
        }
    }

    // Time is paused: it moves on only when every task waits, so a call sent before the one
    // ahead of it was answered would be on the pipe by then.
    #[tokio::test(start_paused = true)]
    async fn input_reaches_the_page_one_call_at_a_time_in_the_order_sent() {
        let (app, browser) = tokio::io::duplex(64 * 1024);
        let (app_reader, app_writer) = tokio::io::split(app);
        let (mut reader, mut writer) = tokio::io::split(browser);
        let pipe = PipeConnection::new(app_reader, app_writer);
        let calls = spawn_ordered_calls(&pipe, "page");
        let mut state = InputState::default();
        for input in [
            Input::Text("a".into()),
            Input::Preedit("^".into()),
            Input::Text("ê".into()),
            Input::Paste("bc".into()),
        ] {
            for call in state.translate(input, Instant::now()) {
                calls.send((call.method, call.params, false)).unwrap();
            }
        }
        let mut buffer = Vec::new();
        let mut seen = Vec::new();
        for _ in 0..4 {
            let call = next_frame(&mut reader, &mut buffer).await;
            assert_eq!(call["sessionId"], "page");
            seen.push((call["method"].clone(), call["params"]["text"].clone()));
            // A slow page: nothing else may go out before this call is answered.
            tokio::time::sleep(Duration::from_secs(5)).await;
            let mut byte = [0; 1];
            let quiet = tokio::time::timeout(Duration::from_secs(1), reader.read(&mut byte)).await;
            assert!(
                buffer.is_empty() && quiet.is_err(),
                "a call went out before the one ahead of it was answered"
            );
            let mut answer = json!({"id": call["id"], "result": {}})
                .to_string()
                .into_bytes();
            answer.push(0);
            writer.write_all(&answer).await.unwrap();
        }
        assert_eq!(
            seen,
            [
                (json!("Input.insertText"), json!("a")),
                (json!("Input.imeSetComposition"), json!("^")),
                (json!("Input.insertText"), json!("ê")),
                (json!("Input.insertText"), json!("bc")),
            ]
        );
    }
}
