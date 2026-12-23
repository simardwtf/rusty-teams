//! Settings page of the Phone rail: account credentials, messages, calls and contact names.
//! Everything goes through the phone worker; secrets only ever travel to the keyring.

use std::path::PathBuf;

use gpui_kit::component::input::{Input, InputContentType, InputEvent, InputState};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use phone_core::{Secret, SmsPeer};
use phone_voipms::SipServer;
use state::phone::settings::{MAX_BACKFILL_DAYS, PhoneSettings, Ringtone};

use super::worker::ChoiceEdit;
use super::{Done, PhoneHub, peer_label};
use crate::i18n::{tr, tr_with};
use crate::theme;
use crate::views::settings_rows::{
    Choice, ROW_INSET, caption, control_row, select, stacked_field, text_button, toggle_row,
};

/// Names are listed for this many conversations; the rest stay reachable from the thread.
const CONTACTS_SHOWN: usize = 50;
const DISABLED_OPACITY: f32 = 0.4;

struct Status {
    text: String,
    error: bool,
}

/// What the typed server field showed or sent last, so a blur sends only text the user
/// edited, never a difference to a snapshot that changed or lags.
struct ServerField {
    /// The text the field last showed from the snapshot or a pick, or last sent.
    shown: String,
    /// The snapshot's server when last looked at.
    snapshot: String,
}

impl ServerField {
    fn new(text: &str) -> Self {
        Self {
            shown: text.to_owned(),
            snapshot: text.to_owned(),
        }
    }

    /// The server `snapshot` names changed: the text to show, when the user left the field
    /// (`field_text`) unedited.
    fn adopt(&mut self, snapshot: &str, field_text: &str) -> Option<String> {
        if snapshot == self.snapshot {
            return None;
        }
        self.snapshot = snapshot.to_owned();
        if field_text != self.shown {
            return None;
        }
        self.shown = snapshot.to_owned();
        Some(snapshot.to_owned())
    }

    /// The text to send for the field's current `text`, when it was edited.
    fn typed(&mut self, text: &str) -> Option<String> {
        if text == self.shown {
            return None;
        }
        self.shown = text.to_owned();
        Some(text.to_owned())
    }

    /// The send of an edit failed: the field counts as showing `previous` again.
    fn failed(&mut self, previous: &str) {
        self.shown = previous.to_owned();
    }
}

pub struct PhoneView {
    hub: Entity<PhoneHub>,
    api_password: Entity<InputState>,
    sip_password: Entity<InputState>,
    sip_server: Entity<InputState>,
    backfill: Entity<InputState>,
    baresip_path: Entity<InputState>,
    audio_module: Entity<InputState>,
    audio_in: Entity<InputState>,
    audio_out: Entity<InputState>,
    aliases: Vec<(SmsPeer, Entity<InputState>)>,
    servers: Vec<SipServer>,
    server_field: ServerField,
    /// A server chosen from the list, to be shown in the text field on the next paint.
    picked: Option<String>,
    /// Saved text settings, written back into the fields on the next paint so a clamped or
    /// unreadable value shows what was stored.
    refresh: Option<PhoneSettings>,
    confirm_remove: bool,
    status: Option<Status>,
    _subscriptions: Vec<Subscription>,
}

fn secret_input(window: &mut Window, cx: &mut Context<PhoneView>) -> Entity<InputState> {
    let input = cx.new(|cx| InputState::new(window, cx));
    input.update(cx, |input, cx| input.toggle_masked(window, cx));
    input
}

fn text_input(value: &str, window: &mut Window, cx: &mut Context<PhoneView>) -> Entity<InputState> {
    let input = cx.new(|cx| InputState::new(window, cx));
    input.update(cx, |input, cx| input.set_value(value, window, cx));
    input
}

impl PhoneView {
    pub fn new(hub: Entity<PhoneHub>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings = hub.read(cx).settings().clone();
        let path = settings
            .baresip_path
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        let view = Self {
            api_password: secret_input(window, cx),
            sip_password: secret_input(window, cx),
            sip_server: text_input(settings.sip_server.as_deref().unwrap_or(""), window, cx),
            backfill: text_input(&settings.backfill_days.to_string(), window, cx),
            baresip_path: text_input(&path, window, cx),
            audio_module: text_input(&settings.audio_module, window, cx),
            audio_in: text_input(&settings.audio_device_in, window, cx),
            audio_out: text_input(&settings.audio_device_out, window, cx),
            aliases: Vec::new(),
            servers: Vec::new(),
            server_field: ServerField::new(settings.sip_server.as_deref().unwrap_or("")),
            picked: None,
            refresh: None,
            confirm_remove: false,
            status: None,
            _subscriptions: Vec::new(),
            hub,
        };
        let mut view = view;
        view._subscriptions
            .push(cx.observe(&view.hub, |_, _, cx| cx.notify()));
        for input in [
            view.sip_server.clone(),
            view.backfill.clone(),
            view.baresip_path.clone(),
            view.audio_module.clone(),
            view.audio_in.clone(),
            view.audio_out.clone(),
        ] {
            view._subscriptions
                .push(cx.subscribe(&input, |this, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                        this.save_text(cx);
                    }
                }));
        }
        view
    }

    fn settings(&self, cx: &App) -> PhoneSettings {
        self.hub.read(cx).settings().clone()
    }

    fn report(&mut self, result: Result<(), &'static str>, cx: &mut Context<Self>) {
        self.status = result.err().map(|key| Status {
            text: tr(key),
            error: true,
        });
        cx.notify();
    }

    /// Sends the settings to the worker and shows the failure, if any.
    fn save(&mut self, settings: PhoneSettings, cx: &mut Context<Self>) {
        let answer = self.hub.read(cx).save_settings(settings);
        self.wait(answer, cx);
    }

    /// Like `save`, then shows the stored values in the text fields. A failed `earlier` answer
    /// (the server pick sent with the same edit) stays shown when this save succeeds.
    fn save_and_refresh(
        &mut self,
        settings: PhoneSettings,
        earlier: Option<(Done, String)>,
        cx: &mut Context<Self>,
    ) {
        let stored = settings.normalized();
        let answer = self.hub.read(cx).save_settings(settings);
        self.finish(earlier, Some((answer, stored)), cx);
    }

    /// Waits for the answers and shows the first failure; the stored values replace the text
    /// fields when the save went through.
    fn finish(
        &mut self,
        earlier: Option<(Done, String)>,
        save: Option<(Done, PhoneSettings)>,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let mut first = Ok(());
            let mut server_failed = None;
            if let Some((answer, previous)) = earlier
                && let Ok(result) = answer.await
            {
                if result.is_err() {
                    server_failed = Some(previous);
                }
                first = result;
            }
            let mut stored = None;
            if let Some((answer, settings)) = save
                && let Ok(result) = answer.await
            {
                if result.is_ok() {
                    stored = Some(settings);
                }
                first = first.and(result);
            }
            let _ = this.update(cx, |this, cx| {
                if let Some(previous) = server_failed {
                    this.server_field.failed(&previous);
                }
                if stored.is_some() {
                    this.refresh = stored;
                }
                this.report(first, cx)
            });
        })
        .detach();
    }

    fn refresh_fields(&mut self, settings: &PhoneSettings, window: &mut Window, cx: &mut App) {
        let path = settings
            .baresip_path
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        for (input, value) in [
            (&self.backfill, settings.backfill_days.to_string()),
            (&self.baresip_path, path),
            (&self.audio_module, settings.audio_module.clone()),
            (&self.audio_in, settings.audio_device_in.clone()),
            (&self.audio_out, settings.audio_device_out.clone()),
        ] {
            if input.read(cx).value() != value.as_str() {
                input.update(cx, |input, cx| input.set_value(value, window, cx));
            }
        }
    }

    fn wait(&mut self, answer: Done, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            if let Ok(result) = answer.await {
                let _ = this.update(cx, |this, cx| this.report(result, cx));
            }
        })
        .detach();
    }

    fn change(&mut self, edit: impl FnOnce(&mut PhoneSettings), cx: &mut Context<Self>) {
        let mut settings = self.settings(cx);
        edit(&mut settings);
        self.save(settings, cx);
    }

    /// Takes the text fields; an unreadable number of days keeps the stored one.
    fn save_text(&mut self, cx: &mut Context<Self>) {
        let value = |input: &Entity<InputState>| input.read(cx).value().trim().to_owned();
        let mut settings = self.settings(cx);
        settings.audio_module = value(&self.audio_module);
        if !settings.audio_module_valid() {
            // Nothing is saved until the name is fixed; the stored module stays in use.
            self.report(Err("phone.settings.error.audio_module"), cx);
            return;
        }
        if let Ok(days) = value(&self.backfill).parse::<u16>() {
            settings.backfill_days = days.clamp(1, MAX_BACKFILL_DAYS);
        }
        settings.baresip_path = Some(value(&self.baresip_path))
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        settings.audio_device_in = value(&self.audio_in);
        settings.audio_device_out = value(&self.audio_out);
        // The server is the worker's to change: only text the user actually edited is sent.
        let earlier = {
            let previous = self.server_field.shown.clone();
            self.server_field
                .typed(&value(&self.sip_server))
                .map(|typed| {
                    (
                        self.hub.read(cx).choose(ChoiceEdit::Server(typed)),
                        previous,
                    )
                })
        };
        if settings != self.settings(cx) {
            self.save_and_refresh(settings, earlier, cx);
        } else {
            // Nothing pending leaves the shown error alone.
            if earlier.is_some() {
                self.finish(earlier, None, cx);
            }
            // An unreadable number of days was not saved: show the stored one again.
            self.refresh = Some(settings);
            cx.notify();
        }
    }

    fn load_servers(&mut self, cx: &mut Context<Self>) {
        let answer = self.hub.read(cx).choices();
        cx.spawn(async move |this, cx| {
            if let Ok(result) = answer.await {
                let _ = this.update(cx, |this, cx| match result {
                    Ok(choices) => {
                        this.servers = choices.servers;
                        this.status = None;
                        cx.notify();
                    }
                    Err(key) => this.report(Err(key), cx),
                });
            }
        })
        .detach();
    }

    /// A SIP secret is typed masked and never revealed into a selectable field.
    fn conceal_sip_secret(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sip_password.update(cx, |field, cx| {
            if !field.value().is_empty() && !field.presentation().is_masked() {
                field.set_masked(true, window, cx);
            }
        });
    }

    /// New passwords go to the keyring; the fields are emptied as soon as they are read.
    fn replace_credentials(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.hub.read(cx).email().is_empty() {
            return;
        }
        let mut take = |input: &Entity<InputState>, cx: &mut Context<Self>| {
            input.update(cx, |field, cx| {
                let text = field.value().to_string();
                field.set_value("", window, cx);
                (!text.is_empty()).then(|| Secret::new(text))
            })
        };
        let api = take(&self.api_password, cx);
        let sip = take(&self.sip_password, cx);
        if let Some(password) = api {
            let answer = self.hub.read(cx).replace_api_password(password);
            cx.spawn(async move |_, _| {
                let _ = answer.await;
            })
            .detach();
        }
        if let Some(password) = sip {
            let answer = self.hub.read(cx).replace_sip_password(password);
            self.wait(answer, cx);
        }
        cx.notify();
    }

    fn remove_account(&mut self, cx: &mut Context<Self>) {
        if !self.confirm_remove {
            self.confirm_remove = true;
            cx.notify();
            return;
        }
        self.confirm_remove = false;
        let answer = self.hub.read(cx).remove_account();
        self.wait(answer, cx);
        cx.notify();
    }

    fn set_alias(&mut self, peer: SmsPeer, cx: &mut Context<Self>) {
        let Some((_, input)) = self.aliases.iter().find(|(known, _)| *known == peer) else {
            return;
        };
        let name = input.read(cx).value().trim().to_owned();
        let current = self
            .hub
            .read(cx)
            .contacts()
            .into_iter()
            .find(|(known, _)| *known == peer)
            .and_then(|(_, alias)| alias)
            .unwrap_or_default();
        if name != current {
            let answer = self.hub.read(cx).set_alias(peer, name);
            self.wait(answer, cx);
        }
    }

    /// One name field per conversation, created when the conversation first shows.
    fn sync_aliases(
        &mut self,
        contacts: &[(SmsPeer, Option<String>)],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for (peer, alias) in contacts.iter().take(CONTACTS_SHOWN) {
            if self.aliases.iter().any(|(known, _)| known == peer) {
                continue;
            }
            let input = text_input(alias.as_deref().unwrap_or(""), window, cx);
            let owner = peer.clone();
            self._subscriptions.push(cx.subscribe(
                &input,
                move |this, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                        this.set_alias(owner.clone(), cx);
                    }
                },
            ));
            self.aliases.push((peer.clone(), input));
        }
    }

    fn credentials_section(&self, cx: &mut Context<Self>) -> Div {
        let hub = self.hub.read(cx);
        let email = hub.email().to_owned();
        let signed_in = if email.is_empty() {
            tr("phone.settings.no_account")
        } else {
            tr_with("phone.settings.signed_in", &[("email", email.as_str())])
        };
        let connected = !email.is_empty();
        v_flex()
            .w_full()
            .child(caption(tr("phone.settings.account_title")))
            .child(control_row(
                signed_in,
                tr("phone.settings.replace_hint"),
                div(),
            ))
            .child(stacked_field(
                tr("phone.settings.api_password"),
                "",
                Input::new(&self.api_password)
                    .content_type(InputContentType::Password)
                    .mask_toggle(),
            ))
            .child(stacked_field(
                tr("phone.settings.sip_password"),
                "",
                Input::new(&self.sip_password).content_type(InputContentType::Password),
            ))
            .child(control_row(
                tr("phone.settings.replace_credentials"),
                "",
                text_button(
                    "phone-settings-save-credentials",
                    tr("phone.settings.save_credentials"),
                )
                .when(connected, |button| {
                    button.on_click(
                        cx.listener(|this, _, window, cx| this.replace_credentials(window, cx)),
                    )
                })
                .when(!connected, |button| {
                    button
                        .opacity(DISABLED_OPACITY)
                        .cursor_default()
                        .hover(|button| button)
                }),
            ))
            .when(connected, |section| {
                let confirming = self.confirm_remove;
                section.child(control_row(
                    tr("phone.settings.remove_account"),
                    tr("phone.settings.remove_hint"),
                    h_flex()
                        .gap_2()
                        .when(confirming, |buttons| {
                            buttons.child(
                                text_button("phone-settings-remove-cancel", tr("common.cancel"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirm_remove = false;
                                        cx.notify();
                                    })),
                            )
                        })
                        .child(
                            text_button(
                                "phone-settings-remove",
                                tr(if confirming {
                                    "phone.settings.remove_confirm"
                                } else {
                                    "phone.settings.remove_account"
                                }),
                            )
                            .on_click(cx.listener(|this, _, _, cx| this.remove_account(cx))),
                        ),
                ))
            })
    }

    fn messages_section(&self, settings: &PhoneSettings, cx: &mut Context<Self>) -> Div {
        let (preview, paused) = (settings.preview_text, settings.pause_sending);
        v_flex()
            .w_full()
            .child(caption(tr("phone.settings.messages_title")))
            .child(stacked_field(
                tr("phone.settings.backfill_days"),
                tr("phone.settings.backfill_detail"),
                Input::new(&self.backfill),
            ))
            .child(
                toggle_row(
                    "phone-settings-preview",
                    tr("phone.settings.preview_text"),
                    tr("phone.settings.preview_detail"),
                    theme::text_muted(),
                    preview,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.change(|settings| settings.preview_text = !preview, cx)
                })),
            )
            .child(
                toggle_row(
                    "phone-settings-pause",
                    tr("phone.settings.pause_sending"),
                    tr("phone.settings.pause_detail"),
                    theme::text_muted(),
                    paused,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.change(|settings| settings.pause_sending = !paused, cx)
                })),
            )
    }

    fn calls_section(&self, settings: &PhoneSettings, cx: &mut Context<Self>) -> Div {
        let view = cx.entity();
        let current = settings.sip_server.clone().unwrap_or_default();
        let choices = self
            .servers
            .iter()
            .map(|server| {
                let (view, hostname) = (view.clone(), server.hostname.clone());
                let label = format!("{} ({})", server.name, server.hostname);
                Choice::new(label, hostname == current, move |cx| {
                    let hostname = hostname.clone();
                    view.update(cx, |this, cx| {
                        let answer = this
                            .hub
                            .read(cx)
                            .choose(ChoiceEdit::Server(hostname.clone()));
                        // The field shows the pick only once the worker accepted it.
                        cx.spawn(async move |this, cx| {
                            if let Ok(result) = answer.await {
                                let _ = this.update(cx, |this, cx| {
                                    if result.is_ok() {
                                        this.server_field.typed(&hostname);
                                        this.picked = Some(hostname);
                                    }
                                    this.report(result, cx)
                                });
                            }
                        })
                        .detach();
                    })
                })
            })
            .collect();
        let ringtone = settings.ringtone;
        let ringtone_choices = [Ringtone::Baresip, Ringtone::Silent]
            .into_iter()
            .map(|choice| {
                let view = view.clone();
                Choice::new(ringtone_label(choice), choice == ringtone, move |cx| {
                    view.update(cx, |this, cx| {
                        this.change(|settings| settings.ringtone = choice, cx)
                    })
                })
            })
            .collect();
        v_flex()
            .w_full()
            .child(caption(tr("phone.settings.calls_title")))
            .child(stacked_field(
                tr("phone.settings.sip_server"),
                tr("phone.settings.sip_server_detail"),
                Input::new(&self.sip_server),
            ))
            .child(control_row(
                tr("phone.settings.server_list"),
                "",
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        text_button(
                            "phone-settings-load-servers",
                            tr("phone.settings.load_servers"),
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.load_servers(cx))),
                    )
                    .when(!self.servers.is_empty(), |row| {
                        row.child(select(
                            "phone-settings-sip-server",
                            tr("phone.settings.choose_server"),
                            false,
                            choices,
                        ))
                    }),
            ))
            .child(stacked_field(
                tr("phone.settings.baresip_path"),
                tr("phone.settings.baresip_path_detail"),
                Input::new(&self.baresip_path),
            ))
            .child(stacked_field(
                tr("phone.settings.audio_module"),
                tr("phone.settings.audio_module_detail"),
                Input::new(&self.audio_module),
            ))
            .child(stacked_field(
                tr("phone.settings.audio_in"),
                tr("phone.settings.device_detail"),
                Input::new(&self.audio_in),
            ))
            .child(stacked_field(
                tr("phone.settings.audio_out"),
                tr("phone.settings.device_detail"),
                Input::new(&self.audio_out),
            ))
            .child(control_row(
                tr("phone.settings.ringtone"),
                "",
                select(
                    "phone-settings-ringtone",
                    ringtone_label(ringtone),
                    false,
                    ringtone_choices,
                ),
            ))
    }

    fn contacts_section(&self, contacts: &[(SmsPeer, Option<String>)]) -> Div {
        v_flex()
            .w_full()
            .child(caption(tr("phone.settings.contacts_title")))
            .child(
                div()
                    .px(px(ROW_INSET))
                    .pb(px(6.))
                    .text_size(px(12.))
                    .text_color(theme::text_muted())
                    .child(tr(if contacts.is_empty() {
                        "phone.settings.contacts_empty"
                    } else {
                        "phone.settings.contacts_hint"
                    })),
            )
            .children(
                contacts
                    .iter()
                    .take(CONTACTS_SHOWN)
                    .filter_map(|(peer, _)| {
                        let (_, input) = self.aliases.iter().find(|(known, _)| known == peer)?;
                        Some(stacked_field(peer_label(peer), "", Input::new(input)))
                    }),
            )
    }
}

fn ringtone_label(ringtone: Ringtone) -> String {
    tr(match ringtone {
        Ringtone::Baresip => "phone.settings.ringtone_baresip",
        Ringtone::Silent => "phone.settings.ringtone_silent",
    })
}

impl Render for PhoneView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.conceal_sip_secret(window, cx);
        if let Some(host) = self.picked.take() {
            self.sip_server
                .update(cx, |input, cx| input.set_value(host, window, cx));
        }
        if let Some(stored) = self.refresh.take() {
            self.refresh_fields(&stored, window, cx);
        }
        let settings = self.settings(cx);
        let snapshot_server = settings.sip_server.clone().unwrap_or_default();
        let field_text = self.sip_server.read(cx).value().to_string();
        if let Some(text) = self.server_field.adopt(&snapshot_server, &field_text) {
            self.sip_server
                .update(cx, |input, cx| input.set_value(text, window, cx));
        }
        let contacts = self.hub.read(cx).contacts();
        self.sync_aliases(&contacts, window, cx);
        v_flex()
            .w_full()
            .when_some(self.status.as_ref(), |page, status| {
                page.child(
                    div()
                        .px(px(ROW_INSET))
                        .py(px(6.))
                        .text_size(px(13.))
                        .text_color(if status.error {
                            theme::red_soft()
                        } else {
                            theme::text_muted()
                        })
                        .child(status.text.clone()),
                )
            })
            .child(self.credentials_section(cx))
            .child(self.messages_section(&settings, cx))
            .child(self.calls_section(&settings, cx))
            .child(self.contacts_section(&contacts))
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::TestAppContext;

    use super::{PhoneHub, PhoneView};

    #[gpui_kit::test]
    fn a_saved_sip_secret_is_not_left_selectable(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let hub = cx.update(|cx| PhoneHub::test_hub("owner@example.com", cx));
        let (view, window_cx) = cx.add_window_view(|window, cx| PhoneView::new(hub, window, cx));
        let secret = "sip-secret-not-for-clipboard";
        window_cx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.sip_password.update(cx, |field, cx| {
                    field.set_value(secret, window, cx);
                    field.set_masked(false, window, cx);
                    field.select_all(window, cx);
                });
            });
            window.draw(cx).clear(cx);
            view.update(cx, |this, cx| {
                let field = this.sip_password.read(cx);
                let holds_secret = field.value().contains(secret);
                assert!(
                    !holds_secret || (field.presentation().is_masked() && !field.is_copyable()),
                    "SIP secret is in a selectable unmasked field"
                );
            });
            view.update(cx, |this, cx| this.replace_credentials(window, cx));
            view.update(cx, |this, cx| {
                assert!(
                    !this.sip_password.read(cx).value().contains(secret),
                    "saving left the SIP secret in the field"
                );
            });
        });
    }
}

#[cfg(test)]
mod server_field_tests {
    use super::ServerField;

    #[test]
    fn a_server_picked_elsewhere_is_not_reverted_by_a_blur() {
        let mut field = ServerField::new("one.example");
        // Another place picks "two" while the field still shows "one".
        assert_eq!(
            field.adopt("two.example", "one.example"),
            Some("two.example".into())
        );
        assert_eq!(field.typed("two.example"), None);
    }

    #[test]
    fn a_blur_without_an_edit_sends_nothing_even_when_the_snapshot_differs() {
        let mut field = ServerField::new("one.example");
        // The snapshot changed under a field the user is editing: the text stays.
        assert_eq!(field.adopt("two.example", "my edit"), None);
        assert_eq!(field.typed("one.example"), None);
        assert_eq!(field.typed("my edit"), Some("my edit".into()));
        // Sent once; the same text is not sent again.
        assert_eq!(field.typed("my edit"), None);
        // A lagging snapshot does not overwrite what was just sent.
        assert_eq!(field.adopt("two.example", "my edit"), None);
    }

    #[test]
    fn a_failed_send_is_tried_again_on_the_next_blur() {
        let mut field = ServerField::new("");
        assert_eq!(field.typed("x.example"), Some("x.example".into()));
        field.failed("");
        assert_eq!(field.typed("x.example"), Some("x.example".into()));
    }
}
