//! The right-click menu of a chat file card. Each project with an item adds one member to
//! `FileCardMenuActions`: MailCraft's "Email this file" now, Files/Office's "Open in <Editor>"
//! when it lands. A card without an item for it keeps the message's right-click.

use gpui_kit::assets::IconName;
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem};
use gpui_kit::*;
use teams_core::{FileCard, FileKind};

use super::app_hooks;
use super::attachments::FileActivate;
use super::widgets::menu_icon;
use crate::i18n::tr;

#[derive(Clone)]
pub struct FileCardMenuActions {
    /// "Email this file": the card's file in a MailCraft draft.
    pub email: Option<FileActivate>,
}

impl FileCardMenuActions {
    /// The items that apply to `card`; `None` without any.
    fn for_card(self, card: &FileCard) -> Option<Self> {
        let actions = FileCardMenuActions {
            email: self.email.filter(|_| can_email(card)),
        };
        actions.email.is_some().then_some(actions)
    }

    /// "Email this file" appears once MailCraft's detection has answered, except in the Flatpak
    /// build of Teams, which cannot use MailCraft.
    fn email_now(&self, cx: &App) -> Option<FileActivate> {
        self.email.clone().filter(|_| app_hooks::email_offered(cx))
    }
}

/// A Loop component, or a card without a link to download its file from, cannot be emailed.
pub fn can_email(card: &FileCard) -> bool {
    !card.open_url.is_empty() && card.kind != FileKind::Loop
}

fn fill_file_card_menu(
    popup: PopupMenu,
    actions: &FileCardMenuActions,
    index: usize,
    cx: &App,
) -> PopupMenu {
    match actions.email_now(cx) {
        Some(email) => popup.item(
            PopupMenuItem::new(tr("mailcraft.email_this_file"))
                .icon(menu_icon(IconName::Mail))
                .on_click(move |_, _, cx| email(index, cx)),
        ),
        None => popup,
    }
}

/// The file card at `index` with its right-click menu. While the menu has no item, the
/// right-click goes on to the message.
pub fn with_file_card_menu(
    card_view: Stateful<Div>,
    card: &FileCard,
    index: usize,
    actions: FileCardMenuActions,
) -> AnyElement {
    let Some(actions) = actions.for_card(card) else {
        return card_view.into_any_element();
    };
    let pressed = actions.clone();
    card_view
        .on_mouse_down(MouseButton::Right, move |_, _, cx| {
            if pressed.email_now(cx).is_some() {
                cx.stop_propagation();
            }
        })
        .context_menu(move |popup, _, cx| fill_file_card_menu(popup, &actions, index, cx))
        .into_any_element()
}
