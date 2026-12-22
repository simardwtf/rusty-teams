//! The Warden tab: the setup card until a server address is saved, then the surface page that
//! shows the web vault. The page is covered while Teams shares the screen.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::v_flex;
use gpui_kit::*;

use super::Warden;
use crate::app_state::AppState;
use crate::call::ActiveCall;
use crate::i18n::tr;
use crate::surface::Cover;
use crate::theme;
use crate::views::app_hooks;

const CARD_WIDTH: f32 = 420.;
const CARD_RADIUS: f32 = 10.;

pub const PANEL_TAG: &str = "shell/islands/main";
pub const SETUP_TAG: &str = "shell/islands/main/warden-setup";
pub const SETUP_BUTTON_TAG: &str = "shell/islands/main/warden-setup/settings";
pub const PAGE_TAG: &str = "shell/islands/main/warden";

pub enum WardenPanelEvent {
    OpenSettings,
}

impl EventEmitter<WardenPanelEvent> for WardenPanel {}

pub struct WardenPanel {
    app: Entity<AppState>,
    warden: Option<Entity<Warden>>,
    shown: bool,
    /// The page takes the keyboard when it is drawn after the tab opened.
    focus_page: bool,
    _warden_observation: Option<Subscription>,
    _orgs_observation: Option<Subscription>,
    /// The orgs whose calls are watched, rebuilt when an org loads.
    call_watch: Vec<Subscription>,
}

/// Whether a call or a held call shares the screen or a window.
pub(crate) fn shares_screen(call: Option<&ActiveCall>, held: Option<&ActiveCall>) -> bool {
    [call, held]
        .into_iter()
        .flatten()
        .any(|call| call.model.local_share_source.is_some())
}

pub(crate) fn cover_for(sharing: bool) -> Option<Cover> {
    sharing.then_some(Cover::ScreenShare)
}

impl WardenPanel {
    pub fn new(app: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let warden = Warden::get(cx);
        let warden_observation = warden.as_ref().map(|warden| {
            cx.observe(warden, |this, _, cx| {
                this.sync(cx);
                cx.notify();
            })
        });
        let orgs_observation = crate::loaded_orgs::handle(cx).map(|orgs| {
            cx.observe(&orgs, |this, _, cx| {
                this.watch_calls(cx);
                this.sync(cx);
            })
        });
        let mut panel = WardenPanel {
            app,
            warden,
            shown: false,
            focus_page: false,
            _warden_observation: warden_observation,
            _orgs_observation: orgs_observation,
            call_watch: Vec::new(),
        };
        panel.watch_calls(cx);
        panel
    }

    /// Whether the tab is on screen. A page that is not keeps its browser but takes no input.
    pub fn set_shown(&mut self, shown: bool, cx: &mut Context<Self>) {
        if self.shown != shown {
            self.shown = shown;
            self.focus_page = shown;
            self.sync(cx);
        }
    }

    fn states(&self, cx: &App) -> Vec<Entity<AppState>> {
        let mut states = app_hooks::loaded_orgs(cx);
        if !states.contains(&self.app) {
            states.push(self.app.clone());
        }
        states
    }

    fn watch_calls(&mut self, cx: &mut Context<Self>) {
        self.call_watch = self
            .states(cx)
            .iter()
            .map(|state| cx.observe(state, |this, _, cx| this.sync(cx)))
            .collect();
    }

    fn sharing(&self, cx: &App) -> bool {
        self.states(cx).iter().any(|state| {
            let state = state.read(cx);
            shares_screen(state.call.as_ref(), state.held_call.as_ref())
        })
    }

    /// Hands the page what the window knows: shown or not, and covered or not.
    fn sync(&mut self, cx: &mut Context<Self>) {
        let Some(warden) = self.warden.clone() else {
            return;
        };
        let Some(page) = warden.read(cx).existing_page() else {
            return;
        };
        let (shown, cover) = (self.shown, cover_for(self.sharing(cx)));
        page.update(cx, |page, cx| {
            page.set_shown(shown, cx);
            page.set_covered(cover, cx);
        });
    }

    fn setup_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .debug_selector(|| SETUP_TAG.into())
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .p_4()
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(CARD_WIDTH))
                    .gap_3()
                    .p_5()
                    .rounded(px(CARD_RADIUS))
                    .bg(theme::popup())
                    .child(
                        div()
                            .text_size(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .child(tr("warden.setup_title")),
                    )
                    .child(
                        div()
                            .text_color(theme::text_muted())
                            .child(tr("warden.setup_body")),
                    )
                    .child(
                        div().debug_selector(|| SETUP_BUTTON_TAG.into()).child(
                            Button::new("warden-open-settings")
                                .label(tr("warden.open_settings"))
                                .primary()
                                .on_click(cx.listener(|_, _, _, cx| {
                                    cx.emit(WardenPanelEvent::OpenSettings)
                                })),
                        ),
                    ),
            )
    }
}

impl Render for WardenPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = self
            .warden
            .clone()
            .and_then(|warden| warden.update(cx, |warden, cx| warden.page(cx)));
        if let Some(page) = &page {
            self.sync(cx);
            if std::mem::take(&mut self.focus_page) {
                let focus = page.read(cx).focus_handle().clone();
                window.focus(&focus, cx);
            }
        }
        let body = match page {
            Some(page) => div()
                .debug_selector(|| PAGE_TAG.into())
                .size_full()
                .child(page)
                .into_any_element(),
            None => self.setup_card(cx).into_any_element(),
        };
        v_flex()
            .debug_selector(|| PANEL_TAG.into())
            .flex_1()
            .min_w_0()
            .size_full()
            .rounded(px(CARD_RADIUS))
            .bg(theme::surface())
            .overflow_hidden()
            .child(body)
    }
}
