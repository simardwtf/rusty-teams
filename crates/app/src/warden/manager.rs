//! Starts, replaces and ends the vault browser, without GPUI and without Chromium (the engine
//! is behind a trait), so what happens around a start is tested with a fake one.
//!
//! The page's `start` runs on the UI thread and must not wait: [`Manager::open`] returns a
//! [`Source`] at once. A task on the app's runtime does the rest. It takes its turn behind the
//! previous session (one browser holds the profile at a time), waits for the page's first size
//! (the scale is fixed when the browser starts), starts the browser and then carries input in and
//! pictures out. Input that arrives before the browser is ready is kept: the newest size and
//! everything else in order.

use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use surface::{Ended, Event, Input, Size};
use tokio::runtime::Handle;
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};

use crate::surface::Source;

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// Why the browser did not start, without the engine's own types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    NoBrowser,
    /// Another session holds the profile.
    InUse,
    Unsupported,
    Other,
}

/// What a browser needs to start.
#[derive(Clone, Debug, PartialEq)]
pub struct Launch {
    pub address: String,
    pub profile: PathBuf,
    /// Taken from the page's first size.
    pub scale: f32,
    pub test_spki: Option<String>,
}

/// The texts a failed start shows, translated by the caller: the task runs on another thread.
#[derive(Clone, Debug)]
pub struct Texts {
    pub no_browser: String,
    pub in_use: String,
    pub could_not_start: String,
}

impl Texts {
    fn for_failure(&self, failure: Failure) -> &str {
        match failure {
            Failure::NoBrowser => &self.no_browser,
            Failure::InUse => &self.in_use,
            Failure::Unsupported | Failure::Other => &self.could_not_start,
        }
    }
}

/// Ends the browser process at once; callable from any thread.
pub type KillHandle = Arc<dyn Fn() + Send + Sync>;

/// A running browser.
pub trait Running: Send {
    fn resize(&self, size: Size);
    fn send(&self, input: Input);
    fn files_picked(&self, id: u64, paths: Vec<PathBuf>);
    fn selected(&self, id: u64, index: Option<usize>);
    fn set_visible(&self, visible: bool);
    fn kill_handle(&self) -> KillHandle;
    /// Stops the browser and waits until it is gone.
    fn close(self: Box<Self>) -> BoxFuture<()>;
}

pub type Started = (Box<dyn Running>, mpsc::Receiver<Event>);

pub trait Engine: Send + Sync {
    /// Takes the lock a browser holds on the profile; held until dropped. [`Failure::InUse`] when
    /// a browser has it.
    fn lock_profile(&self, profile: &Path) -> Result<Box<dyn Send>, Failure>;
    fn start(&self, launch: Launch) -> BoxFuture<Result<Started, Failure>>;
}

enum Command {
    Resize(Size),
    Input(Input),
    FilesPicked(u64, Vec<PathBuf>),
    Selected(u64, Option<usize>),
    Visible(bool),
}

/// What the page holds. Dropping it ends the session.
struct Link {
    commands: mpsc::UnboundedSender<Command>,
    cancel: Arc<watch::Sender<bool>>,
}

impl Source for Link {
    fn resize(&mut self, size: Size) {
        let _ = self.commands.send(Command::Resize(size));
    }

    fn send(&mut self, input: Input) {
        let _ = self.commands.send(Command::Input(input));
    }

    fn files_picked(&mut self, id: u64, paths: Vec<PathBuf>) {
        let _ = self.commands.send(Command::FilesPicked(id, paths));
    }

    fn selected(&mut self, id: u64, index: Option<usize>) {
        let _ = self.commands.send(Command::Selected(id, index));
    }

    fn set_visible(&mut self, visible: bool) {
        let _ = self.commands.send(Command::Visible(visible));
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.cancel.send_replace(true);
    }
}

pub struct Manager {
    engine: Arc<dyn Engine>,
    runtime: Handle,
    /// Held by a session from before its browser starts until the browser is gone, and by a
    /// forget while it deletes. Waiting for it is waiting for the profile.
    turn: Arc<AsyncMutex<()>>,
    /// The newest session; a new one or a forget ends it.
    current: Mutex<Option<Arc<watch::Sender<bool>>>>,
    /// Kills the running browser, for a quit that cannot wait.
    kill: Arc<Mutex<Option<KillHandle>>>,
    /// How many forgets are asked for and not done; a new session waits until there are none.
    forgets: Arc<watch::Sender<usize>>,
}

impl Manager {
    pub fn new(engine: Arc<dyn Engine>, runtime: Handle) -> Arc<Manager> {
        Arc::new(Manager {
            engine,
            runtime,
            turn: Arc::new(AsyncMutex::new(())),
            current: Mutex::new(None),
            kill: Arc::new(Mutex::new(None)),
            forgets: Arc::new(watch::channel(0).0),
        })
    }

    /// A new session that ends the one before it. Returns at once; a failure arrives as
    /// [`Event::Gone`].
    pub fn open(&self, launch: Launch, texts: Texts) -> (Box<dyn Source>, mpsc::Receiver<Event>) {
        let (cancel, cancelled) = watch::channel(false);
        let cancel = Arc::new(cancel);
        self.end_current(Some(cancel.clone()));
        let (commands, command_receiver) = mpsc::unbounded_channel();
        let (out, events) = mpsc::channel(2);
        self.runtime.spawn(run(
            self.engine.clone(),
            Turn {
                turn: self.turn.clone(),
                kill: self.kill.clone(),
                forgets: self.forgets.subscribe(),
            },
            launch,
            texts,
            command_receiver,
            out,
            cancelled,
        ));
        (Box::new(Link { commands, cancel }), events)
    }

    fn end_current(&self, next: Option<Arc<watch::Sender<bool>>>) {
        let previous = std::mem::replace(
            &mut *self.current.lock().unwrap_or_else(|e| e.into_inner()),
            next,
        );
        if let Some(previous) = previous {
            previous.send_replace(true);
        }
    }

    /// "Forget this device": ends the session at once. The future it returns waits until the
    /// browser is gone and deletes the profile folder with its `.downloads` and `.lock`
    /// siblings, nothing else. A session asked for after this call, even before the future
    /// runs, waits until the forget is done and then starts on the fresh profile.
    pub fn forget(&self, profile: &Path) -> impl Future<Output = io::Result<()>> + Send + 'static {
        self.end_current(None);
        let pending = PendingForget::new(self.forgets.clone());
        let (engine, turn, profile) = (self.engine.clone(), self.turn.clone(), profile.to_owned());
        async move {
            let _pending = pending;
            let _turn = turn.lock().await;
            // The same lock a session holds: never delete under another holder (another Teams).
            let _lock = engine
                .lock_profile(&profile)
                .map_err(|failure| match failure {
                    Failure::InUse => {
                        io::Error::new(io::ErrorKind::WouldBlock, "the profile is in use")
                    }
                    _ => io::Error::other("the profile cannot be locked"),
                })?;
            let mut result = Ok(());
            for path in owned_paths(&profile) {
                let removed = match tokio::fs::symlink_metadata(&path).await {
                    Ok(meta) if meta.is_dir() => tokio::fs::remove_dir_all(&path).await,
                    Ok(_) => tokio::fs::remove_file(&path).await,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err(error),
                };
                if let Err(error) = removed {
                    result = Err(error);
                }
            }
            result
        }
    }

    /// Ends the session and waits until its browser is gone.
    pub async fn shutdown(&self) {
        self.end_current(None);
        let _turn = self.turn.lock().await;
    }

    /// [`shutdown`](Self::shutdown) for the quit: waits at most `limit` on the calling thread.
    pub fn shutdown_blocking(self: &Arc<Self>, limit: Duration) {
        let (done, finished) = std::sync::mpsc::channel();
        let manager = self.clone();
        self.runtime.spawn(async move {
            manager.shutdown().await;
            let _ = done.send(());
        });
        if finished.recv_timeout(limit).is_err() {
            // The browser did not go in time: the process ends right after this.
            let kill = self.kill.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some(kill) = kill {
                kill();
            }
        }
    }
}

/// The profile folder and the two names the browser keeps beside it.
pub fn owned_paths(profile: &Path) -> [PathBuf; 3] {
    let beside = |suffix: &str| {
        let mut name = profile.file_name().unwrap_or_default().to_owned();
        name.push(suffix);
        profile.with_file_name(name)
    };
    [profile.to_owned(), beside(".downloads"), beside(".lock")]
}

/// What a session task shares with the manager: the turn on the profile, the forgets ahead of it
/// and the kill switch.
struct Turn {
    turn: Arc<AsyncMutex<()>>,
    kill: Arc<Mutex<Option<KillHandle>>>,
    /// How many forgets are asked for and not done yet.
    forgets: watch::Receiver<usize>,
}

/// A forget that was asked for and is not done. While one is, a new session waits before it takes
/// its turn, so it never gets the profile ahead of a forget asked for before it.
struct PendingForget(Arc<watch::Sender<usize>>);

impl PendingForget {
    fn new(pending: Arc<watch::Sender<usize>>) -> PendingForget {
        pending.send_modify(|count| *count += 1);
        PendingForget(pending)
    }
}

impl Drop for PendingForget {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
    }
}

async fn run(
    engine: Arc<dyn Engine>,
    shared: Turn,
    mut launch: Launch,
    texts: Texts,
    mut commands: mpsc::UnboundedReceiver<Command>,
    out: mpsc::Sender<Event>,
    mut cancelled: watch::Receiver<bool>,
) {
    let Turn {
        turn,
        kill,
        mut forgets,
    } = shared;
    // A forget asked for before this session goes first: the browser starts on the fresh profile.
    tokio::select! {
        biased;
        _ = cancelled.wait_for(|ended| *ended) => return,
        _ = forgets.wait_for(|pending| *pending == 0) => {}
    }
    // Behind the session before this one: it has the profile until its browser is gone.
    let _turn = turn.lock_owned().await;
    if *cancelled.borrow() {
        return;
    }
    // The scale is fixed when the browser starts: wait for the page's first size.
    let mut queued = Vec::new();
    loop {
        tokio::select! {
            biased;
            _ = cancelled.wait_for(|ended| *ended) => return,
            command = commands.recv() => match command {
                None => return,
                Some(Command::Resize(size)) => {
                    launch.scale = size.scale;
                    queued.push(Command::Resize(size));
                    break;
                }
                Some(other) => queued.push(other),
            },
        }
    }
    // Dropping a start in progress ends its browser (a dropped session kills its child).
    let started = tokio::select! {
        biased;
        _ = cancelled.wait_for(|ended| *ended) => return,
        started = engine.start(launch) => started,
    };
    let (running, mut events) = match started {
        Ok(started) => started,
        Err(failure) => {
            let _ = out
                .send(Event::Gone(Ended::NotStarted(
                    texts.for_failure(failure).to_owned(),
                )))
                .await;
            return;
        }
    };
    *kill.lock().unwrap_or_else(|e| e.into_inner()) = Some(running.kill_handle());
    while let Ok(command) = commands.try_recv() {
        queued.push(command);
    }
    let latest = queued.iter().rev().find_map(|command| match command {
        Command::Resize(size) => Some(*size),
        _ => None,
    });
    if let Some(size) = latest {
        running.resize(size);
    }
    for command in queued {
        apply(&*running, command, false);
    }
    loop {
        let next = tokio::select! {
            biased;
            _ = cancelled.wait_for(|ended| *ended) => break,
            command = commands.recv() => match command {
                None => break,
                Some(command) => Next::Command(command),
            },
            event = events.recv() => match event {
                None => break,
                Some(event) => Next::Event(event),
            },
        };
        match next {
            Next::Command(command) => apply(&*running, command, true),
            // A page that does not take pictures must not hold up the end of the session.
            Next::Event(event) => tokio::select! {
                sent = out.send(event) => if sent.is_err() { break },
                _ = cancelled.wait_for(|ended| *ended) => break,
            },
        }
    }
    running.close().await;
    *kill.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

enum Next {
    Command(Command),
    Event(Event),
}

fn apply(running: &dyn Running, command: Command, resizes: bool) {
    match command {
        Command::Resize(size) if resizes => running.resize(size),
        Command::Resize(_) => {}
        Command::Input(input) => running.send(input),
        Command::FilesPicked(id, paths) => running.files_picked(id, paths),
        Command::Selected(id, index) => running.selected(id, index),
        Command::Visible(visible) => running.set_visible(visible),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::sync::Notify;

    use super::*;

    #[derive(Default)]
    struct Fake {
        starts: AtomicUsize,
        running: AtomicUsize,
        most_running: AtomicUsize,
        closed: AtomicUsize,
        scales: Mutex<Vec<f32>>,
        calls: Arc<Mutex<Vec<String>>>,
        /// Holds a start until released.
        hold: Mutex<Option<Arc<Notify>>>,
        fail: Mutex<Option<Failure>>,
        /// Another holder has the profile.
        locked: std::sync::atomic::AtomicBool,
        killed: AtomicUsize,
        slow_close: std::sync::atomic::AtomicBool,
        dropped_starts: AtomicUsize,
    }

    struct StartGuard(Arc<Fake>, bool);

    impl Drop for StartGuard {
        fn drop(&mut self) {
            if !self.1 {
                self.0.dropped_starts.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    struct FakeRunning {
        fake: Arc<Fake>,
        _events: mpsc::Sender<Event>,
    }

    impl Running for FakeRunning {
        fn resize(&self, size: Size) {
            self.fake
                .calls
                .lock()
                .unwrap()
                .push(format!("resize {}x{}", size.width, size.height));
        }

        fn send(&self, input: Input) {
            let text = match input {
                Input::Key { name, .. } => name,
                other => format!("{other:?}"),
            };
            self.fake.calls.lock().unwrap().push(text);
        }

        fn files_picked(&self, id: u64, _: Vec<PathBuf>) {
            self.fake.calls.lock().unwrap().push(format!("files {id}"));
        }

        fn selected(&self, id: u64, _: Option<usize>) {
            self.fake.calls.lock().unwrap().push(format!("select {id}"));
        }

        fn set_visible(&self, visible: bool) {
            let call = format!("visible {visible}");
            self.fake.calls.lock().unwrap().push(call);
        }

        fn kill_handle(&self) -> KillHandle {
            let fake = self.fake.clone();
            Arc::new(move || {
                fake.killed.fetch_add(1, Ordering::SeqCst);
            })
        }

        fn close(self: Box<Self>) -> BoxFuture<()> {
            Box::pin(async move {
                // The browser takes a moment to go.
                let wait = if self.fake.slow_close.load(Ordering::SeqCst) {
                    Duration::from_secs(30)
                } else {
                    Duration::from_millis(30)
                };
                tokio::time::sleep(wait).await;
                self.fake.running.fetch_sub(1, Ordering::SeqCst);
                self.fake.closed.fetch_add(1, Ordering::SeqCst);
            })
        }
    }

    struct FakeEngine(Arc<Fake>);

    impl Engine for FakeEngine {
        fn lock_profile(&self, _: &Path) -> Result<Box<dyn Send>, Failure> {
            if self.0.locked.load(Ordering::SeqCst) {
                Err(Failure::InUse)
            } else {
                Ok(Box::new(()))
            }
        }

        fn start(&self, launch: Launch) -> BoxFuture<Result<Started, Failure>> {
            let fake = self.0.clone();
            Box::pin(async move {
                fake.starts.fetch_add(1, Ordering::SeqCst);
                let mut guard = StartGuard(fake.clone(), false);
                fake.scales.lock().unwrap().push(launch.scale);
                let hold = fake.hold.lock().unwrap().clone();
                if let Some(hold) = hold {
                    hold.notified().await;
                }
                if let Some(failure) = *fake.fail.lock().unwrap() {
                    guard.1 = true;
                    return Err(failure);
                }
                guard.1 = true;
                let now = fake.running.fetch_add(1, Ordering::SeqCst) + 1;
                fake.most_running.fetch_max(now, Ordering::SeqCst);
                let (events, receiver) = mpsc::channel(2);
                let running: Box<dyn Running> = Box::new(FakeRunning {
                    fake: fake.clone(),
                    _events: events,
                });
                Ok((running, receiver))
            })
        }
    }

    fn texts() -> Texts {
        Texts {
            no_browser: "no browser".into(),
            in_use: "in use".into(),
            could_not_start: "could not start".into(),
        }
    }

    fn launch(profile: &Path) -> Launch {
        Launch {
            address: "https://vault.example.test/".into(),
            profile: profile.to_owned(),
            scale: 1.,
            test_spki: None,
        }
    }

    fn size(width: u32, scale: f32) -> Size {
        Size {
            width,
            height: 600,
            scale,
        }
    }

    fn key(name: &str) -> Input {
        Input::Key {
            name: name.into(),
            modifiers: Default::default(),
            down: true,
        }
    }

    fn manager(fake: &Arc<Fake>) -> Arc<Manager> {
        Manager::new(Arc::new(FakeEngine(fake.clone())), Handle::current())
    }

    async fn until(what: &str, mut done: impl FnMut() -> bool) {
        for _ in 0..400 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out waiting for {what}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn opening_twice_starts_one_browser() {
        let fake = Arc::new(Fake::default());
        let manager = manager(&fake);
        let dir = tempfile::tempdir().unwrap();
        // The second open comes before the first one began: the first never starts.
        let (mut first, _first_events) = manager.open(launch(dir.path()), texts());
        let (mut second, _second_events) = manager.open(launch(dir.path()), texts());
        first.resize(size(800, 1.));
        second.resize(size(800, 1.));
        until("the second browser", || {
            fake.running.load(Ordering::SeqCst) == 1
        })
        .await;
        assert_eq!(fake.starts.load(Ordering::SeqCst), 1);
        // A third replaces a running one: the old browser is gone before the new one starts.
        let (mut third, _third_events) = manager.open(launch(dir.path()), texts());
        third.resize(size(800, 1.));
        until("the third browser", || {
            fake.starts.load(Ordering::SeqCst) == 2 && fake.running.load(Ordering::SeqCst) == 1
        })
        .await;
        assert_eq!(fake.most_running.load(Ordering::SeqCst), 1);
        assert_eq!(fake.closed.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn quitting_closes_the_browser() {
        let fake = Arc::new(Fake::default());
        let manager = manager(&fake);
        let dir = tempfile::tempdir().unwrap();
        let (mut source, _events) = manager.open(launch(dir.path()), texts());
        source.resize(size(800, 2.));
        until("the browser", || fake.running.load(Ordering::SeqCst) == 1).await;
        let waiting = manager.clone();
        tokio::task::spawn_blocking(move || waiting.shutdown_blocking(Duration::from_secs(5)))
            .await
            .unwrap();
        assert_eq!(fake.running.load(Ordering::SeqCst), 0);
        assert_eq!(fake.closed.load(Ordering::SeqCst), 1);
        drop(source);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn forget_this_device_stops_the_browser_and_removes_only_its_profile() {
        let fake = Arc::new(Fake::default());
        let manager = manager(&fake);
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("warden-browser");
        std::fs::create_dir_all(profile.join("Default")).unwrap();
        std::fs::write(profile.join("Default/Preferences"), "{}").unwrap();
        let downloads = root.path().join("warden-browser.downloads");
        std::fs::create_dir(&downloads).unwrap();
        std::fs::write(downloads.join("guid"), "x").unwrap();
        std::fs::write(root.path().join("warden-browser.lock"), "").unwrap();
        for neighbour in ["warden-browser-2", "cache.sqlite3", "warden-browser.keep"] {
            std::fs::write(root.path().join(neighbour), "keep").unwrap();
        }
        std::fs::create_dir(root.path().join("warden-browser.downloads2")).unwrap();
        let (mut source, _events) = manager.open(launch(&profile), texts());
        source.resize(size(800, 1.));
        until("the browser", || fake.running.load(Ordering::SeqCst) == 1).await;
        manager.forget(&profile).await.unwrap();
        // Closed before anything was deleted: nothing runs and the whole set is gone.
        assert_eq!(fake.running.load(Ordering::SeqCst), 0);
        assert!(!profile.exists() && !downloads.exists());
        assert!(!root.path().join("warden-browser.lock").exists());
        let mut left: Vec<_> = std::fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "cache.sqlite3",
                "warden-browser-2",
                "warden-browser.downloads2",
                "warden-browser.keep"
            ]
        );
        // Nothing to forget is no error.
        manager.forget(&profile).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn forget_during_start_leaves_no_browser() {
        let fake = Arc::new(Fake::default());
        let hold = Arc::new(Notify::new());
        *fake.hold.lock().unwrap() = Some(hold.clone());
        let manager = manager(&fake);
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("warden-browser");
        std::fs::create_dir(&profile).unwrap();
        let (mut source, _events) = manager.open(launch(&profile), texts());
        source.resize(size(800, 1.));
        until("the start to begin", || {
            fake.starts.load(Ordering::SeqCst) == 1
        })
        .await;
        let forgetting = {
            let manager = manager.clone();
            let profile = profile.clone();
            tokio::spawn(async move { manager.forget(&profile).await })
        };
        // The start is dropped, so the forget does not wait for the browser to come up (its
        // child dies with the dropped start); it is never released.
        tokio::time::timeout(Duration::from_secs(5), forgetting)
            .await
            .expect("the forget waits for a start nobody wants")
            .unwrap()
            .unwrap();
        assert_eq!(fake.dropped_starts.load(Ordering::SeqCst), 1);
        assert_eq!(fake.running.load(Ordering::SeqCst), 0);
        assert!(!profile.exists());
        drop(source);
        // A session asked for after a forget starts fresh.
        *fake.hold.lock().unwrap() = None;
        let (mut again, _events) = manager.open(launch(&profile), texts());
        again.resize(size(800, 1.));
        until("a new browser", || fake.running.load(Ordering::SeqCst) == 1).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_forget_before_the_start_began_starts_no_browser() {
        let fake = Arc::new(Fake::default());
        let manager = manager(&fake);
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("warden-browser");
        let (_source, _events) = manager.open(launch(&profile), texts());
        // No size yet: the session waits for the page. The forget ends it.
        manager.forget(&profile).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(fake.starts.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn input_before_the_browser_is_ready_keeps_its_order_and_the_newest_size() {
        let fake = Arc::new(Fake::default());
        let hold = Arc::new(Notify::new());
        *fake.hold.lock().unwrap() = Some(hold.clone());
        let manager = manager(&fake);
        let dir = tempfile::tempdir().unwrap();
        let (mut source, _events) = manager.open(launch(dir.path()), texts());
        source.send(key("a"));
        source.resize(size(800, 1.5));
        source.send(key("b"));
        source.resize(size(900, 1.5));
        source.send(key("c"));
        until("the start", || fake.starts.load(Ordering::SeqCst) == 1).await;
        source.send(key("d"));
        source.resize(size(1000, 1.5));
        hold.notify_one();
        source.send(key("e"));
        until("every call", || fake.calls.lock().unwrap().len() >= 6).await;
        // The scale is the first size's.
        assert_eq!(*fake.scales.lock().unwrap(), [1.5]);
        let calls = fake.calls.lock().unwrap().clone();
        assert_eq!(calls[0], "resize 1000x600");
        assert_eq!(calls[1..], ["a", "b", "c", "d", "e"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn whether_the_page_is_in_sight_reaches_the_browser_in_order() {
        let fake = Arc::new(Fake::default());
        let manager = manager(&fake);
        let dir = tempfile::tempdir().unwrap();
        let (mut source, _events) = manager.open(launch(dir.path()), texts());
        // Hidden before the browser is ready: it starts without pictures.
        source.set_visible(false);
        source.resize(size(800, 1.));
        until("the browser", || fake.running.load(Ordering::SeqCst) == 1).await;
        source.send(key("a"));
        source.set_visible(true);
        until("every call", || fake.calls.lock().unwrap().len() >= 4).await;
        let calls = fake.calls.lock().unwrap().clone();
        assert_eq!(
            calls,
            ["resize 800x600", "visible false", "a", "visible true"]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_page_opened_right_after_a_forget_starts_once_the_forget_is_done() {
        let fake = Arc::new(Fake::default());
        let manager = manager(&fake);
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("warden-browser");
        std::fs::create_dir(&profile).unwrap();
        std::fs::write(profile.join("Local State"), "x").unwrap();
        let (mut source, _events) = manager.open(launch(&profile), texts());
        source.resize(size(800, 1.));
        until("the browser", || fake.running.load(Ordering::SeqCst) == 1).await;
        // Forget drops the page and the tab makes a new one at once, on the same thread, before
        // the forget's own task has run.
        let forgetting = manager.forget(&profile);
        drop(source);
        let (mut again, mut events) = manager.open(launch(&profile), texts());
        again.resize(size(800, 1.));
        forgetting.await.unwrap();
        assert!(!profile.exists());
        // The new page is not cancelled by the forget: its browser starts after it.
        until("the new browser", || {
            fake.starts.load(Ordering::SeqCst) == 2 && fake.running.load(Ordering::SeqCst) == 1
        })
        .await;
        assert_eq!(fake.most_running.load(Ordering::SeqCst), 1);
        assert!(events.try_recv().is_err(), "the new page ended");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_start_arrives_as_a_page_error() {
        let dir = tempfile::tempdir().unwrap();
        for (failure, text) in [
            (Failure::NoBrowser, "no browser"),
            (Failure::InUse, "in use"),
            (Failure::Unsupported, "could not start"),
            (Failure::Other, "could not start"),
        ] {
            let fake = Arc::new(Fake::default());
            *fake.fail.lock().unwrap() = Some(failure);
            let manager = manager(&fake);
            let (mut source, mut events) = manager.open(launch(dir.path()), texts());
            source.resize(size(800, 1.));
            let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
                .await
                .unwrap();
            assert_eq!(event, Some(Event::Gone(Ended::NotStarted(text.into()))));
            // The turn is free again for the retry.
            tokio::time::timeout(Duration::from_secs(5), manager.shutdown())
                .await
                .unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dropping_the_source_closes_the_browser_before_the_next_one_starts() {
        let fake = Arc::new(Fake::default());
        let manager = manager(&fake);
        let dir = tempfile::tempdir().unwrap();
        let (mut source, _events) = manager.open(launch(dir.path()), texts());
        source.resize(size(800, 1.));
        until("the browser", || fake.running.load(Ordering::SeqCst) == 1).await;
        drop(source);
        let (mut retry, _events) = manager.open(launch(dir.path()), texts());
        retry.resize(size(800, 1.));
        until("the second browser", || {
            fake.starts.load(Ordering::SeqCst) == 2 && fake.running.load(Ordering::SeqCst) == 1
        })
        .await;
        assert_eq!(fake.most_running.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn forget_refuses_while_another_holder_has_the_profile() {
        let fake = Arc::new(Fake::default());
        fake.locked.store(true, Ordering::SeqCst);
        let manager = manager(&fake);
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("warden-browser");
        std::fs::create_dir(&profile).unwrap();
        std::fs::write(profile.join("Local State"), "x").unwrap();
        let error = manager.forget(&profile).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert!(profile.join("Local State").exists());
        // Free again: the same call deletes.
        fake.locked.store(false, Ordering::SeqCst);
        manager.forget(&profile).await.unwrap();
        assert!(!profile.exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_quit_that_cannot_wait_kills_the_browser() {
        let fake = Arc::new(Fake::default());
        fake.slow_close.store(true, Ordering::SeqCst);
        let manager = manager(&fake);
        let dir = tempfile::tempdir().unwrap();
        let (mut source, _events) = manager.open(launch(dir.path()), texts());
        source.resize(size(800, 1.));
        until("the browser", || fake.running.load(Ordering::SeqCst) == 1).await;
        let waiting = manager.clone();
        let started = std::time::Instant::now();
        tokio::task::spawn_blocking(move || waiting.shutdown_blocking(Duration::from_millis(300)))
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(fake.killed.load(Ordering::SeqCst), 1);
        drop(source);
    }
}
