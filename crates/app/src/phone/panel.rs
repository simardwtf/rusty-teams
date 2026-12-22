use std::collections::{HashMap, HashSet};
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::InputState;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use phone_sip::CallId;
use phone_store::{ConversationId, MessageId};
use state::phone::call_model::CallState;
use state::phone::model::{Banner, RowStatus};
use state::phone::sync::SyncState;
use tokio::sync::oneshot;

use super::dial_pad::{DialPad, PadMode};
use super::worker::{CallAction, CallCommand, EMERGENCY};
use super::{Command, PhoneHub, Snapshot, composer::Composer, install, number_label};
use crate::{app_state::AppState, i18n::tr, theme};

const CALL_CLOCK_TICK: Duration = Duration::from_secs(1);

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
    pub(super) dial_pad: Entity<DialPad>,
    pub(super) keypad: Entity<DialPad>,
    pub(super) keypad_open: bool,
    /// Calls with a command in flight: their buttons wait for the answer, so a double click
    /// sends one command.
    pub(super) busy: HashSet<CallId>,
    call_error: Option<&'static str>,
    /// A repaint is scheduled for the call clock.
    ticking: bool,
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
        let dial_pad = cx.new(|cx| DialPad::new(hub.clone(), PadMode::Dial, window, cx));
        let keypad = cx.new(|cx| DialPad::new(hub.clone(), PadMode::Dtmf, window, cx));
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
                if view.live.is_empty() {
                    this.keypad_open = false;
                    this.call_error = None;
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
            cx.observe(&dial_pad, |_, _, cx| cx.notify()),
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
            dial_pad,
            keypad,
            keypad_open: false,
            busy: HashSet::new(),
            call_error: None,
            ticking: false,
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

    /// Places a call from a thread or the history through the dial pad's one-at-a-time gate.
    pub(super) fn dial(&mut self, number: String, window: &mut Window, cx: &mut Context<Self>) {
        self.dial_pad
            .update(cx, |pad, cx| pad.dial(number, window, cx));
    }

    /// Sends one command for a call; the call's buttons stay disabled until it is answered.
    pub(super) fn act(&mut self, call: CallId, action: CallAction, cx: &mut Context<Self>) {
        if !self.busy.insert(call.clone()) {
            return;
        }
        let (reply, answer) = oneshot::channel();
        self.hub.read(cx).request(Command::Calls(CallCommand::Act(
            call.clone(),
            action,
            reply,
        )));
        self.call_error = None;
        cx.spawn(async move |this, cx| {
            let result = answer.await.unwrap_or(Err("phone.calls.error.action"));
            let _ = this.update(cx, |this, cx| {
                this.busy.remove(&call);
                this.call_error = result.err();
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    // Repaints once a second while a call is up, for its duration.
    fn tick(&mut self, view: &Snapshot, cx: &mut Context<Self>) {
        let up = view
            .live
            .iter()
            .any(|call| matches!(call.row.state, CallState::Established { .. }));
        if !up || self.ticking {
            return;
        }
        self.ticking = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(CALL_CLOCK_TICK).await;
            let _ = this.update(cx, |this, cx| {
                this.ticking = false;
                cx.notify();
            });
        })
        .detach();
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
                    .when(section == Section::Calls, |div| {
                        div.debug_selector(|| "phone/calls".into())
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
}

impl Render for PhonePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = self.hub.read(cx).view.clone();
        self.tick(&view, cx);
        let narrow = f32::from(window.viewport_size().width) < 850.;
        let body = if view.loading {
            div().p_4().child(tr("phone.loading")).into_any_element()
        } else if self.section == Section::Status || !view.ready() {
            self.setup(&view, cx).into_any_element()
        } else if self.section == Section::Calls {
            self.calls(&view, cx).into_any_element()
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
        // The dial pad shows its own errors except the emergency refusal of a thread or
        // history dial; those, and every dial error off the Calls section, show here.
        let dial_error =
            self.dial_pad.read(cx).error().filter(|error| {
                *error == EMERGENCY || self.section != Section::Calls || !view.ready()
            });
        let error = view.error.or(dial_error).or(self.call_error).or(banner);
        let notice = view.notice.map(|notice| {
            h_flex()
                .debug_selector(|| "shell/islands/main/phone-notice".into())
                .flex_none()
                .w_full()
                .px_3()
                .py_1()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(theme::red_soft())
                        .child(tr(notice.key())),
                )
                .child(
                    Button::new("phone-notice-dismiss")
                        .label(tr("phone.calls.dismiss"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.hub
                                .read(cx)
                                .request(Command::Calls(CallCommand::DismissNotice))
                        })),
                )
        });
        let incoming = self.incoming(&view, cx);
        let bars = self.call_bars(&view, cx);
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
            .children(error.map(|key| {
                div()
                    .px_3()
                    .py_1()
                    .text_color(theme::red_soft())
                    .child(tr(key))
            }))
            .children(notice)
            .children(incoming)
            .children(bars)
            .child(body)
    }
}
