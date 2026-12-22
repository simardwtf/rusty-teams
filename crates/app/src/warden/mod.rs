//! Warden in Teams: the owner's Bitwarden-compatible web vault in a rail tab. The vault runs in a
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

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::*;
use store::Store;
use url::Url;

use self::manager::{Launch, Manager, Texts};
#[cfg(test)]
pub(crate) use self::panel::{PAGE_TAG, SETUP_BUTTON_TAG, SETUP_TAG};
pub use self::panel::{WardenPanel, WardenPanelEvent};
use crate::app_state::AppState;
use crate::i18n::tr;
use crate::surface::SurfacePage;
use crate::views::app_hooks::WardenHooks;

/// The store key of the server address.
pub const ADDRESS_KEY: &str = "warden.address";
pub(crate) const PROFILE_FOLDER: &str = "warden-browser";
/// The variable that gives the demo the key of its own test certificate.
const TEST_SPKI_VARIABLE: &str = "RUSTY_WARDEN_TEST_SPKI";
/// A quit waits this long for the browser to go before the process ends anyway.
const QUIT_WAIT: Duration = Duration::from_secs(6);

struct WardenService(Entity<Warden>);

impl Global for WardenService {}

/// Where "Forget this device" stands, for its settings row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Forgetting {
    Idle,
    Working,
    Done,
    Failed,
}

pub struct Warden {
    store: Arc<Store>,
    demo: bool,
    /// `<account data folder>/warden-browser`; `None` without a data folder.
    profile: Option<PathBuf>,
    address: Option<String>,
    manager: Arc<Manager>,
    /// Whether a browser is installed; a test says yes without one.
    browser_present: fn() -> bool,
    /// The page for `address`: one for every window, so a window that is rebuilt (an org
    /// switch) does not restart the browser.
    page: Option<(String, Entity<SurfacePage>)>,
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
        let _ = self
            .store
            .set_meta(ADDRESS_KEY, address.as_deref().unwrap_or(""));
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
        self.page = Some((address, page.clone()));
        Some(page)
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
        self.page = None;
        cx.notify();
        let manager = self.manager.clone();
        let done = app_base::runtime::spawn(async move { manager.forget(&profile).await });
        cx.spawn(async move |this, cx| {
            let removed = matches!(done.await, Ok(Ok(())));
            let _ = this.update(cx, |this, cx| {
                this.forgetting = if removed {
                    Forgetting::Done
                } else {
                    Forgetting::Failed
                };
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

/// Installs the tab on the store of `state`, when this build can run it.
pub fn install(state: &Entity<AppState>, cx: &mut App) {
    let (store, demo, profile) = {
        let state = state.read(cx);
        (
            state.store.clone(),
            state.mode.demo,
            state
                .account
                .data_local_dir()
                .map(|folder| folder.join(PROFILE_FOLDER)),
        )
    };
    let Some(engine) = engine::chromium(demo) else {
        return;
    };
    install_with(
        store,
        demo,
        profile,
        Manager::new(engine, app_base::runtime::handle()),
        engine::browser_installed,
        cx,
    );
}

fn install_with(
    store: Arc<Store>,
    demo: bool,
    profile: Option<PathBuf>,
    manager: Arc<Manager>,
    browser_present: fn() -> bool,
    cx: &mut App,
) -> Entity<Warden> {
    let address = store
        .meta(ADDRESS_KEY)
        .ok()
        .flatten()
        .filter(|text| !text.is_empty());
    let warden = cx.new(|_| Warden {
        store,
        demo,
        profile,
        address,
        manager: manager.clone(),
        browser_present,
        page: None,
        forgetting: Forgetting::Idle,
    });
    cx.set_global(WardenService(warden.clone()));
    cx.set_global(hooks());
    // Every way out of the app ends here, so the browser is never left running on its profile.
    cx.on_app_quit(move |_| {
        manager.shutdown_blocking(QUIT_WAIT);
        async {}
    })
    .detach();
    warden
}

#[cfg(test)]
mod tests {
    use super::test_spki;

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
}

/// A tab for tests of the window: the saved `address` (if any), an engine whose browser never
/// comes up, and no browser needed. Nothing real is started.
#[cfg(test)]
pub(crate) fn install_for_test(
    state: &Entity<AppState>,
    address: Option<&str>,
    cx: &mut App,
) -> Entity<Warden> {
    use self::manager::{BoxFuture, Engine, Failure, Started};

    struct Never;

    impl Engine for Never {
        fn start(&self, _: Launch) -> BoxFuture<Result<Started, Failure>> {
            Box::pin(std::future::pending())
        }
    }

    let (store, profile) = {
        let state = state.read(cx);
        (
            state.store.clone(),
            std::env::temp_dir()
                .join("rusty-teams-warden-test")
                .join(PROFILE_FOLDER),
        )
    };
    if let Some(address) = address {
        store.set_meta(ADDRESS_KEY, address).unwrap();
    }
    install_with(
        store,
        true,
        Some(profile),
        Manager::new(Arc::new(Never), app_base::runtime::handle()),
        || true,
        cx,
    )
}
