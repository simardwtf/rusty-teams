use gpui_kit::assets::IconName;
use gpui_kit::component::{
    scroll::{Scrollbar, ScrollbarAxis},
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::app_hooks;
use super::shortcuts::keys_for_label;
use super::sidebar::{SidebarTab, SidebarView};
use super::widgets::{RAIL_BADGE, badge_pill, filled_icon, icon};
use crate::activity::ActivityCenter;
use crate::agents::{AgentRuns, runs_handle};
use crate::app_state::{AppEvent, AppState};
use crate::i18n::tr;
use crate::sidebar_model::{any_unread_channel, unread_chat_count};
use crate::theme;
use app_ui_kit::layout::{ISLAND_GAP, RAIL_ITEM_WIDTH, RAIL_WIDTH};

const ITEM_HEIGHT: f32 = 52.;
const ICON_SIZE: f32 = 20.;
const LABEL_INSET: f32 = 2.;
const LABEL_HEIGHT: f32 = 12.;
const SCROLL_THUMB_WIDTH: f32 = 4.;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RailBadge {
    None,
    Count(u32),
    Dot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RailItem {
    tab: SidebarTab,
    label: String,
    shortcut_label: &'static str,
    icon: IconName,
    badge: RailBadge,
}

fn count_badge_for(count: usize) -> RailBadge {
    match count {
        0 => RailBadge::None,
        count => RailBadge::Count(count.min(u32::MAX as usize) as u32),
    }
}

fn rail_items(
    activity_unread: usize,
    unread_chats: usize,
    channel_dot: bool,
    calendar: bool,
    show_channels: bool,
    calls: bool,
    agents_running: Option<usize>,
) -> Vec<RailItem> {
    let mut items = vec![
        RailItem {
            tab: SidebarTab::Activity,
            label: tr("rail.activity"),
            shortcut_label: "Open Activity",
            icon: IconName::Bell,
            badge: count_badge_for(activity_unread),
        },
        RailItem {
            tab: SidebarTab::Chats,
            label: tr("rail.chat"),
            shortcut_label: "Show Chats",
            icon: IconName::MessageSquare,
            badge: if !show_channels && channel_dot && unread_chats == 0 {
                RailBadge::Dot
            } else {
                count_badge_for(unread_chats)
            },
        },
        RailItem {
            tab: SidebarTab::Channels,
            label: tr("rail.teams"),
            shortcut_label: "Show Channels",
            icon: IconName::Users,
            badge: if channel_dot {
                RailBadge::Dot
            } else {
                RailBadge::None
            },
        },
        RailItem {
            tab: SidebarTab::Calendar,
            label: tr("rail.calendar"),
            shortcut_label: "Open Calendar",
            icon: IconName::Calendar,
            badge: RailBadge::None,
        },
        RailItem {
            tab: SidebarTab::Calls,
            label: tr("rail.calls"),
            shortcut_label: "Show Calls",
            icon: IconName::Phone,
            badge: RailBadge::None,
        },
    ];
    if !show_channels {
        items.retain(|item| item.tab != SidebarTab::Channels);
    }
    if !calendar {
        items.retain(|item| item.tab != SidebarTab::Calendar);
    }
    if !calls {
        items.retain(|item| item.tab != SidebarTab::Calls);
    }
    if let Some(running) = agents_running {
        items.push(RailItem {
            tab: SidebarTab::Agents,
            label: tr("rail.agents"),
            shortcut_label: "Open Agents",
            icon: IconName::Bot,
            badge: count_badge_for(running),
        });
    }
    items
}

fn display_label(item: &RailItem) -> String {
    match item.tab {
        SidebarTab::Chats => tr("rail.chat_short"),
        SidebarTab::Calendar => tr("rail.calendar_short"),
        _ => item.label.clone(),
    }
}

fn tooltip_text(item: &RailItem) -> SharedString {
    match keys_for_label(item.shortcut_label) {
        Some(keys) => format!("{} ({keys})", item.label).into(),
        None => item.label.clone().into(),
    }
}

pub struct RailView {
    state: Entity<AppState>,
    activity: Entity<ActivityCenter>,
    sidebar: Entity<SidebarView>,
    runs: Option<Entity<AgentRuns>>,
    scroll: ScrollHandle,
    /// The open app the rail last scrolled to.
    revealed: Option<SidebarTab>,
    _observations: Vec<Subscription>,
}

fn item_element(item: &RailItem, active: bool) -> Stateful<Div> {
    let tooltip = tooltip_text(item);
    let color = if active {
        theme::accent_text()
    } else {
        theme::text_muted()
    };
    div()
        .id(SharedString::from(format!("rail-{}", item.label)))
        .debug_selector(|| format!("rail/{}", item.tab.key()))
        .relative()
        .w(px(RAIL_ITEM_WIDTH))
        .h(px(ITEM_HEIGHT))
        .flex()
        .flex_col()
        .flex_none()
        .items_center()
        .justify_center()
        .pt(px(2.))
        .gap(px(4.))
        .rounded(px(10.))
        .cursor_pointer()
        .when(active, |button| button.bg(theme::surface_raised()))
        .when(!active, |button| {
            button.hover(|button| button.bg(theme::row_hover()))
        })
        .child(if active {
            filled_icon(item.icon, ICON_SIZE, color)
        } else {
            icon(item.icon, ICON_SIZE, color)
        })
        .child(
            div()
                .max_w(px(RAIL_ITEM_WIDTH - 2. * LABEL_INSET))
                .truncate()
                .h(px(LABEL_HEIGHT))
                .text_size(px(9.))
                .line_height(px(LABEL_HEIGHT))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(color)
                .child(display_label(item)),
        )
        .children(badge(item.badge))
        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
}

impl RailView {
    pub fn new(
        state: Entity<AppState>,
        activity: Entity<ActivityCenter>,
        sidebar: Entity<SidebarView>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut observations = vec![
            cx.subscribe(&state, |_, _, event: &AppEvent, cx| {
                if rail_event(event) {
                    cx.notify();
                }
            }),
            cx.observe(&activity, |_, _, cx| cx.notify()),
            cx.observe(&sidebar, |_, _, cx| cx.notify()),
        ];
        observations.push(cx.observe_global::<app_hooks::PhoneStatus>(|_, cx| cx.notify()));
        let runs = runs_handle(cx);
        if let Some(runs) = &runs {
            observations.push(cx.observe(runs, |_, _, cx| cx.notify()));
        }
        observations.push(cx.observe_global::<app_hooks::OmpPending>(|_, cx| cx.notify()));
        observations.push(cx.observe_global::<app_hooks::WardenHooks>(|_, cx| cx.notify()));
        RailView {
            state,
            activity,
            sidebar,
            runs,
            scroll: ScrollHandle::new(),
            revealed: None,
            _observations: observations,
        }
    }

    fn item(&self, item: &RailItem, active: bool) -> AnyElement {
        let tab = item.tab;
        let sidebar = self.sidebar.clone();
        item_element(item, active)
            .on_click(move |_, window, cx| {
                // A click on MailCraft also starts it again after it was closed.
                if tab == SidebarTab::MailCraft {
                    app_hooks::open_mailcraft(window, cx);
                    return;
                }
                sidebar.update(cx, |sidebar, cx| sidebar.open_tab(tab, cx));
            })
            .into_any_element()
    }

    /// In the gap beside the items, so it takes no click from them.
    fn scrollbar(&self) -> Div {
        div().absolute().inset_0().child(
            Scrollbar::new(&self.scroll)
                .id("rail-scrollbar")
                .axis(ScrollbarAxis::Vertical)
                .viewport_from_layout()
                .styles(|styles| {
                    styles
                        .track(|track| track.width(px(ISLAND_GAP)))
                        .thumb(|thumb| {
                            thumb
                                .width(px(SCROLL_THUMB_WIDTH))
                                .inset(px((ISLAND_GAP - SCROLL_THUMB_WIDTH) / 2.))
                        })
                }),
        )
    }

    fn agents_running(&self, cx: &App) -> Option<usize> {
        let runs = self.runs.as_ref()?;
        crate::agents::agents_enabled(cx).then(|| runs.read(cx).running_count())
    }
}

fn rail_event(event: &AppEvent) -> bool {
    matches!(
        event,
        AppEvent::Sidebar
            | AppEvent::Directory
            | AppEvent::Status
            | AppEvent::CallHistory
            | AppEvent::Activity
            | AppEvent::Selection
            | AppEvent::Refresh
    )
}

fn badge(badge: RailBadge) -> Option<Div> {
    Some(match badge {
        RailBadge::None => return None,
        RailBadge::Dot => div()
            .absolute()
            .top(px(8.))
            .left(px(31.))
            .size(px(7.))
            .rounded_full()
            .bg(theme::accent()),
        RailBadge::Count(count) => {
            badge_pill(count, RAIL_BADGE, theme::accent(), theme::on_accent())
                .absolute()
                .top(px(5.))
                .left(px(28.))
        }
    })
}

/// The Warden tab, after the other apps, once a server address is saved.
fn warden_item() -> RailItem {
    RailItem {
        tab: SidebarTab::Warden,
        label: tr("warden.rail"),
        shortcut_label: "",
        icon: IconName::Lock,
        badge: RailBadge::None,
    }
}

/// MailCraft, last, where it opens inside Teams. A dot says that it wants to be looked at.
fn mailcraft_item(tab: app_hooks::MailCraftRailTab) -> RailItem {
    RailItem {
        tab: SidebarTab::MailCraft,
        label: tr("mailcraft.rail_label"),
        shortcut_label: "",
        icon: IconName::Mail,
        badge: match tab.unread {
            _ if tab.attention => RailBadge::Dot,
            Some(unread) => RailBadge::Count(unread),
            None => RailBadge::None,
        },
    }
}

impl Render for RailView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active = self.sidebar.read(cx).tab();
        let activity_unread = self.activity.read(cx).feed().bell_count()
            + crate::agent_api::unseen_proposal_count(cx);
        let (unread_chats, channel_dot, calendar, show_channels, calls, show_agents) = {
            let state = self.state.read(cx);
            let caps = state.mode.capabilities();
            (
                unread_chat_count(&state.sidebar.chats),
                any_unread_channel(&state.sidebar),
                state.calendar_available(),
                caps.teams_and_channels && !state.combined_chat_view(),
                caps.calls(),
                caps.mcp_agents,
            )
        };
        let agents = if show_agents {
            self.agents_running(cx)
        } else {
            None
        };
        let mut items = rail_items(
            activity_unread,
            unread_chats as usize,
            channel_dot,
            calendar,
            show_channels,
            calls,
            agents,
        );
        if show_agents {
            items.push(RailItem {
                tab: SidebarTab::Omp,
                label: tr("omp.rail"),
                shortcut_label: "Open OMP",
                icon: IconName::Code,
                badge: count_badge_for(app_hooks::omp_pending(cx)),
            });
        }
        items.push(RailItem {
            tab: SidebarTab::Phone,
            label: tr("rail.phone"),
            shortcut_label: "",
            icon: IconName::Smartphone,
            badge: count_badge_for(app_hooks::phone_status(cx).unread),
        });
        if app_hooks::warden_configured(cx) {
            items.push(warden_item());
        }
        if let Some(tab) = app_hooks::mailcraft_rail_tab(cx) {
            items.push(mailcraft_item(tab));
        }
        // Also an app a shortcut opens comes into view.
        if self.revealed != Some(active) {
            self.revealed = Some(active);
            if let Some(index) = items.iter().position(|item| item.tab == active) {
                self.scroll.scroll_to_item(index);
            }
        }
        div()
            .debug_selector(|| "shell/islands/rail".into())
            .relative()
            .w(px(RAIL_WIDTH))
            .h_full()
            .flex_none()
            .child(
                v_flex()
                    .id("rail-items")
                    .size_full()
                    .items_center()
                    .gap(px(2.))
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .children(items.iter().map(|item| self.item(item, item.tab == active)))
                    .children(app_hooks::mailcraft_launcher(cx)),
            )
            .child(self.scrollbar())
    }
}

#[cfg(test)]
mod tests {
    use app_base::ui_locale::apply_locale;

    use super::{RailBadge, count_badge_for, display_label, rail_items, tooltip_text};
    use crate::i18n::tr;
    use crate::views::sidebar::SidebarTab;

    #[test]
    fn items_follow_the_spec_order() {
        let _guard = crate::i18n::locale_test_lock();
        apply_locale("en");
        let tabs: Vec<SidebarTab> = rail_items(0, 0, false, true, true, true, None)
            .iter()
            .map(|item| item.tab)
            .collect();
        assert_eq!(
            tabs,
            [
                SidebarTab::Activity,
                SidebarTab::Chats,
                SidebarTab::Channels,
                SidebarTab::Calendar,
                SidebarTab::Calls
            ]
        );
    }

    #[test]
    fn french_rail_uses_short_labels_and_preserves_full_tooltips() {
        let _guard = crate::i18n::locale_test_lock();
        apply_locale("fr");
        let items = rail_items(0, 0, false, true, true, true, None);
        let chat = items
            .iter()
            .find(|item| item.tab == SidebarTab::Chats)
            .unwrap();
        let calendar = items
            .iter()
            .find(|item| item.tab == SidebarTab::Calendar)
            .unwrap();
        assert_eq!(display_label(chat), "Tchat");
        assert_eq!(display_label(calendar), "Agenda");
        assert_eq!(chat.label, "Conversation");
        assert_eq!(calendar.label, "Calendrier");
        assert!(tooltip_text(chat).starts_with("Conversation"));
        assert!(tooltip_text(calendar).starts_with("Calendrier"));
    }

    #[test]
    fn mailcraft_shows_its_unread_count_and_a_dot_when_it_wants_attention() {
        let _guard = crate::i18n::locale_test_lock();
        apply_locale("en");
        let badge = |unread, attention| {
            super::mailcraft_item(super::app_hooks::MailCraftRailTab { unread, attention }).badge
        };
        assert_eq!(badge(None, false), RailBadge::None);
        assert_eq!(badge(Some(3), false), RailBadge::Count(3));
        assert_eq!(badge(Some(3), true), RailBadge::Dot);
        assert_eq!(badge(None, true), RailBadge::Dot);
    }

    #[test]
    fn personal_context_shows_only_activity_and_chats() {
        apply_locale("en");
        let tabs: Vec<SidebarTab> = rail_items(0, 0, false, false, false, false, None)
            .iter()
            .map(|item| item.tab)
            .collect();
        assert_eq!(tabs, [SidebarTab::Activity, SidebarTab::Chats]);
    }

    #[test]
    fn calendar_is_left_out_when_unavailable() {
        let _guard = crate::i18n::locale_test_lock();
        apply_locale("en");
        let tabs: Vec<SidebarTab> = rail_items(0, 0, false, false, true, true, None)
            .iter()
            .map(|item| item.tab)
            .collect();
        assert!(!tabs.contains(&SidebarTab::Calendar));
        assert_eq!(tabs.len(), 4);
    }

    #[test]
    fn agents_comes_last_and_only_when_actions_exist() {
        let _guard = crate::i18n::locale_test_lock();
        apply_locale("en");
        assert_eq!(rail_items(0, 0, false, true, true, true, None).len(), 5);
        let with_agents = rail_items(0, 0, false, true, true, true, Some(2));
        assert_eq!(with_agents.len(), 6);
        assert_eq!(with_agents[5].tab, SidebarTab::Agents);
        assert_eq!(with_agents[5].label, tr("rail.agents"));
        assert_eq!(with_agents[5].badge, RailBadge::Count(2));
        assert_eq!(
            rail_items(0, 0, false, true, true, true, Some(0))[5].badge,
            RailBadge::None
        );
    }

    #[test]
    fn badges_follow_the_unread_inputs() {
        let _guard = crate::i18n::locale_test_lock();
        apply_locale("en");
        let items = rail_items(3, 5, true, true, true, true, None);
        assert_eq!(items[0].badge, RailBadge::Count(3));
        assert_eq!(items[1].badge, RailBadge::Count(5));
        assert_eq!(items[2].badge, RailBadge::Dot);
        assert_eq!(items[3].badge, RailBadge::None);
        assert_eq!(items[4].badge, RailBadge::None);
        let quiet = rail_items(0, 0, false, true, true, true, None);
        assert!(quiet.iter().all(|item| item.badge == RailBadge::None));
        assert_eq!(count_badge_for(usize::MAX), RailBadge::Count(u32::MAX));
    }

    #[test]
    fn every_item_shows_its_shortcut_in_the_tooltip() {
        let _guard = crate::i18n::locale_test_lock();
        let modifier = if cfg!(target_os = "macos") {
            "Cmd"
        } else {
            "Ctrl"
        };
        for locale in ["en", "fr"] {
            apply_locale(locale);
            let shift = tr("shortcuts.key.shift");
            let items = rail_items(0, 0, false, true, true, true, Some(0));
            let tooltips: Vec<_> = items
                .iter()
                .map(|item| tooltip_text(item).to_string())
                .collect();
            assert_eq!(
                tooltips,
                [
                    format!("{} ({modifier}+1)", tr("rail.activity")),
                    format!("{} ({modifier}+2)", tr("rail.chat")),
                    format!("{} ({modifier}+3)", tr("rail.teams")),
                    format!("{} ({modifier}+{shift}+4)", tr("rail.calendar")),
                    format!("{} ({modifier}+5)", tr("rail.calls")),
                    format!("{} ({modifier}+6)", tr("rail.agents")),
                ]
            );
        }
    }
}
