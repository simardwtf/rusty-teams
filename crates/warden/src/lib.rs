//! Drives the owner's web vault in a private headless Chromium and maps it to the `surface`
//! types. The browser is reachable only through its debugging pipe, never a port.

mod address;

pub use address::{AddressError, ServerAddress};
