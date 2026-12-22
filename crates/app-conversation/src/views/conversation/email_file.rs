//! "Email this file" on a chat file card: MailCraft's item in the card's right-click menu.

use std::rc::Rc;

use teams_core::FileCard;

use super::ConversationView;
use crate::mailcraft::{EmailFile, FileSource};
use crate::views::app_hooks::email_file;
use crate::views::attachments::FileActivate;
use crate::views::file_card_menu::can_email;

impl ConversationView {
    /// Sends the file of the card at an index through MailCraft. `None` when no card of the
    /// message can be emailed: Loop components and cards without a link.
    pub(super) fn email_action(&self, files: &[FileCard]) -> Option<FileActivate> {
        if !files.iter().any(can_email) {
            return None;
        }
        let (app, window_id, cards) = (self.app.clone(), self.window_id, files.to_vec());
        Some(Rc::new(move |index, cx| {
            let Some(card) = cards.get(index) else {
                return;
            };
            let (app, fetched) = (app.clone(), card.clone());
            let request = EmailFile {
                name: card.name.clone(),
                size: card.size,
                source: FileSource::Fetch(Rc::new(move |target, cx| {
                    app.read(cx).fetch_shared_file(fetched.clone(), target, cx)
                })),
            };
            let window = cx
                .windows()
                .into_iter()
                .find(|window| window.window_id() == window_id);
            let Some(window) = window else {
                return;
            };
            // The click runs inside this window's update, which `window.update` cannot reenter.
            cx.defer(move |cx| {
                window
                    .update(cx, |_, window, cx| email_file(request, window, cx))
                    .ok();
            });
        }))
    }
}
