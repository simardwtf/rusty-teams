//! "Email this file" on a chat file card with the real MailCraft service behind the hook.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    Context, InputEvent as _, InteractiveElement as _, IntoElement, Modifiers, MouseButton,
    MouseDownEvent, MouseUpEvent, ParentElement as _, Render, Styled as _, TestAppContext,
    VisualTestContext, Window, div, point, px,
};
use store::Store;
use teams_core::{FileCard, FileKind};

use crate::data::Directory;
use crate::mailcraft::service::MailCraftService;
use crate::mailcraft::{Availability, MailCraftModel};
use app_conversation::views::attachments::{FileActions, attachments_view};
use app_conversation::views::file_card_menu::FileCardMenuActions;

/// A message with one file card. It counts the right-clicks that reach it.
struct Message {
    card: FileCard,
    actions: FileActions,
    right_clicks: Rc<Cell<usize>>,
}

impl Render for Message {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let right_clicks = self.right_clicks.clone();
        div()
            .size_full()
            .on_mouse_down(MouseButton::Right, move |_, _, _| {
                right_clicks.set(right_clicks.get() + 1)
            })
            .children(attachments_view(
                &[],
                &[],
                &[],
                &[],
                std::slice::from_ref(&self.card),
                "message",
                &Directory::default(),
                Some(&self.actions),
                None,
            ))
    }
}

fn card(kind: FileKind, open_url: &str) -> FileCard {
    FileCard {
        name: "Plan.pdf".to_owned(),
        kind,
        content_type: None,
        size: Some(2048),
        open_url: open_url.to_owned(),
    }
}

/// File actions whose "Email this file" records the card index it was given.
fn actions(emailed: Rc<RefCell<Vec<usize>>>) -> FileActions {
    FileActions {
        states: vec![None],
        activate: Rc::new(|_, _| {}),
        preview: Rc::new(|_, _, _| false),
        menu: Some(FileCardMenuActions {
            email: Some(Rc::new(move |index, _| emailed.borrow_mut().push(index))),
        }),
    }
}

/// The demo's MailCraft: installed and connected, nothing runs.
fn mailcraft(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let store = Arc::new(Store::open_in_memory().unwrap());
    cx.update(|cx| crate::mailcraft::service::install(store, true, cx));
}

fn right_click(cx: &mut VisualTestContext) {
    let on_card = point(px(20.), px(20.));
    cx.update(|window, cx| {
        window.render_frame(cx);
        for event in [
            MouseDownEvent {
                button: MouseButton::Right,
                position: on_card,
                modifiers: Modifiers::none(),
                click_count: 1,
                first_mouse: false,
            }
            .to_platform_input(),
            MouseUpEvent {
                button: MouseButton::Right,
                position: on_card,
                modifiers: Modifiers::none(),
                click_count: 1,
            }
            .to_platform_input(),
        ] {
            window.dispatch_event(event, cx);
            window.render_frame(cx);
        }
    });
}

fn menu_labels(cx: &mut VisualTestContext) -> Option<Vec<String>> {
    cx.update(|window, _| {
        window.try_find("popup-menu")?;
        let menu = window.within("popup-menu");
        Some(
            (0usize..)
                .map_while(|index| menu.try_find(index)?.label().map(str::to_owned))
                .collect(),
        )
    })
}

#[gpui_kit::test]
fn right_clicking_a_file_card_offers_email_this_file_instead_of_the_message_menu(
    cx: &mut TestAppContext,
) {
    mailcraft(cx);
    let emailed = Rc::new(RefCell::new(Vec::new()));
    let right_clicks = Rc::new(Cell::new(0));
    let (_, cx) = cx.add_window_view({
        let (emailed, right_clicks) = (emailed.clone(), right_clicks.clone());
        move |_, _| Message {
            card: card(FileKind::Pdf, "https://files.example/plan.pdf"),
            actions: actions(emailed),
            right_clicks,
        }
    });
    right_click(cx);
    assert_eq!(right_clicks.get(), 0, "the message got the right-click");
    assert_eq!(menu_labels(cx), Some(vec!["Email this file".to_owned()]));
    cx.update(|window, cx| window.within("popup-menu").click(0usize, cx));
    assert_eq!(*emailed.borrow(), [0]);
}

#[gpui_kit::test]
fn loop_cards_and_cards_without_a_link_leave_the_right_click_to_the_message(
    cx: &mut TestAppContext,
) {
    mailcraft(cx);
    for card in [
        card(FileKind::Loop, "https://loop.example/page"),
        card(FileKind::Pdf, ""),
    ] {
        let right_clicks = Rc::new(Cell::new(0));
        let (_, cx) = cx.add_window_view({
            let right_clicks = right_clicks.clone();
            move |_, _| Message {
                card,
                actions: actions(Rc::default()),
                right_clicks,
            }
        });
        right_click(cx);
        assert_eq!(right_clicks.get(), 1);
        assert_eq!(menu_labels(cx), None);
    }
}

/// Ruling R15: nothing is offered before detection has answered.
#[gpui_kit::test]
fn before_mailcraft_was_looked_for_the_right_click_stays_the_messages(cx: &mut TestAppContext) {
    mailcraft(cx);
    let service = cx.update(|cx| MailCraftService::get(cx).unwrap());
    let demo = service.read_with(cx, |mailcraft, _| mailcraft.model().clone());
    service.update(cx, |mailcraft, cx| {
        mailcraft.apply_model(MailCraftModel::default(), cx)
    });
    let right_clicks = Rc::new(Cell::new(0));
    let (_, window) = cx.add_window_view({
        let right_clicks = right_clicks.clone();
        move |_, _| Message {
            card: card(FileKind::Pdf, "https://files.example/plan.pdf"),
            actions: actions(Rc::default()),
            right_clicks,
        }
    });
    right_click(window);
    assert_eq!(right_clicks.get(), 1);
    assert_eq!(menu_labels(window), None);

    service.update(cx, |mailcraft, cx| mailcraft.apply_model(demo, cx));
    let (_, window) = cx.add_window_view({
        let right_clicks = right_clicks.clone();
        move |_, _| Message {
            card: card(FileKind::Pdf, "https://files.example/plan.pdf"),
            actions: actions(Rc::default()),
            right_clicks,
        }
    });
    right_click(window);
    assert_eq!(right_clicks.get(), 1);
    assert_eq!(
        menu_labels(window),
        Some(vec!["Email this file".to_owned()])
    );
}

/// A missing MailCraft keeps the item (its click opens the setup card); the Flatpak build of
/// Teams, which cannot use MailCraft at all, never offers it.
#[gpui_kit::test]
fn only_the_flatpak_build_of_teams_leaves_out_email_this_file(cx: &mut TestAppContext) {
    mailcraft(cx);
    let service = cx.update(|cx| MailCraftService::get(cx).unwrap());
    for (availability, offered) in [
        (Availability::Unavailable, false),
        (Availability::Missing, true),
    ] {
        service.update(cx, |mailcraft, cx| {
            mailcraft.apply_model(
                MailCraftModel {
                    availability: availability.clone(),
                    ..MailCraftModel::default()
                },
                cx,
            )
        });
        let right_clicks = Rc::new(Cell::new(0));
        let (_, window) = cx.add_window_view({
            let right_clicks = right_clicks.clone();
            move |_, _| Message {
                card: card(FileKind::Pdf, "https://files.example/plan.pdf"),
                actions: actions(Rc::default()),
                right_clicks,
            }
        });
        right_click(window);
        let menu = offered.then(|| vec!["Email this file".to_owned()]);
        assert_eq!(menu_labels(window), menu, "{availability:?}");
        assert_eq!(
            right_clicks.get(),
            usize::from(!offered),
            "{availability:?}"
        );
    }
}
