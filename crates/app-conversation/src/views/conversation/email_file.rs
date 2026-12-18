//! "Email this file" on a chat file card: MailCraft's item in the card's right-click menu.

use std::io;
use std::rc::Rc;

use gpui_kit::*;
use teams_core::FileCard;

use super::{ConversationView, DownloadEvent, save_file};
use crate::app_state::AppState;
use crate::channel_files::DownloadSource;
use crate::i18n::tr;
use crate::mailcraft::{EmailFile, FileFetch, FileSource, email_file};
use crate::runtime;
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
            let request = EmailFile {
                name: card.name.clone(),
                size: card.size,
                source: FileSource::Fetch(fetch(app.clone(), card.clone())),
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

/// Downloads the card's file to the path the MailCraft flow picks, as the card's own download does.
fn fetch(app: Entity<AppState>, card: FileCard) -> FileFetch {
    Rc::new(move |target, cx| {
        let Some(engine) = app.read(cx).engine.clone() else {
            return Task::ready(Err(tr("conversation.notice.not_connected")));
        };
        let card = card.clone();
        // The toast says the file is being prepared; the percentages go nowhere.
        let (events, _) = tokio::sync::mpsc::unbounded_channel::<DownloadEvent>();
        let saved = runtime::spawn(async move {
            save_file(&engine, &card, &target, &DownloadSource::Share, &events).await
        });
        cx.background_spawn(async move {
            saved
                .await
                .unwrap_or_else(|_| Err(io::Error::from(io::ErrorKind::Interrupted).to_string()))
        })
    })
}
