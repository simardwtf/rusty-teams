//! Settings → MailCraft: where MailCraft is, how Teams starts and reaches it, and what the rail
//! shows. The setup card sits on top while MailCraft is missing or too old; otherwise a status
//! line says which MailCraft was found and whether files can be attached, or that the Flatpak
//! build of Teams cannot use MailCraft. Where MailCraft can be shown inside Teams there is a switch
//! for that.

use std::path::PathBuf;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::v_flex;
use gpui_kit::*;

use super::service::{MailCraft, MailCraftService};
use super::setup_card;
use super::{Availability, EmailLevel, MailCraftModel, MailCraftSettings, RailMode, Reach};
use crate::i18n::{tr, tr_with};
use crate::theme;
use crate::views::settings_rows::{
    Choice, ROW_INSET, control_row, locked_toggle_row, select, stacked_field, text_button,
    toggle_row,
};

const PORT_WIDTH: f32 = 96.;
pub const INSIDE_TAG: &str = "settings/mailcraft/inside";

#[derive(IntoElement)]
pub struct SettingsPage;

/// The two text fields, kept while the page is shown. They save on Enter and when they lose
/// the focus.
struct Fields {
    path: Entity<InputState>,
    port: Entity<InputState>,
    _subscriptions: [Subscription; 2],
}

impl Fields {
    fn new(mailcraft: Entity<MailCraft>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings = mailcraft.read(cx).settings().clone();
        let path_text = settings
            .path
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        let path = cx.new(|cx| InputState::new(window, cx));
        path.update(cx, |input, cx| input.set_value(path_text, window, cx));
        let port = cx.new(|cx| InputState::new(window, cx));
        port.update(cx, |input, cx| {
            input.set_value(settings.port.to_string(), window, cx)
        });
        let for_port = mailcraft.clone();
        let subscriptions = [
            cx.subscribe_in(&path, window, move |_, input, event: &InputEvent, _, cx| {
                if !commits(event) {
                    return;
                }
                let text = input.read(cx).value().trim().to_owned();
                let path = (!text.is_empty()).then(|| PathBuf::from(text));
                change_settings(&mailcraft, cx, |settings| settings.path = path);
            }),
            cx.subscribe_in(
                &port,
                window,
                move |_, input, event: &InputEvent, window, cx| {
                    if !commits(event) {
                        return;
                    }
                    let typed = input
                        .read(cx)
                        .value()
                        .trim()
                        .parse::<u16>()
                        .ok()
                        .filter(|port| *port != 0);
                    match typed {
                        Some(port) => {
                            change_settings(&for_port, cx, |settings| settings.port = port)
                        }
                        // Not a port: the field shows the saved one again.
                        None => {
                            let saved = for_port.read(cx).settings().port.to_string();
                            input.update(cx, |input, cx| input.set_value(saved, window, cx));
                        }
                    }
                },
            ),
        ];
        Fields {
            path,
            port,
            _subscriptions: subscriptions,
        }
    }
}

fn commits(event: &InputEvent) -> bool {
    matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. })
}

fn change_settings(
    mailcraft: &Entity<MailCraft>,
    cx: &mut App,
    change: impl FnOnce(&mut MailCraftSettings),
) {
    mailcraft.update(cx, |mailcraft, cx| {
        let mut settings = mailcraft.settings().clone();
        change(&mut settings);
        mailcraft.set_settings(settings, cx);
    });
}

impl RenderOnce for SettingsPage {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let page = v_flex().w_full();
        let Some(mailcraft) = MailCraftService::get(cx) else {
            return page;
        };
        let fields = window.use_keyed_state("mailcraft-settings-fields", cx, {
            let mailcraft = mailcraft.clone();
            move |window, cx| Fields::new(mailcraft, window, cx)
        });
        let (path, port) = {
            let fields = fields.read(cx);
            (fields.path.clone(), fields.port.clone())
        };
        let state = mailcraft.read(cx);
        let settings = state.settings().clone();
        let page = if state.needs_setup() {
            page.child(setup_card::inline(state))
        } else {
            let (title, detail, hint) = status(state.model(), settings.port);
            page.child(control_row(
                title,
                detail,
                text_button("mailcraft-check-again", tr("mailcraft.check_again")).on_click(
                    |_, _, cx| {
                        if let Some(mailcraft) = MailCraftService::get(cx) {
                            mailcraft.update(cx, |mailcraft, cx| mailcraft.check_again(cx));
                        }
                    },
                ),
            ))
            .children(hint.map(|hint| {
                div()
                    .px(px(ROW_INSET))
                    .pb(px(4.))
                    .text_size(px(12.))
                    .line_height(px(16.))
                    .text_color(theme::text_muted())
                    .child(hint)
            }))
        };
        let inside = inside_row(state, &mailcraft);
        let rail_choices = RailMode::ALL
            .into_iter()
            .map(|mode| {
                let mailcraft = mailcraft.clone();
                Choice::new(rail_label(mode), mode == settings.rail, move |cx| {
                    change_settings(&mailcraft, cx, |settings| settings.rail = mode)
                })
            })
            .collect();
        let (control, badge) = (mailcraft.clone(), mailcraft);
        page.children(inside)
            .child(stacked_field(
                tr("mailcraft.path_label"),
                "",
                Input::new(&path),
            ))
            .child(control_row(
                tr("mailcraft.port_label"),
                "",
                div().w(px(PORT_WIDTH)).flex_none().child(Input::new(&port)),
            ))
            .child(
                toggle_row(
                    "mailcraft-launch-with-control",
                    tr("mailcraft.launch_with_control"),
                    "",
                    theme::text_muted(),
                    settings.launch_with_control,
                )
                .on_click(move |_, _, cx| {
                    change_settings(&control, cx, |settings| {
                        settings.launch_with_control = !settings.launch_with_control
                    })
                }),
            )
            .child(
                toggle_row(
                    "mailcraft-show-badge",
                    tr("mailcraft.show_badge"),
                    "",
                    theme::text_muted(),
                    settings.badge,
                )
                .on_click(move |_, _, cx| {
                    change_settings(&badge, cx, |settings| settings.badge = !settings.badge)
                }),
            )
            .child(control_row(
                tr("mailcraft.show_in_rail"),
                "",
                select(
                    "mailcraft-rail",
                    rail_label(settings.rail),
                    false,
                    rail_choices,
                ),
            ))
    }
}

/// "Show MailCraft inside Rusty Teams", where this computer can do that at all.
fn inside_row(state: &MailCraft, mailcraft: &Entity<MailCraft>) -> Option<Div> {
    let tab = state.tab()?;
    let (id, title) = ("mailcraft-inside", tr("mailcraft.inside"));
    let flatpak = matches!(
        state.model().availability,
        Availability::Installed { flatpak: true, .. }
    );
    let row = if flatpak {
        let why = tr("mailcraft.inside_flatpak");
        locked_toggle_row(id, title, why, theme::text_muted(), false)
    } else {
        let detail = match tab.several_cards {
            true => tr("mailcraft.inside_several_cards"),
            false => String::new(),
        };
        let mailcraft = mailcraft.clone();
        toggle_row(
            id,
            title,
            detail,
            theme::text_muted(),
            state.settings().inside,
        )
        .on_click(move |_, _, cx| {
            change_settings(&mailcraft, cx, |settings| {
                settings.inside = !settings.inside
            })
        })
    };
    Some(
        div()
            .debug_selector(|| INSIDE_TAG.into())
            .w_full()
            .child(row),
    )
}

/// The status row: which MailCraft was found, what answers on the port, and a hint on how
/// files can be attached when nothing does.
fn status(model: &MailCraftModel, port: u16) -> (String, String, Option<String>) {
    let title = match &model.availability {
        Availability::Installed {
            version,
            flatpak: true,
        } => format!("MailCraft {version} (Flatpak)"),
        Availability::Installed { version, .. } => format!("MailCraft {version}"),
        _ => tr("mailcraft.settings_title"),
    };
    if model.availability == Availability::Unavailable {
        return (title, tr("mailcraft.unavailable_flatpak_teams"), None);
    }
    if !matches!(model.availability, Availability::Installed { .. }) {
        return (title, String::new(), None);
    }
    let port = port.to_string();
    let hint = || tr_with("mailcraft.setup_control_hint", &[("port", &port)]);
    match model.reach {
        Reach::Connected(_) if model.email_level() == EmailLevel::Attach => {
            (title, tr("mailcraft.status_connected"), None)
        }
        Reach::Connected(_) => (title, tr("mailcraft.status_connected_no_attach"), None),
        Reach::NoControl => (title, tr("mailcraft.status_no_control"), Some(hint())),
        Reach::PortTaken => (
            title,
            tr_with("mailcraft.status_port_taken", &[("port", &port)]),
            None,
        ),
        Reach::NotRunning => (title, hint(), None),
    }
}

fn rail_label(mode: RailMode) -> String {
    match mode {
        RailMode::Auto => tr("mailcraft.rail_auto"),
        RailMode::Always => tr("mailcraft.rail_always"),
        RailMode::Never => tr("mailcraft.rail_never"),
    }
}

#[cfg(test)]
mod tests {
    use super::{Availability, MailCraftModel, status};

    /// The Flatpak build of Teams cannot reach the host's MailCraft: the page says so instead of
    /// offering a setup it cannot finish.
    #[test]
    fn the_flatpak_build_of_teams_says_mailcraft_cannot_be_used() {
        let _guard = crate::i18n::locale_test_lock();
        app_base::ui_locale::apply_locale("en");
        let model = MailCraftModel {
            availability: Availability::Unavailable,
            ..MailCraftModel::default()
        };
        assert_eq!(
            status(&model, 7991),
            (
                "MailCraft".to_owned(),
                "MailCraft cannot be used from the Flatpak build of Teams".to_owned(),
                None
            )
        );
    }
}
