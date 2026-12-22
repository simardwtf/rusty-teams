//! Drives the owner's web vault in a private headless Chromium and maps it to the `surface`
//! types. The browser is reachable only through its debugging pipe, never a port.

mod address;
mod browser;
mod input;

pub use address::{AddressError, ServerAddress};
pub use browser::{Config, Session, StartError, lock_profile};
