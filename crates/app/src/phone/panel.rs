use std::collections::HashMap;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::InputState;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use phone_store::{CallDirection, CallResult, ConversationId, MessageId};
use state::phone::model::{Banner, RowStatus};
use state::phone::sync::SyncState;

use super::{Command, PhoneHub, Snapshot, composer::Composer, install, number_label, peer_label};
use crate::{app_state::AppState, i18n::tr, theme};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Messages,
    Calls,
    Status,
}

pub enum PhonePanelEvent {
    OpenSettings,
}

impl EventEmitter<PhonePanelEvent> for PhonePanel {}

pub struct PhonePanel {
    pub(super) app: Entity<AppState>,
    pub(super) hub: Entity<PhoneHub>,
    section: Section,
    pub(super) email: Entity<InputState>,
    pub(super) password: Entity<InputState>,
    pub(super) saving: bool,
    pub(super) composers: HashMap<ConversationId, Entity<Composer>>,
    pub(super) scroll: ScrollHandle,
    pub(super) last_message: Option<(ConversationId, Option<MessageId>)>,
    pub(super) retrying: Option<MessageId>,
    pub(super) follow: u8,
    shown: bool,
    viewing: bool,
    _subscriptions: Vec<Subscription>,
}

impl PhonePanel {
    pub fn new(app: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let hub = install(app.read(cx).mode.demo, cx);
        hub.read(cx)
            .request(Command::Focus(window.is_window_active()));
        let email = cx.new(|cx| InputState::new(window, cx));
        let password = cx.new(|cx| InputState::new(window, cx).masked(true));
        let subscriptions = vec![
            cx.observe_in(&hub, window, |this, hub, window, cx| {
                let view = hub.read(cx).view.clone();
                if !view.email.is_empty()
                    && this.email.read(cx).value().is_empty()
                    && !this.email.read(cx).focus_handle(cx).is_focused(window)
                {
                    let email = view.email.clone();
                    this.email
                        .update(cx, |input, cx| input.set_value(email, window, cx));
                }
                if let Some(id) = this.retrying {
                    let waiting = view.selected.is_some_and(|conversation| {
                        view.model.thread(conversation).iter().any(|row| {
                            row.id == id
                                && matches!(
                                    row.status,
                                    RowStatus::Failed(_) | RowStatus::NotConfirmed
                                )
                        })
                    });
                    if !waiting || view.error.is_some() {
                        this.retrying = None;
                    }
                }
                this.sync_viewing(cx);
                cx.notify();
            }),
            cx.observe_window_activation(window, |this, window, cx| {
                this.hub
                    .read(cx)
                    .request(Command::Focus(window.is_window_active()));
                cx.notify();
            }),
            cx.observe(&password, |_, _, cx| cx.notify()),
            cx.observe(&email, |_, _, cx| cx.notify()),
        ];
        Self {
            app,
            hub,
            section: Section::Messages,
            email,
            password,
            saving: false,
            composers: HashMap::new(),
            scroll: ScrollHandle::new(),
            last_message: None,
            retrying: None,
            follow: 0,
            shown: false,
            viewing: false,
            _subscriptions: subscriptions,
        }
    }

    /// Whether the shell shows this panel. Unread counts only drop while a thread is on screen.
    pub fn set_shown(&mut self, shown: bool, cx: &mut Context<Self>) {
        if self.shown != shown {
            self.shown = shown;
            self.sync_viewing(cx);
        }
    }

    fn sync_viewing(&mut self, cx: &mut Context<Self>) {
        let hub = self.hub.read(cx);
        let viewing = self.shown && self.section == Section::Messages && hub.view.ready();
        if self.viewing != viewing {
            self.viewing = viewing;
            hub.request(Command::Viewing(viewing));
        }
    }

    fn header(&self, view: &Snapshot, cx: &mut Context<Self>) -> Div {
        let own = view
            .model
            .conversations()
            .iter()
            .find(|row| Some(row.id) == view.selected)
            .map(|row| &row.own)
            .or_else(|| view.numbers.iter().find(|n| n.sms_enabled).map(|n| &n.e164));
        let color = if !view.ready() {
            theme::red_soft()
        } else if matches!(view.sync, SyncState::Backoff { .. }) {
            theme::amber()
        } else {
            theme::green()
        };
        let tabs = [
            (Section::Messages, "phone.tab_messages"),
            (Section::Calls, "phone.tab_calls"),
            (Section::Status, "phone.tab_status"),
        ];
        h_flex()
            .debug_selector(|| "shell/islands/main/phone-header".into())
            .flex_none()
            .h(px(56.))
            .px_3()
            .gap_2()
            .child(
                div()
                    .font_weight(FontWeight::BOLD)
                    .text_size(px(16.))
                    .child(tr("rail.phone")),
            )
            .child(div().size(px(8.)).flex_none().rounded_full().bg(color))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(theme::text_muted())
                    .child(own.map(number_label).unwrap_or_default()),
            )
            .children(tabs.into_iter().map(|(section, key)| {
                div()
                    .when(section == Section::Status, |div| {
                        div.debug_selector(|| "phone/status".into())
                    })
                    .child(
                        Button::new(key)
                            .label(tr(key))
                            .when(section == self.section, |b| b.primary())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.section = section;
                                this.sync_viewing(cx);
                                cx.notify();
                            })),
                    )
            }))
    }

    fn calls(&self, view: &Snapshot) -> impl IntoElement + use<> {
        let today = chrono::Local::now().date_naive();
        v_flex()
            .id("phone-history")
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .p_4()
            .gap_2()
            .when(view.calls.is_empty(), |list| {
                list.child(tr("phone.no_calls"))
            })
            .children(view.calls.iter().map(|call| {
                let direction = match call.direction {
                    CallDirection::Incoming => "phone.incoming",
                    CallDirection::Outgoing => "phone.outgoing",
                };
                let result = match call.result {
                    Some(CallResult::Answered) => "phone.answered",
                    Some(CallResult::Declined) => "phone.declined",
                    Some(CallResult::Missed) => "phone.missed",
                    Some(CallResult::Failed) => "phone.failed",
                    None => "phone.unfinished",
                };
                h_flex()
                    .flex_none()
                    .gap_3()
                    .p_2()
                    .child(div().flex_1().child(peer_label(&call.peer)))
                    .child(tr(direction))
                    .child(tr(result))
                    .child(app_base::format::post_time_label(
                        call.started_at,
                        today,
                        app_base::format::Zone::Local,
                    ))
            }))
    }
}

impl Render for PhonePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = self.hub.read(cx).view.clone();
        let narrow = f32::from(window.viewport_size().width) < 850.;
        let body = if view.loading {
            div().p_4().child(tr("phone.loading")).into_any_element()
        } else if self.section == Section::Status || !view.ready() {
            self.setup(&view, cx).into_any_element()
        } else if self.section == Section::Calls {
            self.calls(&view).into_any_element()
        } else {
            h_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(self.conversations(&view, narrow, cx))
                .child(div().w(px(1.)).h_full().flex_none().bg(theme::border()))
                .child(self.thread(&view, window, cx))
                .into_any_element()
        };
        let banner = match view.model.banner() {
            Some(Banner::DailyWarn) => Some("phone.daily_warn"),
            Some(Banner::DailyExhausted) => Some("phone.daily_limit"),
            _ if view.paused => Some("phone.paused"),
            _ => None,
        };
        v_flex()
            .debug_selector(|| "shell/islands/main".into())
            .flex_1()
            .min_w_0()
            .size_full()
            .rounded(px(10.))
            .bg(theme::surface())
            .overflow_hidden()
            .child(self.header(&view, cx))
            .child(div().w_full().h(px(1.)).flex_none().bg(theme::border()))
            .children(view.error.or(banner).map(|key| {
                div()
                    .px_3()
                    .py_1()
                    .text_color(theme::red_soft())
                    .child(tr(key))
            }))
            .child(body)
    }
}
