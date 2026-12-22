//! The headless Chromium behind the manager. Only Linux has it: the `warden` crate drives the
//! browser with Unix pipes and locks. Elsewhere nothing is offered and no hooks are installed.

use super::manager::Engine;

/// The engine the app runs with, and whether this build can offer the tab at all.
pub fn chromium(demo: bool) -> Option<std::sync::Arc<dyn Engine>> {
    imp::chromium(demo)
}

/// The address as the browser will open it, or the text key of what is wrong with it.
pub fn validate(text: &str, demo: bool) -> Result<String, &'static str> {
    imp::validate(text, demo)
}

/// A Chromium-family browser is installed.
pub fn browser_installed() -> bool {
    imp::browser_installed()
}

#[cfg(target_os = "linux")]
mod imp {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use surface::{Input, Size};
    use warden::{AddressError, Config, ServerAddress, Session, StartError};

    use crate::warden::manager::{
        BoxFuture, Engine, Failure, KillHandle, Launch, Running, Started,
    };

    struct Chromium {
        demo: bool,
    }

    pub fn chromium(demo: bool) -> Option<Arc<dyn Engine>> {
        // The browser cannot be kept off the host's desktop from inside a Flatpak.
        (!browser::in_flatpak()).then(|| Arc::new(Chromium { demo }) as Arc<dyn Engine>)
    }

    pub fn validate(text: &str, demo: bool) -> Result<String, &'static str> {
        ServerAddress::parse(text, demo)
            .map(|address| address.start_url().to_owned())
            .map_err(|error| match error {
                AddressError::Invalid | AddressError::Userinfo => "warden.address_invalid",
                AddressError::Scheme | AddressError::InsecureHttp => "warden.address_https",
                AddressError::NotLoopback => "warden.address_demo",
            })
    }

    pub fn browser_installed() -> bool {
        browser::find_chromium().is_some()
    }

    impl Engine for Chromium {
        fn lock_profile(&self, profile: &Path) -> Result<Box<dyn Send>, Failure> {
            match warden::lock_profile(profile) {
                Ok(lock) => Ok(Box::new(lock)),
                Err(StartError::InUse) => Err(Failure::InUse),
                Err(_) => Err(Failure::Other),
            }
        }

        fn start(&self, launch: Launch) -> BoxFuture<Result<Started, Failure>> {
            let demo = self.demo;
            Box::pin(async move {
                let address =
                    ServerAddress::parse(&launch.address, demo).map_err(|_| Failure::Other)?;
                let config = Config {
                    executable: None,
                    profile: launch.profile,
                    address,
                    scale: launch.scale,
                    test_spki: launch.test_spki,
                    env: Vec::new(),
                };
                match Session::start(config).await {
                    Ok((session, events)) => {
                        let running: Box<dyn Running> = Box::new(Live(session));
                        Ok((running, events))
                    }
                    Err(StartError::NoBrowser) => Err(Failure::NoBrowser),
                    Err(StartError::InUse) => Err(Failure::InUse),
                    Err(StartError::Unsupported) => Err(Failure::Unsupported),
                    Err(_) => Err(Failure::Other),
                }
            })
        }
    }

    struct Live(Session);

    impl Running for Live {
        fn kill_handle(&self) -> KillHandle {
            Arc::new(self.0.killer())
        }

        fn resize(&self, size: Size) {
            self.0.resize(size);
        }

        fn send(&self, input: Input) {
            self.0.send(input);
        }

        fn files_picked(&self, id: u64, paths: Vec<PathBuf>) {
            self.0.files_picked(id, paths);
        }

        fn selected(&self, id: u64, index: Option<usize>) {
            self.0.selected(id, index);
        }

        fn set_visible(&self, visible: bool) {
            self.0.set_visible(visible);
        }

        fn close(self: Box<Self>) -> BoxFuture<()> {
            Box::pin(async move { self.0.close().await })
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use std::sync::Arc;

    use crate::warden::manager::Engine;

    pub fn chromium(_: bool) -> Option<Arc<dyn Engine>> {
        None
    }

    pub fn validate(_: &str, _: bool) -> Result<String, &'static str> {
        Err("warden.address_invalid")
    }

    pub fn browser_installed() -> bool {
        false
    }
}
