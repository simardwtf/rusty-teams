//! The three choices behind calls, as one view for the setup card and the settings page: the
//! sub account, the default number and the SIP server. Nothing is picked for the owner. The
//! lists come from the provider when the view first shows; a pick goes to the worker and shows
//! as chosen only once the worker's snapshot holds it.

use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use phone_core::ProviderNumber;
use state::phone::account_choice::{self, Warning};
use state::phone::settings::PhoneSettings;

use super::worker::{ChoiceEdit, Choices};
use super::{PhoneHub, number_label};
use crate::i18n::{tr, tr_with};
use crate::theme;
use crate::views::settings_rows::{Choice, select_with_width, text_button};

const SELECT_WIDTH: f32 = 340.;
const TITLE_WIDTH: f32 = 130.;

/// What the lists are doing.
enum Load {
    Loading,
    Loaded(Choices),
    Failed(&'static str),
}

pub(super) struct AccountPicker {
    hub: Entity<PhoneHub>,
    load: Load,
    /// Answers of an earlier load are dropped.
    generation: u64,
    /// The worker's refusal of the last pick.
    pick_error: Option<&'static str>,
    _hub: Subscription,
}

impl AccountPicker {
    pub(super) fn new(hub: Entity<PhoneHub>, cx: &mut Context<Self>) -> Self {
        let subscription = cx.observe(&hub, |_, _, cx| cx.notify());
        let mut picker = Self {
            hub,
            load: Load::Loading,
            generation: 0,
            pick_error: None,
            _hub: subscription,
        };
        picker.reload(cx);
        picker
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        self.load = Load::Loading;
        self.generation += 1;
        let generation = self.generation;
        let answer = self.hub.read(cx).choices();
        cx.spawn(async move |this, cx| {
            // A worker that went away drops the answer: that is a failed load too.
            let result = answer.await.unwrap_or(Err("phone.settings.error.servers"));
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation {
                    this.load = match result {
                        Ok(choices) => Load::Loaded(choices),
                        Err(key) => Load::Failed(key),
                    };
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn pick(&mut self, edit: ChoiceEdit, cx: &mut Context<Self>) {
        let answer = self.hub.read(cx).choose(edit);
        cx.spawn(async move |this, cx| {
            if let Ok(result) = answer.await {
                let _ = this.update(cx, |this, cx| {
                    this.pick_error = result.err();
                    cx.notify();
                });
            }
        })
        .detach();
    }
}

/// One entry of a select.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Entry {
    pub value: String,
    pub label: String,
}

/// Why a field shows as not chosen, or what the lists say about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Problem {
    /// The account lists no sub account at all.
    NoSubAccounts,
    /// The chosen sub account is not on the loaded list.
    SubAccountGone(String),
    /// The chosen number is not on the last sync's list.
    NumberGone(String),
}

/// One select: what is chosen, what can be.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct Field {
    /// The label of the stored choice; `None` when nothing valid is chosen.
    pub chosen: Option<String>,
    pub entries: Vec<Entry>,
    pub problems: Vec<Problem>,
}

/// What the picker shows for the stored settings and the lists loaded so far.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct Rows {
    pub sub_account: Field,
    pub number: Field,
    pub server: Field,
    pub warnings: Vec<Warn>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Warn {
    /// Incoming calls to the number go to another SIP account.
    RoutedElsewhere {
        account: String,
    },
    /// The server is not the number's; its own server is named.
    ServerElsewhere {
        server: String,
    },
    EncryptionOff,
}

fn same_pop(a: &str, b: &str) -> bool {
    !a.trim().is_empty() && a.trim() == b.trim()
}

pub(super) fn rows(
    settings: &PhoneSettings,
    numbers: &[ProviderNumber],
    choices: Option<&Choices>,
) -> Rows {
    let mut rows = Rows::default();

    // Sub account. Before the list loads the stored name shows as it is.
    let stored = settings.sub_account.clone();
    rows.sub_account.chosen = stored.clone();
    if let Some(choices) = choices {
        rows.sub_account.entries = choices
            .accounts
            .iter()
            .map(|account| Entry {
                value: account.username.clone(),
                label: if account.description.trim().is_empty() {
                    account.username.clone()
                } else {
                    format!("{} ({})", account.description.trim(), account.username)
                },
            })
            .collect();
        if choices.accounts.is_empty() {
            rows.sub_account.problems.push(Problem::NoSubAccounts);
        }
        if account_choice::sub_account_gone(settings, &choices.accounts) {
            rows.sub_account.chosen = None;
            rows.sub_account
                .problems
                .extend(stored.map(Problem::SubAccountGone));
        } else if let Some(entry) = rows
            .sub_account
            .entries
            .iter()
            .find(|entry| Some(&entry.value) == rows.sub_account.chosen.as_ref())
        {
            rows.sub_account.chosen = Some(entry.label.clone());
        }
    }

    // Default number, from the numbers the last sync listed.
    rows.number.entries = numbers
        .iter()
        .map(|number| {
            let label = number_label(&number.e164);
            Entry {
                value: number.e164.as_e164().to_owned(),
                label: if number.sms_enabled {
                    label
                } else {
                    tr_with("phone.choose.no_sms", &[("number", label.as_str())])
                },
            }
        })
        .collect();
    match account_choice::default_number(settings, numbers) {
        Some(number) => {
            rows.number.chosen = rows
                .number
                .entries
                .iter()
                .find(|entry| entry.value == number.e164.as_e164())
                .map(|entry| entry.label.clone());
        }
        None => rows
            .number
            .problems
            .extend(settings.default_number.clone().map(Problem::NumberGone)),
    }

    // Server. The number's own server is only named, never picked.
    rows.server.chosen = settings.sip_server.clone();
    let own_pop = account_choice::default_number(settings, numbers).and_then(|number| {
        choices?
            .routes
            .iter()
            .find(|route| route.e164 == number.e164)
            .map(|route| route.pop.clone())
    });
    if let Some(choices) = choices {
        rows.server.entries = choices
            .servers
            .iter()
            .map(|server| {
                let label = format!("{} ({})", server.name, server.hostname);
                Entry {
                    value: server.hostname.clone(),
                    label: if own_pop
                        .as_deref()
                        .is_some_and(|pop| same_pop(pop, &server.pop))
                    {
                        tr_with("phone.choose.number_server", &[("server", label.as_str())])
                    } else {
                        label
                    },
                }
            })
            .collect();
        if let Some(entry) = rows
            .server
            .entries
            .iter()
            .find(|entry| Some(&entry.value) == settings.sip_server.as_ref())
        {
            rows.server.chosen = Some(entry.label.clone());
        }
        let server_pop = settings.sip_server.as_deref().and_then(|host| {
            choices
                .servers
                .iter()
                .find(|server| server.hostname == host)
                .map(|server| server.pop.as_str())
        });
        rows.warnings =
            account_choice::warnings(settings, &choices.accounts, &choices.routes, server_pop)
                .into_iter()
                .map(|warning| match warning {
                    Warning::RoutedElsewhere { account } => Warn::RoutedElsewhere { account },
                    Warning::ServerElsewhere { pop } => Warn::ServerElsewhere {
                        server: choices
                            .servers
                            .iter()
                            .find(|server| same_pop(&server.pop, &pop))
                            .map(|server| format!("{} ({})", server.name, server.hostname))
                            .unwrap_or(pop),
                    },
                    Warning::EncryptionOff => Warn::EncryptionOff,
                })
                .collect();
    }
    rows
}

fn problem_text(problem: &Problem) -> String {
    match problem {
        Problem::NoSubAccounts => tr("phone.choose.no_sub_accounts"),
        Problem::SubAccountGone(name) => tr_with(
            "phone.choose.sub_account_gone",
            &[("account", name.as_str())],
        ),
        Problem::NumberGone(number) => {
            tr_with("phone.choose.number_gone", &[("number", number.as_str())])
        }
    }
}

fn warning_text(warning: &Warn) -> String {
    match warning {
        Warn::RoutedElsewhere { account } => {
            tr_with("phone.choose.warn_routed", &[("account", account.as_str())])
        }
        Warn::ServerElsewhere { server } => {
            tr_with("phone.choose.warn_server", &[("server", server.as_str())])
        }
        Warn::EncryptionOff => tr("phone.choose.warn_encryption"),
    }
}

impl AccountPicker {
    fn field(
        &self,
        id: &'static str,
        title: String,
        field: &Field,
        loading_entries: bool,
        edit: fn(String) -> ChoiceEdit,
        cx: &mut Context<Self>,
    ) -> Div {
        let view = cx.entity();
        let waiting = loading_entries && field.entries.is_empty();
        let label = match (&field.chosen, waiting) {
            (Some(label), _) => label.clone(),
            (None, true) => tr("phone.choose.loading"),
            (None, false) => tr("phone.choose.not_chosen"),
        };
        let entries = field
            .entries
            .iter()
            .map(|entry| {
                let (view, value) = (view.clone(), entry.value.clone());
                let checked = field.chosen.as_deref() == Some(entry.label.as_str());
                Choice::new(entry.label.clone(), checked, move |cx| {
                    let value = value.clone();
                    view.update(cx, |this, cx| this.pick(edit(value), cx))
                })
            })
            .collect();
        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x_2()
                    .gap_y_1()
                    .child(
                        div()
                            .w(px(TITLE_WIDTH))
                            .flex_none()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(title),
                    )
                    .child(select_with_width(
                        id,
                        label,
                        SELECT_WIDTH,
                        field.entries.is_empty(),
                        entries,
                    )),
            )
            .children(field.problems.iter().map(|problem| {
                div()
                    .text_size(px(12.))
                    .text_color(theme::red_soft())
                    .child(problem_text(problem))
            }))
    }
}

impl Render for AccountPicker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (settings, numbers) = {
            let hub = self.hub.read(cx);
            (hub.view.settings.clone(), hub.view.numbers.clone())
        };
        let loaded = match &self.load {
            Load::Loaded(choices) => Some(choices),
            _ => None,
        };
        let rows = rows(&settings, &numbers, loaded);
        let loading = matches!(self.load, Load::Loading);
        let failure = match &self.load {
            Load::Failed(key) => Some(*key),
            _ => None,
        };
        let sub_account = self.field(
            "phone-pick-sub-account",
            tr("phone.choose.sub_account"),
            &rows.sub_account,
            loading,
            ChoiceEdit::SubAccount,
            cx,
        );
        let number = self.field(
            "phone-pick-number",
            tr("phone.choose.number"),
            &rows.number,
            false,
            ChoiceEdit::Number,
            cx,
        );
        let server = self.field(
            "phone-pick-server",
            tr("phone.choose.server"),
            &rows.server,
            loading,
            ChoiceEdit::Server,
            cx,
        );
        v_flex()
            .debug_selector(|| "shell/islands/main/phone-setup/picker".into())
            .w_full()
            .gap_2()
            .child(sub_account)
            .child(number)
            .child(server)
            .when_some(failure, |picker, key| {
                picker.child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(div().text_color(theme::red_soft()).child(tr(key)))
                        .child(
                            text_button("phone-pick-retry", tr("phone.retry"))
                                .on_click(cx.listener(|this, _, _, cx| this.reload(cx))),
                        ),
                )
            })
            .when_some(self.pick_error, |picker, key| {
                picker.child(div().text_color(theme::red_soft()).child(tr(key)))
            })
            .children(rows.warnings.iter().map(|warning| {
                div()
                    .text_size(px(12.))
                    .text_color(theme::amber())
                    .child(warning_text(warning))
            }))
    }
}

#[cfg(test)]
mod tests {
    use phone_core::{CountryCode, NumberRoute, PhoneNumber, ProviderNumber, SipAccount};
    use phone_voipms::SipServer;
    use state::phone::settings::PhoneSettings;

    use super::{Problem, Warn, rows};
    use crate::phone::worker::Choices;

    fn number(text: &str, sms: bool) -> ProviderNumber {
        ProviderNumber {
            e164: PhoneNumber::parse(text, CountryCode::NANP).unwrap(),
            provider_ref: text.into(),
            sms_enabled: sms,
            sip_username: None,
        }
    }

    fn choices() -> Choices {
        Choices {
            accounts: ["100000_a", "100000_b", "100000_c"]
                .into_iter()
                .map(|user| SipAccount {
                    username: user.into(),
                    description: String::new(),
                    encrypted: None,
                })
                .collect(),
            routes: vec![NumberRoute {
                e164: PhoneNumber::parse("+15145550111", CountryCode::NANP).unwrap(),
                pop: "5".into(),
                sip_username: None,
            }],
            servers: ["montreal1", "toronto1"]
                .into_iter()
                .zip(["5", "6"])
                .map(|(name, pop)| SipServer {
                    pop: pop.into(),
                    name: name.into(),
                    hostname: format!("{name}.voip.ms"),
                    country: "CA".into(),
                })
                .collect(),
        }
    }

    #[test]
    fn nothing_is_chosen_for_a_new_install() {
        let _locale = crate::i18n::locale_test_lock();
        app_base::ui_locale::apply_locale("en");
        let numbers = [number("+15145550111", true), number("+15145550122", true)];
        let rows = rows(&PhoneSettings::default(), &numbers, Some(&choices()));
        assert_eq!(rows.sub_account.chosen, None);
        assert_eq!(rows.number.chosen, None);
        assert_eq!(rows.server.chosen, None);
        // Three sub accounts to choose from, none preselected.
        assert_eq!(rows.sub_account.entries.len(), 3);
        assert_eq!(rows.number.entries.len(), 2);
        assert!(rows.warnings.is_empty());
    }

    #[test]
    fn the_numbers_server_is_labelled_but_not_chosen() {
        let _locale = crate::i18n::locale_test_lock();
        app_base::ui_locale::apply_locale("en");
        let settings = PhoneSettings {
            default_number: Some("+15145550111".into()),
            ..PhoneSettings::default()
        };
        let rows = rows(&settings, &[number("+15145550111", true)], Some(&choices()));
        assert_eq!(rows.server.chosen, None);
        let labels: Vec<_> = rows
            .server
            .entries
            .iter()
            .map(|e| e.label.as_str())
            .collect();
        assert_eq!(
            labels,
            [
                "montreal1 (montreal1.voip.ms) · your number's server",
                "toronto1 (toronto1.voip.ms)"
            ]
        );
    }

    #[test]
    fn a_vanished_sub_account_shows_as_not_chosen_with_its_reason() {
        let settings = PhoneSettings {
            sub_account: Some("100000_old".into()),
            ..PhoneSettings::default()
        };
        // Before the list loads, the stored name shows as stored.
        assert_eq!(
            rows(&settings, &[], None).sub_account.chosen.as_deref(),
            Some("100000_old")
        );
        let loaded = rows(&settings, &[], Some(&choices())).sub_account;
        assert_eq!(loaded.chosen, None);
        assert_eq!(
            loaded.problems,
            [Problem::SubAccountGone("100000_old".into())]
        );
        let mut present = settings;
        present.sub_account = Some("100000_b".into());
        let kept = rows(&present, &[], Some(&choices())).sub_account;
        assert_eq!(kept.chosen.as_deref(), Some("100000_b"));
        assert!(kept.problems.is_empty());
    }

    #[test]
    fn an_empty_loaded_list_asks_for_a_sub_account_in_the_portal() {
        let empty = Choices {
            accounts: Vec::new(),
            ..choices()
        };
        let sub_account = rows(&PhoneSettings::default(), &[], Some(&empty)).sub_account;
        assert_eq!(sub_account.problems, [Problem::NoSubAccounts]);
        assert!(sub_account.entries.is_empty());
        // Not loaded is not empty.
        assert!(
            rows(&PhoneSettings::default(), &[], None)
                .sub_account
                .problems
                .is_empty()
        );
    }

    #[test]
    fn a_default_number_the_sync_lost_is_not_chosen() {
        let settings = PhoneSettings {
            default_number: Some("+15145550199".into()),
            ..PhoneSettings::default()
        };
        let number = rows(&settings, &[number("+15145550111", true)], None).number;
        assert_eq!(number.chosen, None);
        assert_eq!(
            number.problems,
            [Problem::NumberGone("+15145550199".into())]
        );
    }

    #[test]
    fn warnings_name_the_numbers_own_server() {
        let settings = PhoneSettings {
            sub_account: Some("100000_a".into()),
            default_number: Some("+15145550111".into()),
            sip_server: Some("toronto1.voip.ms".into()),
            ..PhoneSettings::default()
        };
        let rows = rows(&settings, &[number("+15145550111", true)], Some(&choices()));
        assert_eq!(
            rows.warnings,
            [Warn::ServerElsewhere {
                server: "montreal1 (montreal1.voip.ms)".into()
            }]
        );
    }
}
