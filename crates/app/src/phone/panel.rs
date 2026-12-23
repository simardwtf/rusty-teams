use std::collections::{HashMap, HashSet};
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::InputState;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use phone_core::PhoneNumber;
use phone_sip::CallId;
use phone_store::{ConversationId, MessageId};
use state::phone::account_choice;
use state::phone::call_model::CallState;
use state::phone::model::{Banner, RowStatus};
use state::phone::sync::SyncState;
use tokio::sync::oneshot;

use super::account_picker::AccountPicker;
use super::dial_pad::{DialPad, PadMode};
use super::worker::{CallAction, CallCommand, EMERGENCY};
use super::{Command, PhoneHub, Snapshot, composer::Composer, install, number_label};
use crate::{app_state::AppState, i18n::tr, theme};

const CALL_CLOCK_TICK: Duration = Duration::from_secs(1);

/// Whether the setup card asks for the sub account, the number and the server: the account is
/// connected, one of the three (or the SIP password) is missing and "Texts only for now" was not pressed.
pub(super) fn asks(view: &Snapshot, texts_only: bool) -> bool {
    !texts_only
        && view.connected
        && (account_choice::missing(&view.settings, &view.numbers).is_some()
            || view.sip.missing == Some(NO_SIP_PASSWORD))
}

const NO_SIP_PASSWORD: &str = "phone.calls.setup.no_password";

/// Whether the card's SIP password Save works: a sub account is chosen (the password belongs
/// to it), something is typed and no save is running.
pub(super) fn can_save_sip(view: &Snapshot, typed: bool, saving: bool) -> bool {
    view.settings.sub_account.is_some() && typed && !saving
}

/// Whether the card shows now. A restart of the call engine (a pick, a saved password) first
/// resets what the engine said, so the card keeps showing while the new start is in flight
/// instead of closing and reopening with a new picker.
pub(super) fn asking(view: &Snapshot, texts_only: bool, was_asking: bool) -> bool {
    asks(view, texts_only)
        || (was_asking
            && !texts_only
            && view.connected
            && view.sip.baresip.is_none()
            && view.sip.missing.is_none())
}

/// The card's intro: the choices missing, or the SIP password when it is all that is left.
/// None while a start is in flight or failed for another reason.
pub(super) fn intro_key(view: &Snapshot) -> Option<&'static str> {
    if account_choice::missing(&view.settings, &view.numbers).is_some() {
        Some("phone.choose.intro")
    } else if view.sip.missing == Some(NO_SIP_PASSWORD) {
        Some("phone.choose.intro_password")
    } else {
        None
    }
}

/// The number the header shows: the selected conversation's own, else the default number.
fn header_number(view: &Snapshot) -> Option<&PhoneNumber> {
    view.model
        .conversations()
        .iter()
        .find(|row| Some(row.id) == view.selected)
        .map(|row| &row.own)
        .or_else(|| account_choice::default_number(&view.settings, &view.numbers).map(|n| &n.e164))
}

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
    /// The SIP password of the chosen sub account, typed on the setup card.
    pub(super) sip_password: Entity<InputState>,
    pub(super) sip_saving: bool,
    pub(super) sip_error: Option<&'static str>,
    /// The sub account the typed SIP password was typed for.
    sub_seen: Option<String>,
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
    /// "Texts only for now" was pressed: the card stops asking until the app restarts.
    pub(super) texts_only: bool,
    /// The setup card was asking on the last frame (see [`asking`]).
    pub(super) was_asking: bool,
    /// The sub account, number and server selects, alive while the setup card shows them.
    pub(super) picker: Option<Entity<AccountPicker>>,
    _subscriptions: Vec<Subscription>,
}

impl PhonePanel {
    pub fn new(app: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let hub = install(app.read(cx).mode.demo, cx);
        hub.read(cx)
            .request(Command::Focus(window.is_window_active()));
        let email = cx.new(|cx| InputState::new(window, cx));
        let password = cx.new(|cx| InputState::new(window, cx).masked(true));
        let sip_password = cx.new(|cx| InputState::new(window, cx).masked(true));
        let sub_seen = hub.read(cx).view.settings.sub_account.clone();
        let dial_pad = cx.new(|cx| DialPad::new(hub.clone(), PadMode::Dial, window, cx));
        let keypad = cx.new(|cx| DialPad::new(hub.clone(), PadMode::Dtmf, window, cx));
        let subscriptions = vec![
            cx.observe_in(&hub, window, |this, hub, window, cx| {
                let view = hub.read(cx).view.clone();
                // A password typed for one sub account is never saved to another.
                if this.sub_seen != view.settings.sub_account {
                    this.sub_seen = view.settings.sub_account.clone();
                    this.sip_password
                        .update(cx, |input, cx| input.set_value("", window, cx));
                    this.sip_error = None;
                }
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
            cx.observe(&sip_password, |_, _, cx| cx.notify()),
            cx.observe(&email, |_, _, cx| cx.notify()),
            cx.observe(&dial_pad, |_, _, cx| cx.notify()),
        ];
        Self {
            app,
            hub,
            section: Section::Messages,
            email,
            password,
            sip_password,
            sip_saving: false,
            sip_error: None,
            sub_seen,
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
            texts_only: false,
            was_asking: false,
            picker: None,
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
        let own = header_number(view);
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
        self.was_asking = asking(&view, self.texts_only, self.was_asking);
        let card = self.section == Section::Status || !view.ready() || self.was_asking;
        // The lists load when the card shows and again each time it reopens.
        if view.loading || !card || !view.connected {
            self.picker = None;
        } else if self.picker.is_none() {
            let hub = self.hub.clone();
            self.picker = Some(cx.new(|cx| AccountPicker::new(hub, cx)));
        }
        let body = if view.loading {
            div().p_4().child(tr("phone.loading")).into_any_element()
        } else if card {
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

#[cfg(test)]
mod tests {
    use super::{PhonePanel, asking, asks, can_save_sip, header_number, intro_key};
    use crate::phone::worker::demo_snapshot;

    #[test]
    fn the_header_shows_no_number_without_a_choice() {
        let mut view = demo_snapshot();
        view.selected = None;
        view.settings.default_number = None;
        assert_eq!(header_number(&view), None);
        // A number the last sync no longer lists is no choice.
        view.settings.default_number = Some("+19995550123".into());
        assert_eq!(header_number(&view), None);
        let own = view.numbers[0].e164.clone();
        view.settings.default_number = Some(own.as_e164().to_owned());
        assert_eq!(header_number(&view), Some(&own));
        // A selected conversation keeps its own number.
        let row = view.model.conversations().first().expect("a demo thread");
        view.selected = Some(row.id);
        view.settings.default_number = None;
        assert_eq!(header_number(&view), Some(&row.own));
    }

    #[test]
    fn the_panel_asks_until_the_three_are_chosen() {
        let mut view = demo_snapshot();
        assert!(!asks(&view, false), "the demo has all three chosen");
        view.settings.sub_account = None;
        assert!(asks(&view, false));
        view.settings.sub_account = Some("100000_demo".into());
        view.settings.sip_server = None;
        assert!(asks(&view, false));
        view.settings.sip_server = Some("one.sip.example.net".into());
        view.settings.default_number = Some("+19995550123".into());
        assert!(asks(&view, false), "an unlisted number is not chosen");
        view.settings.default_number = Some(view.numbers[0].e164.as_e164().to_owned());
        assert!(!asks(&view, false));
        // Nothing to choose before an account is connected.
        view.settings.sub_account = None;
        view.connected = false;
        assert!(!asks(&view, false));
    }

    #[test]
    fn the_card_stays_while_the_sip_password_is_missing() {
        let mut view = demo_snapshot();
        assert!(!asks(&view, false));
        view.sip.missing = Some("phone.calls.setup.no_password");
        assert!(asks(&view, false));
        assert!(!asks(&view, true), "Texts only closes it");
        view.sip.missing = Some("phone.calls.setup.no_server");
        assert!(!asks(&view, false), "other reasons are not asked here");
    }

    #[test]
    fn the_sip_password_saves_only_for_a_chosen_sub_account() {
        let mut view = demo_snapshot();
        view.settings.sub_account = None;
        assert!(!can_save_sip(&view, true, false), "no sub account");
        view.settings.sub_account = Some("100000_demo".into());
        assert!(can_save_sip(&view, true, false));
        assert!(!can_save_sip(&view, false, false), "nothing typed");
        assert!(!can_save_sip(&view, true, true), "a save is running");
    }

    #[test]
    fn the_card_stays_while_an_engine_restart_is_in_flight() {
        let mut view = demo_snapshot();
        // A restart resets what the engine said; the card was open before it.
        view.sip.baresip = None;
        view.sip.missing = None;
        assert!(!asks(&view, false));
        assert!(
            asking(&view, false, true),
            "kept while the start is in flight"
        );
        assert!(!asking(&view, false, false), "not opened by a start");
        assert!(!asking(&view, true, true), "Texts only closes it");
        view.connected = false;
        assert!(
            !asking(&view, false, true),
            "nothing to ask when disconnected"
        );
        // The start reported and nothing is missing: the card closes.
        let mut view = demo_snapshot();
        view.sip.baresip = Some(state::phone::setup::BaresipStatus::Found);
        assert!(!asking(&view, false, true));
    }

    #[test]
    fn the_intro_names_what_is_missing() {
        let mut view = demo_snapshot();
        view.settings.sub_account = None;
        assert_eq!(intro_key(&view), Some("phone.choose.intro"));
        let mut view = demo_snapshot();
        view.sip.missing = Some("phone.calls.setup.no_password");
        assert_eq!(intro_key(&view), Some("phone.choose.intro_password"));
        view.sip.missing = None;
        assert_eq!(intro_key(&view), None, "a start in flight");
        view.sip.missing = Some("phone.calls.setup.bad_account");
        assert_eq!(intro_key(&view), None, "a failed start");
    }

    #[gpui_kit::test]
    fn changing_the_sub_account_clears_the_typed_sip_password(cx: &mut gpui_kit::TestAppContext) {
        use crate::layout_guard::frames::mount;
        use gpui_kit::VisualTestContext;
        let (handle, app) = mount(cx);
        let mut visual = VisualTestContext::from_window(handle, cx);
        let (panel, mut visual) =
            visual.add_window_view(|window, cx| PhonePanel::new(app, window, cx));
        visual.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel
                    .sip_password
                    .update(cx, |input, cx| input.set_value("typed-secret", window, cx));
            });
        });
        visual.update(|_, cx| {
            assert_eq!(
                panel.read(cx).sip_password.read(cx).value().as_ref(),
                "typed-secret"
            );
            crate::phone::edit_demo_settings(cx, |settings| {
                settings.sub_account = Some("200000_other".into());
            });
        });
        visual.run_until_parked();
        visual.update(|_, cx| {
            assert!(panel.read(cx).sip_password.read(cx).value().is_empty());
        });
    }

    #[test]
    fn texts_only_stops_the_asking() {
        let mut view = demo_snapshot();
        view.settings.sub_account = None;
        assert!(asks(&view, false));
        assert!(!asks(&view, true));
    }
}
