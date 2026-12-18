//! The demo's MailCraft: installed, connected and with three unread messages. No process runs
//! and nothing connects.

use mailcraft_link::Capabilities;

use super::{Availability, MailCraftModel, Reach};

pub fn model() -> MailCraftModel {
    MailCraftModel {
        availability: Availability::Installed {
            version: "0.18.0".to_owned(),
            flatpak: false,
        },
        reach: Reach::Connected(Capabilities {
            compose: true,
            attach_path: true,
            pop_out: true,
            unread: true,
        }),
        unread: Some(3),
    }
}
