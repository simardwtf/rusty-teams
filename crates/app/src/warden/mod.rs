//! Warden in Teams: a Bitwarden-compatible web vault in a rail tab. The vault runs in a
//! private headless Chromium (the `warden` crate) whose picture the surface page shows; Teams
//! reads, stores and logs nothing of it. This module holds the setting (the server address), the
//! one page that every window shares and the "forget this device" step.
//!
//! The tab exists on Linux only, and not in a Flatpak: without an engine no hooks are installed,
//! so the rail item and the settings page are never offered.

mod engine;
mod manager;
mod panel;
mod settings_page;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::*;
use url::Url;

use self::manager::{Launch, Manager, Texts};
#[cfg(test)]
pub(crate) use self::panel::{PAGE_TAG, SETUP_BUTTON_TAG, SETUP_TAG};
pub use self::panel::{WardenPanel, WardenPanelEvent};
use crate::app_state::AppState;
use crate::i18n::tr;
use crate::surface::{Kind, SurfacePage};
use crate::views::app_hooks::WardenHooks;

/// The server address, in a small file beside the profile. It is not in the cache database:
/// signing out removes that, and the profile (and so the vault's session) stays.
pub(crate) const ADDRESS_FILE: &str = "warden-address";
pub(crate) const PROFILE_FOLDER: &str = "warden-browser";
/// The variable that gives the demo the key of its own test certificate.
const TEST_SPKI_VARIABLE: &str = "RUSTY_WARDEN_TEST_SPKI";
/// A quit waits this long for the browser to go before the process ends anyway.
const QUIT_WAIT: Duration = Duration::from_secs(3);

struct WardenService(Entity<Warden>);

impl Global for WardenService {}

/// Where "Forget this device" stands, for its settings row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Forgetting {
    Idle,
    Working,
    Done,
    /// A browser (another Teams) has the profile: nothing was deleted.
    InUse,
    Failed,
}

pub struct Warden {
    demo: bool,
    /// `<account data folder>/warden-browser`; `None` without a data folder.
    profile: Option<PathBuf>,
    /// Where the address is kept; `None` in the demo, which keeps it in memory.
    address_file: Option<PathBuf>,
    address: Option<String>,
    manager: Arc<Manager>,
    /// Whether a browser is installed; a test says yes without one.
    browser_present: fn() -> bool,
    /// The page for `address`: one for every window, so a window that is rebuilt (an org
    /// switch) does not restart the browser.
    page: Option<(String, Entity<SurfacePage>)>,
    /// The tab on screen that has the page shown. Another window's hidden tab never hides it.
    shown_by: Option<EntityId>,
    forgetting: Forgetting,
}

impl Warden {
    pub fn get(cx: &App) -> Option<Entity<Warden>> {
        cx.try_global::<WardenService>()
            .map(|service| service.0.clone())
    }

    pub fn address(&self) -> Option<&str> {
        self.address.as_deref()
    }

    pub fn configured(&self) -> bool {
        self.address.is_some()
    }

    pub fn forgetting(&self) -> Forgetting {
        self.forgetting
    }

    /// Saves the address; empty removes it. Returns the text key of what is wrong with it.
    pub fn set_address(&mut self, text: &str, cx: &mut Context<Self>) -> Result<(), &'static str> {
        let text = text.trim();
        let address = if text.is_empty() {
            None
        } else {
            Some(engine::validate(text, self.demo)?)
        };
        if address == self.address {
            return Ok(());
        }
        if let Some(file) = &self.address_file
            && write_address(file, address.as_deref()).is_err()
        {
            return Err("warden.address_not_saved");
        }
        self.address = address;
        // A page of the old address goes, and its browser with it.
        self.page = None;
        // The rail follows the global.
        cx.set_global(hooks());
        cx.notify();
        Ok(())
    }

    /// The page for the saved address, made on first use. Nothing starts until it is drawn.
    pub fn page(&mut self, cx: &mut Context<Self>) -> Option<Entity<SurfacePage>> {
        let address = self.address.clone()?;
        if let Some((known, page)) = &self.page
            && *known == address
        {
            return Some(page.clone());
        }
        let manager = self.manager.clone();
        let profile = self.profile.clone();
        let browser_present = self.browser_present;
        let test_spki = test_spki(
            self.demo,
            &address,
            std::env::var(TEST_SPKI_VARIABLE).ok().as_deref(),
        );
        let for_start = address.clone();
        let page = cx.new(|cx| {
            SurfacePage::new(
                Kind::Web,
                move || {
                    if !browser_present() {
                        return Err(tr("warden.no_browser"));
                    }
                    let Some(profile) = profile.clone() else {
                        return Err(tr("warden.could_not_start"));
                    };
                    let launch = Launch {
                        address: for_start.clone(),
                        profile,
                        scale: 1.,
                        test_spki: test_spki.clone(),
                    };
                    let texts = Texts {
                        no_browser: tr("warden.no_browser"),
                        in_use: tr("warden.in_use"),
                        could_not_start: tr("warden.could_not_start"),
                    };
                    Ok(manager.open(launch, texts))
                },
                cx,
            )
        });
        let shown = self.shown_by.is_some();
        page.update(cx, |page, cx| page.set_shown(shown, cx));
        self.page = Some((address, page.clone()));
        Some(page)
    }

    /// A window says its Warden tab is on screen or not. Only the window that has it on screen
    /// shows the page; a window that never did, or lost it to another, changes nothing.
    pub fn set_shown(&mut self, window: EntityId, shown: bool, cx: &mut Context<Self>) {
        if shown {
            self.shown_by = Some(window);
        } else if self.shown_by == Some(window) {
            self.shown_by = None;
        } else {
            return;
        }
        if let Some(page) = self.existing_page() {
            let shown = self.shown_by.is_some();
            page.update(cx, |page, cx| page.set_shown(shown, cx));
        }
    }

    /// The page, if one was made.
    pub fn existing_page(&self) -> Option<Entity<SurfacePage>> {
        self.page.as_ref().map(|(_, page)| page.clone())
    }

    /// Stops the browser, waits until it is gone and deletes its profile folder, and nothing else
    /// of Teams'. The address stays.
    pub fn forget(&mut self, cx: &mut Context<Self>) {
        let Some(profile) = self.profile.clone() else {
            self.forgetting = Forgetting::Failed;
            cx.notify();
            return;
        };
        if self.forgetting == Forgetting::Working {
            return;
        }
        self.forgetting = Forgetting::Working;
        // Before the page goes: the tab makes a new one at once, and its session must wait
        // behind this forget instead of being ended by it.
        let forgetting = self.manager.forget(&profile);
        self.page = None;
        cx.notify();
        let done = app_base::runtime::spawn(forgetting);
        cx.spawn(async move |this, cx| {
            let outcome = match done.await {
                Ok(Ok(())) => Forgetting::Done,
                Ok(Err(error)) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    Forgetting::InUse
                }
                _ => Forgetting::Failed,
            };
            let _ = this.update(cx, |this, cx| {
                this.forgetting = outcome;
                cx.notify();
            });
        })
        .detach();
    }
}

/// The certificate key the browser trusts besides its own roots: only the demo, only for an
/// https address on this computer, and only when the variable names one.
fn test_spki(demo: bool, address: &str, variable: Option<&str>) -> Option<String> {
    let url = Url::parse(address).ok()?;
    let loopback = match url.host()? {
        url::Host::Domain(name) => name.eq_ignore_ascii_case("localhost"),
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback(),
    };
    (demo && url.scheme() == "https" && loopback)
        .then_some(variable)
        .flatten()
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_owned)
}

fn hooks() -> WardenHooks {
    WardenHooks {
        settings_page: settings_page::open,
        configured: |cx| Warden::get(cx).is_some_and(|warden| warden.read(cx).configured()),
    }
}

/// The browser profile: in the account's data folder, except in the demo, which uses a
/// throwaway folder so it never touches (or deletes) a real profile.
fn profile_for(
    demo: bool,
    data_dir: Option<PathBuf>,
    scratch: Option<&PathBuf>,
) -> Option<PathBuf> {
    let root = if demo { scratch.cloned() } else { data_dir };
    root.map(|root| root.join(PROFILE_FOLDER))
}

fn read_address(file: &Path) -> Option<String> {
    let text = std::fs::read_to_string(file).ok()?;
    Some(text.trim().to_owned()).filter(|text| !text.is_empty())
}

/// Saves the address (private to the user) or, with `None`, removes it.
fn write_address(file: &Path, address: Option<&str>) -> std::io::Result<()> {
    let Some(address) = address else {
        return match std::fs::remove_file(file) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        };
    };
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut temporary = file.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = options.open(&temporary).and_then(|mut out| {
        std::io::Write::write_all(&mut out, address.as_bytes())?;
        out.sync_all()
    });
    written
        .and_then(|()| std::fs::rename(&temporary, file))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&temporary);
        })
}

/// Installs the tab, when this build can run it.
pub fn install(state: &Entity<AppState>, cx: &mut App) {
    let (demo, data_dir) = {
        let state = state.read(cx);
        (state.mode.demo, state.account.data_local_dir())
    };
    let Some(engine) = engine::chromium(demo) else {
        return;
    };
    let scratch = demo
        .then(|| {
            tempfile::Builder::new()
                .prefix("rusty-teams-warden-demo-")
                .tempdir()
                .ok()
                .map(tempfile::TempDir::keep)
        })
        .flatten();
    let profile = profile_for(demo, data_dir.clone(), scratch.as_ref());
    let address_file = (!demo)
        .then(|| data_dir.map(|folder| folder.join(ADDRESS_FILE)))
        .flatten();
    install_with(
        demo,
        profile,
        address_file,
        scratch,
        Manager::new(engine, app_base::runtime::handle()),
        engine::browser_installed,
        cx,
    );
}

fn install_with(
    demo: bool,
    profile: Option<PathBuf>,
    address_file: Option<PathBuf>,
    scratch: Option<PathBuf>,
    manager: Arc<Manager>,
    browser_present: fn() -> bool,
    cx: &mut App,
) -> Entity<Warden> {
    let address = address_file.as_deref().and_then(read_address);
    let warden = cx.new(|_| Warden {
        demo,
        profile,
        address_file,
        address,
        manager: manager.clone(),
        browser_present,
        page: None,
        shown_by: None,
        forgetting: Forgetting::Idle,
    });
    cx.set_global(WardenService(warden.clone()));
    cx.set_global(hooks());
    // Every way out of the app ends here, so the browser is never left running on its profile.
    cx.on_app_quit(move |_| {
        manager.shutdown_blocking(QUIT_WAIT);
        if let Some(scratch) = &scratch {
            let _ = std::fs::remove_dir_all(scratch);
        }
        async {}
    })
    .detach();
    warden
}

#[cfg(test)]
fn never_manager() -> Arc<Manager> {
    use self::manager::{BoxFuture, Engine, Failure, Started};

    struct Never;

    impl Engine for Never {
        fn lock_profile(&self, _: &Path) -> Result<Box<dyn Send>, Failure> {
            Ok(Box::new(()))
        }

        fn start(&self, _: Launch) -> BoxFuture<Result<Started, Failure>> {
            Box::pin(std::future::pending())
        }
    }

    Manager::new(Arc::new(Never), app_base::runtime::handle())
}

/// A tab for tests of the window: the saved `address` (if any), an engine whose browser never
/// comes up, and no browser needed. Nothing real is started.
#[cfg(test)]
pub(crate) fn install_for_test(
    _state: &Entity<AppState>,
    address: Option<&str>,
    cx: &mut App,
) -> Entity<Warden> {
    let root = tempfile::tempdir().unwrap().keep();
    let file = root.join(ADDRESS_FILE);
    if let Some(address) = address {
        write_address(&file, Some(address)).unwrap();
    }
    install_with(
        true,
        Some(root.join(PROFILE_FOLDER)),
        Some(file),
        None,
        never_manager(),
        || true,
        cx,
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use gpui_kit::TestAppContext;

    use super::{
        ADDRESS_FILE, PROFILE_FOLDER, install_with, never_manager, profile_for, test_spki,
    };

    #[test]
    fn the_test_certificate_is_trusted_only_by_the_demo_on_a_loopback_https_address() {
        let key = Some("abc=");
        let local = "https://127.0.0.1:18790/";
        assert_eq!(test_spki(true, local, key).as_deref(), Some("abc="));
        assert_eq!(
            test_spki(true, "https://localhost:8443/", key).as_deref(),
            Some("abc=")
        );
        assert_eq!(test_spki(false, local, key), None);
        assert_eq!(test_spki(true, "http://127.0.0.1:18787/", key), None);
        assert_eq!(test_spki(true, "https://vault.example.test/", key), None);
        assert_eq!(test_spki(true, local, None), None);
        assert_eq!(test_spki(true, local, Some("  ")), None);
    }

    #[test]
    fn the_demo_never_uses_the_accounts_data_folder() {
        let data = Some(PathBuf::from("/home/me/.local/share/RustyTeams"));
        let scratch = PathBuf::from("/tmp/rusty-teams-warden-demo-x");
        assert_eq!(
            profile_for(true, data.clone(), Some(&scratch)),
            Some(scratch.join(PROFILE_FOLDER))
        );
        assert_eq!(profile_for(true, data.clone(), None), None);
        assert_eq!(
            profile_for(false, data, Some(&scratch)),
            Some(PathBuf::from("/home/me/.local/share/RustyTeams").join(PROFILE_FOLDER))
        );
    }

    #[gpui_kit::test]
    fn the_address_is_kept_in_a_private_file_and_read_back(cx: &mut TestAppContext) {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join(ADDRESS_FILE);
        let warden = cx.update(|cx| {
            install_with(
                false,
                None,
                Some(file.clone()),
                None,
                never_manager(),
                || true,
                cx,
            )
        });
        assert!(warden.read_with(cx, |warden, _| warden.address().is_none()));
        warden
            .update(cx, |warden, cx| {
                warden.set_address("https://vault.example.test/", cx)
            })
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "https://vault.example.test/"
        );
        #[cfg(unix)]
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(
                &std::fs::metadata(&file).unwrap().permissions()
            ) & 0o777,
            0o600
        );
        // A new start (after a sign-out removed the cache) finds it.
        let again = cx.update(|cx| {
            install_with(
                false,
                None,
                Some(file.clone()),
                None,
                never_manager(),
                || true,
                cx,
            )
        });
        assert_eq!(
            again.read_with(cx, |warden, _| warden.address().map(str::to_owned)),
            Some("https://vault.example.test/".to_owned())
        );
        again
            .update(cx, |warden, cx| warden.set_address("", cx))
            .unwrap();
        assert!(!file.exists());
    }

    #[gpui_kit::test]
    fn a_failed_save_returns_an_error_and_changes_nothing(cx: &mut TestAppContext) {
        let root = tempfile::tempdir().unwrap();
        // The folder for the file is a file: nothing can be written there.
        std::fs::write(root.path().join("blocker"), "x").unwrap();
        let file = root.path().join("blocker").join(ADDRESS_FILE);
        let warden = cx
            .update(|cx| install_with(false, None, Some(file), None, never_manager(), || true, cx));
        let result = warden.update(cx, |warden, cx| {
            warden.set_address("https://vault.example.test/", cx)
        });
        assert_eq!(result, Err("warden.address_not_saved"));
        assert!(warden.read_with(cx, |warden, _| warden.address().is_none()));
        assert!(!cx.update(|cx| crate::views::app_hooks::warden_configured(cx)));
    }
}
