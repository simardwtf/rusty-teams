//! Finds MailCraft, starts it on a click, and keeps what the rail and the settings show: whether
//! it is installed, what answers on its control port, and the Inbox unread count.
//!
//! Detection runs at start-up and on demand. The unread count is read every 60 s, and only while
//! the main window has the focus and MailCraft's control key file exists: no key file, no
//! connection. Where MailCraft can be shown inside Teams, every start goes to `tab`, which also
//! starts it without a click: when the tab is on screen for the first time, and when a tab that
//! waits for the mailbox finds it free. Elsewhere, and with that switched off, only a user's click
//! starts it, in a window of its own. The demo neither starts nor reaches one.
//!
//! It also holds the staging folder "Email this file" copies downloads into,
//! and sweeps copies a crash left behind once at start-up. In the Flatpak build of Teams,
//! whose sandbox neither sees nor starts the host's MailCraft, nothing is looked for.

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::*;
use mailcraft_link::{Capabilities, ControlClient, ControlError, Install, Staging, settings_dir};
use store::Store;

use super::email_file::{self, notice};
use super::engine::{self, Support};
use super::settings_page::SettingsPage;
use super::tab::Tab;
use super::world::{RealWorld, World};
use super::{Availability, MailCraftModel, MailCraftSettings, Reach, demo, launcher, setup_card};
use crate::i18n::tr_with;
use crate::notice::short_error;
use crate::views::app_hooks::MailCraftHooks;

const POLL_INTERVAL: Duration = Duration::from_secs(60);
/// A staged copy lives for seconds; an older one is left over from a crash.
const SWEEP_AGE: Duration = Duration::from_secs(60 * 60);
const STAGING_FOLDER: &str = "mailcraft-outgoing";

pub struct MailCraftService(Entity<MailCraft>);

impl Global for MailCraftService {}

impl MailCraftService {
    pub fn get(cx: &App) -> Option<Entity<MailCraft>> {
        cx.try_global::<MailCraftService>()
            .map(|service| service.0.clone())
    }
}

pub fn install(store: Arc<Store>, demo: bool, cx: &mut App) {
    let parts = Parts {
        store,
        demo,
        staging: if demo { None } else { staging() },
        sandboxed: !demo && mailcraft_link::in_flatpak_sandbox(),
        support: engine::support(),
        world: Arc::new(RealWorld),
    };
    install_with(parts, cx);
}

/// What the service is made of; a test brings its own.
pub(crate) struct Parts {
    pub store: Arc<Store>,
    pub demo: bool,
    pub staging: Option<Staging>,
    /// Teams runs in a Flatpak sandbox.
    pub sandboxed: bool,
    /// What the tab runs on; `None` where MailCraft only has a window of its own.
    pub support: Option<Support>,
    pub world: Arc<dyn World>,
}

pub(crate) fn install_with(parts: Parts, cx: &mut App) -> Entity<MailCraft> {
    let mailcraft = cx.new(|cx| MailCraft::new(parts, cx));
    cx.set_global(MailCraftService(mailcraft.clone()));
    cx.set_global(MailCraftHooks {
        rail_launcher: launcher::rail_launcher,
        settings_page: || SettingsPage.into_any_element(),
        email_offered: email_file::email_offered,
        email_file: email_file::email_file,
        rail_tab: launcher::rail_tab,
        tab_offered: |cx| {
            MailCraftService::get(cx).is_some_and(|mailcraft| mailcraft.read(cx).tab_offered())
        },
        open: super::open,
    });
    mailcraft
}

/// `<local data>/mailcraft-outgoing`: private copies of downloads on their way into a draft.
fn staging() -> Option<Staging> {
    app_base::support::local_data_dir().map(|root| Staging::new(root.join(STAGING_FOLDER)))
}

/// How far a start got.
pub(crate) enum Started {
    /// The program did not run: detection runs again, then the setup card opens if MailCraft is
    /// gone, and a toast with the error if it is still there.
    Failed,
    /// No control channel: started without it (the setting is off), or a MailCraft that runs
    /// without the channel took the start over and no key file appeared.
    WithoutControl,
    /// The key file holds a key; then how the wait for the mailbox to open ended.
    WithControl(Result<(), ControlError>),
}

/// What to do once a detection has answered.
#[derive(Clone, Debug, PartialEq, Eq)]
enum AfterDetect {
    Nothing,
    /// A click came while the first detection was still running.
    Start,
    /// The setup card while MailCraft is missing or too old. Otherwise this toast, if any: a
    /// start or a `mailto:` hand-off failed with MailCraft still installed, so installing it is
    /// not the answer. "Check again" on the setup card has no toast.
    SetupCardIfUnusable(Option<String>),
}

/// What a detection's answer leads to.
#[derive(Debug, PartialEq, Eq)]
enum Next {
    Nothing,
    Start,
    SetupCard,
    Toast(String),
}

fn next_after(after: AfterDetect, installed: bool) -> Next {
    match (after, installed) {
        (AfterDetect::Nothing, _) | (AfterDetect::SetupCardIfUnusable(None), true) => Next::Nothing,
        (AfterDetect::Start, true) => Next::Start,
        (AfterDetect::Start | AfterDetect::SetupCardIfUnusable(_), false) => Next::SetupCard,
        (AfterDetect::SetupCardIfUnusable(Some(text)), true) => Next::Toast(text),
    }
}

pub struct MailCraft {
    store: Arc<Store>,
    demo: bool,
    settings: MailCraftSettings,
    model: MailCraftModel,
    /// Teams runs in a Flatpak sandbox: MailCraft is unavailable and never looked for.
    sandboxed: bool,
    install: Option<Install>,
    /// Where "Email this file" stages downloads; `None` in the demo and without a data folder.
    staging: Option<Staging>,
    /// A start with the control channel wrote no key file: the evidence for `Reach::NoControl`.
    pub(super) started_without_control: bool,
    /// Bumped by every detection, so an older answer is dropped.
    detection: u64,
    /// Bumped by every probe, so only the newest answer counts.
    probe: u64,
    after_detect: AfterDetect,
    pub(super) world: Arc<dyn World>,
    /// MailCraft inside Teams, where this computer can do that.
    pub(super) tab: Option<Tab>,
    _poller: Option<Task<()>>,
}

impl MailCraft {
    fn new(parts: Parts, cx: &mut Context<Self>) -> Self {
        let Parts {
            store,
            demo,
            staging,
            sandboxed,
            support,
            world,
        } = parts;
        let mut settings = MailCraftSettings::load(&store);
        let several_cards = support
            .as_ref()
            .is_some_and(|support| support.several_cards);
        if several_cards && !MailCraftSettings::inside_chosen(&store) {
            settings.inside = false;
        }
        if support.is_some() {
            cx.on_app_quit(|this, _| {
                if let Some(tab) = &mut this.tab {
                    tab.remove_demo_home();
                }
                async {}
            })
            .detach();
        }
        let mut mailcraft = MailCraft {
            store,
            demo,
            settings,
            model: if demo {
                demo::model()
            } else {
                MailCraftModel::default()
            },
            sandboxed,
            install: None,
            staging: staging.clone(),
            started_without_control: false,
            detection: 0,
            probe: 0,
            after_detect: AfterDetect::Nothing,
            world,
            tab: support.map(Tab::new),
            _poller: None,
        };
        if !demo {
            mailcraft.detect(AfterDetect::Nothing, cx);
        }
        if !demo && !sandboxed {
            mailcraft._poller = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(POLL_INTERVAL).await;
                    if this.update(cx, |this, cx| this.poll(cx)).is_err() {
                        break;
                    }
                }
            }));
        }
        if let Some(staging) = staging {
            cx.background_spawn(async move {
                let removed = staging.sweep(SWEEP_AGE);
                if removed > 0 {
                    log::info!("MailCraft: removed {removed} staged copies left over");
                }
            })
            .detach();
        }
        mailcraft
    }

    pub fn model(&self) -> &MailCraftModel {
        &self.model
    }

    pub fn settings(&self) -> &MailCraftSettings {
        &self.settings
    }

    /// The detected install; `None` while MailCraft is missing, too old or not detected yet.
    pub fn install(&self) -> Option<&Install> {
        self.install.as_ref()
    }

    pub(crate) fn demo(&self) -> bool {
        self.demo
    }

    pub(crate) fn staging(&self) -> Option<&Staging> {
        self.staging.as_ref()
    }

    /// A client for the configured port, when MailCraft is installed and has a settings folder.
    pub fn client(&self) -> Option<ControlClient> {
        let folder = settings_dir(&self.install()?.launch)?;
        Some(ControlClient::new(self.settings.port, &folder))
    }

    /// The port MailCraft is started with, unless the control channel is switched off.
    pub(super) fn control_port(&self) -> Option<u16> {
        self.settings
            .launch_with_control
            .then_some(self.settings.port)
    }

    /// A client for a start with the control channel.
    pub(super) fn control_client(&self) -> Option<ControlClient> {
        self.control_port().and(self.client())
    }

    pub fn needs_setup(&self) -> bool {
        matches!(
            self.model.availability,
            Availability::Missing | Availability::TooOld { .. }
        )
    }

    /// "Check again": detects MailCraft anew.
    pub fn check_again(&mut self, cx: &mut Context<Self>) {
        self.demo_checks_again(cx);
        self.detect(AfterDetect::Nothing, cx);
    }

    /// "Check again" on the setup card, which closed: it opens again while MailCraft is still
    /// missing or too old.
    pub fn check_again_from_card(&mut self, cx: &mut Context<Self>) {
        self.detect(AfterDetect::SetupCardIfUnusable(None), cx);
    }

    pub fn set_settings(&mut self, settings: MailCraftSettings, cx: &mut Context<Self>) {
        if settings == self.settings {
            return;
        }
        let previous = std::mem::replace(&mut self.settings, settings);
        self.settings.save(&self.store);
        cx.notify();
        cx.refresh_windows();
        if previous.inside != self.settings.inside {
            self.inside_changed(cx);
        }
        if self.demo {
            return;
        }
        if previous.path != self.settings.path {
            self.detect(AfterDetect::Nothing, cx);
            return;
        }
        if previous.port != self.settings.port {
            self.started_without_control = false;
            self.apply_model(
                MailCraftModel {
                    reach: Reach::NotRunning,
                    unread: None,
                    ..self.model.clone()
                },
                cx,
            );
            self.probe(cx);
        } else if previous.badge != self.settings.badge {
            if !self.settings.badge {
                self.apply_model(
                    MailCraftModel {
                        unread: None,
                        ..self.model.clone()
                    },
                    cx,
                );
            }
            self.probe(cx);
        }
    }

    /// Takes a new state; the rail, the settings page and the setup card draw from it.
    pub(crate) fn apply_model(&mut self, model: MailCraftModel, cx: &mut Context<Self>) {
        if model != self.model {
            self.model = model;
            cx.notify();
            cx.refresh_windows();
        }
    }

    /// Starts MailCraft with its control channel (unless the setting is off). A MailCraft that
    /// already runs takes the start over and brings its window forward. Inside Teams, the tab
    /// opens instead.
    pub fn start(&mut self, cx: &mut Context<Self>) {
        if self.opens_inside() {
            self.open_inside(cx);
            return;
        }
        // The demo starts nothing.
        if self.demo {
            return;
        }
        match self.model.availability {
            Availability::Unknown => {
                self.after_detect = AfterDetect::Start;
                return;
            }
            Availability::Missing | Availability::TooOld { .. } => {
                open_setup_card(cx);
                return;
            }
            // The launcher's tooltip says why.
            Availability::Unavailable => return,
            Availability::Installed { .. } => {}
        }
        self.launch(cx).detach();
    }

    /// Starts MailCraft with its control channel (unless the setting is off) and, with the
    /// channel, waits for its key file and then for its mailbox; then reads the reach again. The
    /// launcher's click and "Email this file" start it this way. A key file that outlived an
    /// earlier MailCraft does not count: the start must write a new key.
    pub(crate) fn launch(&mut self, cx: &mut Context<Self>) -> Task<Started> {
        if self.opens_inside() {
            return self.launch_inside(cx);
        }
        let Some(install) = self.install().cloned() else {
            return Task::ready(Started::Failed);
        };
        self.open_window(install, Vec::new(), cx)
    }

    /// The start in a window of its own, with a message for each link.
    pub(super) fn open_window(
        &mut self,
        install: Install,
        links: Vec<String>,
        cx: &mut Context<Self>,
    ) -> Task<Started> {
        let control = self.control_port();
        let client = self.control_client();
        self.started_without_control = false;
        let marked = client.clone();
        let world = self.world.clone();
        let started = cx.background_spawn(async move {
            let mark = marked.as_ref().map(|client| world.key_mark(client));
            world.open_window(&install, control, &links).map(|()| mark)
        });
        cx.spawn(async move |this, cx| {
            let mark = match started.await {
                Ok(mark) => mark,
                Err(error) => {
                    this.update(cx, |this, cx| this.did_not_open(&error, cx))
                        .ok();
                    return Started::Failed;
                }
            };
            let (Some(client), Some(mark)) = (client, mark) else {
                return Started::WithoutControl;
            };
            let Ok(opened) =
                this.read_with(cx, |this, _| this.world.opened(client, Arc::new(mark)))
            else {
                return Started::Failed;
            };
            let opened = opened.await;
            if let Some(Err(error)) = &opened {
                log::debug!("MailCraft did not open: {error}");
            }
            this.update(cx, |this, cx| {
                this.started_without_control = opened.is_none();
                this.probe(cx);
            })
            .ok();
            match opened {
                Some(open) => Started::WithControl(open),
                None => Started::WithoutControl,
            }
        })
    }

    /// A start failed: detection runs again, then the setup card opens if MailCraft is gone, and
    /// a toast with the error if it is still there.
    pub(super) fn did_not_open(&mut self, error: &std::io::Error, cx: &mut Context<Self>) {
        log::warn!("MailCraft did not start: {error}");
        let detail = short_error(error);
        let text = tr_with("mailcraft.start_failed", &[("detail", detail.as_str())]);
        self.detect(AfterDetect::SetupCardIfUnusable(Some(text)), cx);
    }

    /// The `mailto:` hand-off did not start MailCraft, and its toast is up: detection runs again
    /// and the setup card opens if MailCraft is gone.
    pub(crate) fn hand_off_failed(&mut self, cx: &mut Context<Self>) {
        self.detect(AfterDetect::SetupCardIfUnusable(None), cx);
    }

    fn detect(&mut self, after: AfterDetect, cx: &mut Context<Self>) {
        if self.demo {
            return;
        }
        if self.sandboxed {
            self.install = None;
            self.apply_model(
                MailCraftModel {
                    availability: Availability::Unavailable,
                    ..MailCraftModel::default()
                },
                cx,
            );
            return;
        }
        self.detection += 1;
        let detection = self.detection;
        if after != AfterDetect::Nothing {
            self.after_detect = after;
        }
        self.started_without_control = false;
        let found = self.world.detect(self.settings.path.clone());
        cx.spawn(async move |this, cx| {
            let result = found.await;
            this.update(cx, |this, cx| this.detected(detection, result, cx))
                .ok();
        })
        .detach();
    }

    fn detected(
        &mut self,
        detection: u64,
        result: Result<Install, mailcraft_link::DetectError>,
        cx: &mut Context<Self>,
    ) {
        if detection != self.detection {
            return;
        }
        if let Err(error) = &result {
            log::info!("MailCraft: {error}");
        }
        let availability = Availability::from_detection(&result);
        let installed = matches!(availability, Availability::Installed { .. });
        self.install = result.ok();
        let (reach, unread) = if installed {
            (self.model.reach, self.model.unread)
        } else {
            (Reach::NotRunning, None)
        };
        self.apply_model(
            MailCraftModel {
                availability,
                reach,
                unread,
            },
            cx,
        );
        match next_after(
            std::mem::replace(&mut self.after_detect, AfterDetect::Nothing),
            installed,
        ) {
            Next::Nothing => {}
            Next::Start => self.start(cx),
            Next::SetupCard => open_setup_card(cx),
            Next::Toast(text) => notice(text, None, cx),
        }
        if installed {
            self.probe(cx);
            // The tab was open before MailCraft was found.
            self.start_if_on_screen(cx);
        }
    }

    /// Detection answers that MailCraft is gone, at a moment the test picks.
    #[cfg(test)]
    pub(super) fn lose_install(&mut self, cx: &mut Context<Self>) {
        let gone = Err(mailcraft_link::DetectError::NotFound);
        self.detected(self.detection, gone, cx);
    }

    /// Every 60 s while the main window has the focus.
    fn poll(&mut self, cx: &mut Context<Self>) {
        let installed = matches!(self.model.availability, Availability::Installed { .. });
        if installed && main_window_focused(cx) {
            self.probe(cx);
        }
    }

    /// Reads the reach and the unread count again. Connects only when the key file exists.
    pub(super) fn probe(&mut self, cx: &mut Context<Self>) {
        self.probe += 1;
        let probe = self.probe;
        let client = self.client();
        let known = match self.model.reach {
            Reach::Connected(capabilities) => Some(capabilities),
            _ => None,
        };
        let badge = self.settings.badge;
        let started_without_control = self.started_without_control;
        let answer = self
            .world
            .reach(client, known, badge, started_without_control);
        cx.spawn(async move |this, cx| {
            let (reach, unread) = answer.await;
            this.update(cx, |this, cx| {
                let installed = matches!(this.model.availability, Availability::Installed { .. });
                if probe != this.probe || !installed {
                    return;
                }
                let model = MailCraftModel {
                    reach,
                    unread,
                    ..this.model.clone()
                };
                this.apply_model(model, cx);
            })
            .ok();
        })
        .detach();
    }
}

/// What answers on the control port now, and the Inbox unread count when `want_unread`.
/// Without a key file nothing connects. Capabilities already `known` are not asked again.
pub(super) async fn reach_now(
    client: Option<ControlClient>,
    known: Option<Capabilities>,
    want_unread: bool,
    started_without_control: bool,
) -> (Reach, Option<u32>) {
    let Some(client) = client else {
        return (Reach::NotRunning, None);
    };
    if !client.key_present() {
        let reach = if started_without_control {
            Reach::NoControl
        } else {
            Reach::NotRunning
        };
        return (reach, None);
    }
    let capabilities = match known {
        Some(capabilities) => capabilities,
        None => match client.capabilities().await {
            Ok(capabilities) => capabilities,
            Err(error) => return (reach_after(&error), None),
        },
    };
    if !(want_unread && capabilities.unread) {
        return (Reach::Connected(capabilities), None);
    }
    match client.inbox_unread().await {
        Ok(count) => (Reach::Connected(capabilities), Some(count)),
        Err(error @ (ControlError::Impostor | ControlError::NotRunning)) => {
            (reach_after(&error), None)
        }
        // No badge until the next poll tries again.
        Err(error) => {
            log::debug!("MailCraft unread count: {error}");
            (Reach::Connected(capabilities), None)
        }
    }
}

fn reach_after(error: &ControlError) -> Reach {
    log::debug!("MailCraft control channel: {error}");
    match error {
        ControlError::Impostor => Reach::PortTaken,
        _ => Reach::NotRunning,
    }
}

fn main_window_focused(cx: &mut App) -> bool {
    let Some(window) = crate::main_window::current(cx) else {
        return false;
    };
    window
        .update(cx, |_, window, _| window.is_window_active())
        .unwrap_or(false)
}

/// After the current update: the card is a dialog on the main window.
fn open_setup_card(cx: &mut Context<MailCraft>) {
    cx.defer(|cx| {
        if let Some(window) = crate::main_window::current(cx) {
            window
                .update(cx, |_, window, cx| setup_card::open(window, cx))
                .ok();
        }
    });
}

#[cfg(test)]
pub(super) mod tests {
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use gpui_kit::{AppContext as _, Entity, TestAppContext};
    use mailcraft_link::{ControlClient, key_path, settings_dir};
    use store::Store;

    use super::{AfterDetect, MailCraft, Next, Parts, RealWorld, next_after, reach_now};
    use crate::mailcraft::{Availability, EmailLevel, MailCraftSettings, RailMode, Reach};

    /// The real MailCraft of a test's own, in a window of its own.
    fn parts(store: Arc<Store>, sandboxed: bool) -> Parts {
        Parts {
            store,
            demo: false,
            staging: None,
            sandboxed,
            support: None,
            world: Arc::new(RealWorld),
        }
    }

    /// The poller's promise: no key file, no connection, whatever the evidence says.
    #[tokio::test]
    async fn without_a_key_file_nothing_connects() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let settings = tempfile::tempdir().unwrap();
        let client = ControlClient::new(port, settings.path());
        assert_eq!(
            reach_now(Some(client.clone()), None, true, false).await,
            (Reach::NotRunning, None)
        );
        assert_eq!(
            reach_now(Some(client), None, true, true).await,
            (Reach::NoControl, None)
        );
        assert_eq!(
            reach_now(None, None, true, true).await,
            (Reach::NotRunning, None)
        );
        let accepted = listener.accept().map(|_| ()).map_err(|error| error.kind());
        assert_eq!(
            accepted,
            Err(io::ErrorKind::WouldBlock),
            "something connected"
        );
    }

    /// A failed start or `mailto:` hand-off detects again: the setup card only when MailCraft
    /// is gone; with MailCraft still installed, the error's toast instead.
    #[test]
    fn after_a_detection_the_card_shows_only_while_mailcraft_is_unusable() {
        let toast = || AfterDetect::SetupCardIfUnusable(Some("MailCraft did not start".into()));
        let cases = [
            (AfterDetect::Nothing, true, Next::Nothing),
            (AfterDetect::Nothing, false, Next::Nothing),
            (AfterDetect::Start, true, Next::Start),
            (AfterDetect::Start, false, Next::SetupCard),
            (AfterDetect::SetupCardIfUnusable(None), true, Next::Nothing),
            (
                AfterDetect::SetupCardIfUnusable(None),
                false,
                Next::SetupCard,
            ),
            (toast(), true, Next::Toast("MailCraft did not start".into())),
            (toast(), false, Next::SetupCard),
        ];
        for (after, installed, next) in cases {
            let label = format!("{after:?}, installed: {installed}");
            assert_eq!(next_after(after, installed), next, "{label}");
        }
    }

    /// The Flatpak build of Teams: its sandbox neither sees nor starts the host's MailCraft. It is
    /// unavailable, not missing; nothing is looked for or started, the launcher stays out of the
    /// rail in Auto, and "Email this file" is not offered.
    #[cfg(unix)]
    #[gpui_kit::test]
    fn in_a_flatpak_sandbox_mailcraft_is_unavailable_and_never_looked_for(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let ran = dir.path().join("ran");
        let script = dir.path().join("mailcraft");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ntouch '{}'\necho 'mailcraft 0.18.0'\n",
                ran.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let store = Arc::new(Store::open_in_memory().unwrap());
        MailCraftSettings {
            path: Some(script),
            ..MailCraftSettings::default()
        }
        .save(&store);
        let mailcraft = cx.new(|cx| MailCraft::new(parts(store, true), cx));
        cx.run_until_parked();
        mailcraft.update(cx, |mailcraft, cx| {
            mailcraft.check_again(cx);
            mailcraft.start(cx);
        });
        std::thread::sleep(Duration::from_millis(300));
        cx.run_until_parked();
        mailcraft.read_with(cx, |mailcraft, _| {
            let model = mailcraft.model();
            assert_eq!(model.availability, Availability::Unavailable);
            assert!(mailcraft.install().is_none());
            assert!(!mailcraft.needs_setup());
            assert!(!model.show_launcher(RailMode::Auto));
            assert_eq!(model.email_level(), EmailLevel::None);
        });
        assert!(!ran.exists(), "MailCraft was looked for or started");
    }

    /// `HOME` and every XDG folder under the system's temporary folder, no Wayland, no session
    /// bus and an X display: a MailCraft started here shares nothing with the user's own.
    pub(in crate::mailcraft) fn private_session() -> bool {
        let Ok(temp) = std::env::temp_dir().canonicalize() else {
            return false;
        };
        let inside = |name: &str| {
            std::env::var_os(name)
                .and_then(|value| PathBuf::from(value).canonicalize().ok())
                .is_some_and(|path| path.starts_with(&temp))
        };
        [
            "HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_CACHE_HOME",
            "XDG_STATE_HOME",
            "XDG_RUNTIME_DIR",
        ]
        .into_iter()
        .all(inside)
            && std::env::var_os("WAYLAND_DISPLAY").is_none()
            && std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none()
            && std::env::var_os("DISPLAY").is_some()
    }

    pub(in crate::mailcraft) fn free_port() -> u16 {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.local_addr().unwrap().port()
    }

    /// One invented message, so the scratch Inbox has an unread count to show.
    const INVENTED_MESSAGE: &str = "From: Sample Sender <sender@example.com>\r\n\
        To: Sample Reader <reader@example.com>\r\n\
        Subject: Probe for the unread count\r\n\
        Date: Thu, 17 Dec 2026 12:00:00 +0000\r\n\
        Message-ID: <probe-1@example.com>\r\n\
        Content-Type: text/plain; charset=utf-8\r\n\
        \r\n\
        An invented message for a private MailCraft check.\r\n";

    pub(in crate::mailcraft) fn wait_until(
        cx: &mut TestAppContext,
        mailcraft: &Entity<MailCraft>,
        limit: Duration,
        done: impl Fn(&MailCraft) -> bool,
    ) -> bool {
        let deadline = Instant::now() + limit;
        loop {
            cx.run_until_parked();
            if mailcraft.read_with(cx, |mailcraft, _| done(mailcraft)) {
                return true;
            }
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    pub(in crate::mailcraft) fn started(pids: &Path) -> Vec<i32> {
        std::fs::read_to_string(pids)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.trim().parse().ok())
            .collect()
    }

    /// Whether `pid` still runs a MailCraft with `marker` among its arguments: the test's scratch
    /// mailbox, or the control port it picked. A finished process may have handed its number to
    /// another program, which is never touched.
    pub(in crate::mailcraft) fn ours(pid: i32, marker: &Path) -> bool {
        std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|cmdline| {
            let marker = marker.to_string_lossy();
            cmdline
                .split(|byte| *byte == 0)
                .any(|argument| argument == marker.as_bytes())
        })
    }

    /// Stops the MailCraft processes this test started, and only those: the ones its wrapper
    /// recorded in `pids` that still run with `marker` (see `ours`).
    pub(in crate::mailcraft) struct Stop {
        pub(in crate::mailcraft) pids: PathBuf,
        pub(in crate::mailcraft) marker: PathBuf,
    }

    impl Drop for Stop {
        fn drop(&mut self) {
            for pid in started(&self.pids) {
                for signal in [libc::SIGTERM, libc::SIGKILL] {
                    if !ours(pid, &self.marker) {
                        break;
                    }
                    // SAFETY: `kill` only sends a signal; `pid` runs this test's MailCraft.
                    unsafe { libc::kill(pid, signal) };
                    // Until it is reaped: an exiting process already shows no command line.
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while Path::new(&format!("/proc/{pid}")).exists() && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        }
    }

    /// A click's start through the service against a MailCraft of the test's own: it runs only
    /// when `MAILCRAFT_BIN` names MailCraft and the session is private (see `private_session`).
    /// MailCraft gets a scratch mailbox and a port the test picked. The first start connects and
    /// the unread count arrives; the second start is taken over by the running MailCraft, which
    /// stays connected.
    #[gpui_kit::test]
    fn a_private_mailcraft_connects_after_a_start_and_takes_the_next_one_over(
        cx: &mut TestAppContext,
    ) {
        let Some(bin) = std::env::var_os("MAILCRAFT_BIN") else {
            eprintln!("MAILCRAFT_BIN is not set: skipped");
            return;
        };
        if !private_session() {
            eprintln!("MAILCRAFT_BIN is set, but this session is not private: skipped");
            return;
        }
        cx.executor().allow_parking();
        let scratch = tempfile::tempdir().unwrap();
        let mailbox = scratch.path().join("probe.mailcraft");
        let pids = scratch.path().join("pids");
        let wrapper = scratch.path().join("mailcraft");
        let bin = PathBuf::from(bin);
        let message = scratch.path().join("probe.eml");
        std::fs::write(&message, INVENTED_MESSAGE).unwrap();
        let imported = std::process::Command::new(bin.with_file_name("mailcraft-cli"))
            .arg("import")
            .arg(&mailbox)
            .arg(&message)
            .args(["--folder", "inbox"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        assert!(
            imported.is_ok_and(|status| status.success()),
            "mailcraft-cli beside MAILCRAFT_BIN did not make the scratch mailbox"
        );
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = --version ]; then exec '{bin}' --version; fi\n\
                 echo $$ >> '{pids}'\n\
                 exec '{bin}' --mailbox '{mailbox}' \"$@\"\n",
                bin = bin.display(),
                pids = pids.display(),
                mailbox = mailbox.display(),
            ),
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let _stop = Stop {
            pids: pids.clone(),
            marker: mailbox.clone(),
        };
        let port = free_port();
        let store = Arc::new(Store::open_in_memory().unwrap());
        MailCraftSettings {
            path: Some(wrapper),
            port,
            ..MailCraftSettings::default()
        }
        .save(&store);
        let mailcraft = cx.new(|cx| MailCraft::new(parts(store, false), cx));
        assert!(
            wait_until(cx, &mailcraft, Duration::from_secs(15), |mailcraft| {
                matches!(
                    mailcraft.model().availability,
                    Availability::Installed { .. }
                )
            }),
            "MailCraft was not found"
        );
        assert_eq!(
            mailcraft.read_with(cx, |mailcraft, _| mailcraft.model().reach),
            Reach::NotRunning
        );
        let key_file = mailcraft.read_with(cx, |mailcraft, _| {
            key_path(
                &settings_dir(&mailcraft.install().unwrap().launch).unwrap(),
                port,
            )
        });
        assert!(!key_file.exists());

        mailcraft.update(cx, |mailcraft, cx| mailcraft.start(cx));
        assert!(
            wait_until(cx, &mailcraft, Duration::from_secs(90), |mailcraft| {
                matches!(mailcraft.model().reach, Reach::Connected(_))
                    && mailcraft.model().unread.is_some()
            }),
            "no connection after the start: {:?}",
            mailcraft.read_with(cx, |mailcraft, _| mailcraft.model().clone())
        );
        assert!(key_file.exists(), "no control-key.local-{port}");
        assert_eq!(
            mailcraft.read_with(cx, |mailcraft, _| mailcraft
                .model()
                .badge(mailcraft.settings())),
            Some(1),
            "the invented unread message"
        );
        let first = started(&pids);
        assert_eq!(first.len(), 1);
        eprintln!("first start: key file present, connected, the badge shows the invented message");

        let probes = mailcraft.read_with(cx, |mailcraft, _| mailcraft.probe);
        mailcraft.update(cx, |mailcraft, cx| mailcraft.start(cx));
        let deadline = Instant::now() + Duration::from_secs(15);
        let second = loop {
            cx.run_until_parked();
            if let Some(second) = started(&pids)
                .get(1)
                .copied()
                .filter(|pid| !ours(*pid, &mailbox))
            {
                break second;
            }
            assert!(
                Instant::now() < deadline,
                "the second start did not hand over"
            );
            std::thread::sleep(Duration::from_millis(100));
        };
        // The second start finds the running MailCraft's key and reads again.
        assert!(
            wait_until(cx, &mailcraft, Duration::from_secs(15), |mailcraft| {
                mailcraft.probe > probes
            }),
            "the second start did not read the reach again"
        );
        wait_until(cx, &mailcraft, Duration::from_secs(2), |_| false);
        assert!(ours(first[0], &mailbox), "the first MailCraft quit");
        assert!(key_file.exists());
        assert!(matches!(
            mailcraft.read_with(cx, |mailcraft, _| mailcraft.model().reach),
            Reach::Connected(_)
        ));
        eprintln!("second start: process {second} handed over and quit; still connected");
    }
}
