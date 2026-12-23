use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputContentType};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Disableable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use phone_core::{ProviderError, Secret};
use state::phone::setup::{
    BaresipStatus, CERTIFICATE_REJECTED_REASON, RegState, SetupStep, setup_step,
};
use state::phone::sync::SyncState;
use tokio::sync::oneshot;

use super::account_picker::AccountPicker;
use super::panel::{asks, can_save_sip};
use super::worker::{CallCommand, SipView};
use super::{Command, PhonePanel, PhonePanelEvent, Snapshot, number_label};
use crate::{
    i18n::{tr, tr_with},
    theme,
};

/// The calls part of the setup card, one piece at a time: baresip, then the SIP settings, then
/// the registration; `true` marks an error line. A rejected server certificate stays an error
/// with no way around the verification.
fn calls_setup_lines(sip: &SipView) -> Vec<(String, bool)> {
    let mut lines: Vec<(String, bool)> = Vec::new();
    match &sip.baresip {
        // The start task failed before it looked for baresip.
        None if sip.missing.is_some() => lines.extend(sip.missing.map(|key| (tr(key), true))),
        None => lines.push((tr("phone.calls.setup.checking"), false)),
        Some(baresip) => match setup_step(true, None, baresip.clone(), sip.registration.clone()) {
            SetupStep::InstallBaresip(hint) => {
                if let Some(found) = &hint.found {
                    lines.push((
                        tr_with(
                            "phone.calls.setup.too_old",
                            &[("found", found), ("need", hint.min_version)],
                        ),
                        true,
                    ));
                }
                lines.push((
                    tr_with(
                        hint.key,
                        &[("package", hint.package), ("min_version", hint.min_version)],
                    ),
                    false,
                ));
            }
            _ if sip.missing.is_some() => {
                lines.extend(sip.missing.map(|key| (tr(key), true)));
            }
            SetupStep::Ready => lines.push((tr("phone.calls.setup.registered"), false)),
            SetupStep::NotRegistered(reason) if reason == CERTIFICATE_REJECTED_REASON => {
                lines.push((tr(CERTIFICATE_REJECTED_REASON), true));
                lines.push((tr("phone.calls.setup.certificate_help"), false));
            }
            SetupStep::NotRegistered(reason) if !reason.is_empty() => lines.push((
                tr_with("phone.calls.setup.failed", &[("reason", &reason)]),
                true,
            )),
            _ if sip.registration == RegState::Registering => {
                lines.push((tr("phone.calls.setup.registering"), false))
            }
            _ => lines.push((tr("phone.calls.setup.not_registered"), false)),
        },
    }
    lines
}

impl PhonePanel {
    fn valid_credentials(&self, cx: &App) -> bool {
        let email = self.email.read(cx).value();
        !self.saving
            && email
                .trim()
                .split_once('@')
                .is_some_and(|(name, host)| !name.is_empty() && !host.is_empty())
            && !self.password.read(cx).value().is_empty()
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.valid_credentials(cx) || self.app.read(cx).mode.demo {
            return;
        }
        let email = self.email.read(cx).value().trim().to_owned();
        let password = self.password.update(cx, |field, cx| {
            let secret = Secret::new(field.value().to_string());
            // set_value is the public clear: it empties the text and the undo stack.
            // InputState has no separate public history-clear method.
            field.set_value("", window, cx);
            secret
        });
        self.saving = true;
        let (done, saved) = oneshot::channel();
        self.hub
            .read(cx)
            .request(Command::Save(email, password, done));
        cx.spawn(async move |this, cx| {
            let _ = saved.await;
            let _ = this.update(cx, |this, cx| {
                this.saving = false;
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The calls part of the setup card, with "Check again" whenever calls are not available.
    fn calls_setup(&self, view: &Snapshot, cx: &mut Context<Self>) -> Div {
        let sip = &view.sip;
        let lines = calls_setup_lines(sip);
        v_flex()
            .debug_selector(|| "shell/islands/main/phone-setup/calls".into())
            .gap_1()
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(tr("phone.calls.setup.title")),
            )
            .children(lines.into_iter().map(|(line, error)| {
                div()
                    .when(error, |line| line.text_color(theme::red_soft()))
                    .child(line)
            }))
            .when(
                !view.can_call() && (sip.baresip.is_some() || sip.missing.is_some()),
                |section| {
                    section.child(
                        h_flex().child(
                            Button::new("phone-sip-check")
                                .label(tr("phone.calls.setup.check"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.hub
                                        .read(cx)
                                        .request(Command::Calls(CallCommand::RetrySip))
                                })),
                        ),
                    )
                },
            )
    }

    fn save_sip(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = self.hub.read(cx).view.clone();
        let typed = !self.sip_password.read(cx).value().is_empty();
        if !can_save_sip(&view, typed, self.sip_saving) {
            return;
        }
        let password = self.sip_password.update(cx, |field, cx| {
            let secret = Secret::new(field.value().to_string());
            // set_value is the public clear: it empties the text and the undo stack.
            field.set_value("", window, cx);
            secret
        });
        self.sip_saving = true;
        self.sip_error = None;
        let answer = self.hub.read(cx).replace_sip_password(password);
        cx.spawn(async move |this, cx| {
            let result = answer.await;
            let _ = this.update(cx, |this, cx| {
                this.sip_saving = false;
                this.sip_error = result.ok().and_then(Result::err);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The SIP password of the chosen sub account: masked, never filled in, never shown.
    fn sip_password_row(&self, cx: &mut Context<Self>) -> Div {
        let view = self.hub.read(cx).view.clone();
        let chosen = view.settings.sub_account.is_some();
        let typed = !self.sip_password.read(cx).value().is_empty();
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
                            .w(px(130.))
                            .flex_none()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(tr("phone.settings.sip_password")),
                    )
                    .child(
                        div()
                            .debug_selector(|| "shell/islands/main/phone-setup/sip-password".into())
                            .w(px(240.))
                            .child(
                                Input::new(&self.sip_password)
                                    .content_type(InputContentType::Password)
                                    .disabled(!chosen),
                            ),
                    )
                    .child(
                        Button::new("phone-sip-save")
                            .label(tr("common.save"))
                            .primary()
                            .disabled(!can_save_sip(&view, typed, self.sip_saving))
                            .on_click(cx.listener(|this, _, window, cx| this.save_sip(window, cx))),
                    ),
            )
            .children(
                self.sip_error
                    .map(|key| div().text_color(theme::red_soft()).child(tr(key))),
            )
    }

    /// The three choices first, so they are the first thing seen after connecting. While one is
    /// missing the block says so and offers "Texts only for now".
    fn choose_block(
        &self,
        picker: Entity<AccountPicker>,
        asking: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        v_flex()
            .w_full()
            .gap_2()
            .pb_3()
            .border_b_1()
            .border_color(theme::border())
            .child(
                div()
                    .text_size(px(16.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(tr("phone.choose.title")),
            )
            .when(asking, |block| {
                block.child(
                    div()
                        .text_color(theme::amber())
                        .child(tr("phone.choose.intro")),
                )
            })
            .child(picker)
            .child(self.sip_password_row(cx))
            .when(asking, |block| {
                block.child(
                    h_flex().child(
                        div()
                            .debug_selector(|| "shell/islands/main/phone-setup/texts-only".into())
                            .child(
                                Button::new("phone-texts-only")
                                    .label(tr("phone.choose.texts_only"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.texts_only = true;
                                        cx.notify();
                                    })),
                            ),
                    ),
                )
            })
    }

    pub(super) fn setup(&self, view: &Snapshot, cx: &mut Context<Self>) -> AnyElement {
        let access = view.access_error();
        // The SMS section only handles the first two steps, independent of the SIP stack.
        let step = setup_step(
            view.connected,
            access.as_ref(),
            BaresipStatus::Missing,
            RegState::NotConfigured,
        );
        let demo = self.app.read(cx).mode.demo;
        let locked = demo || self.saving || view.error == Some("phone.error.database");
        let mut card = v_flex()
            .w_full()
            .max_w(px(540.))
            .flex_none()
            .p_4()
            .gap_2()
            .text_size(px(13.));
        if let SetupStep::AllowlistIp(ip) = step {
            // VoipMsClient resolves ip_not_enabled with getIP before publishing the error.
            let message = if ip.is_empty() {
                tr("phone.setup.no_ip")
            } else {
                tr_with("phone.setup.allowlist", &[("ip", &ip)])
            };
            card = card
                .child(div().text_color(theme::red_soft()).child(message))
                .child(
                    Button::new("phone-retry")
                        .label(tr("phone.retry"))
                        .on_click(
                            cx.listener(|this, _, _, cx| this.hub.read(cx).request(Command::Retry)),
                        ),
                );
        } else if matches!(access, Some(ProviderError::BadCredentials)) {
            card = card.child(
                div()
                    .text_color(theme::red_soft())
                    .child(tr("phone.setup.invalid")),
            );
        }
        // While a choice is missing it comes first, the first thing seen after connecting;
        // afterwards the account's own fields do.
        let asking = asks(view, self.texts_only);
        let choose = self
            .picker
            .clone()
            .map(|picker| self.choose_block(picker, asking, cx));
        let (first, later) = if asking {
            (choose, None)
        } else {
            (None, choose)
        };
        card = card.children(first);
        card = card
            .child(
                div()
                    .text_size(px(16.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(tr("phone.setup.title")),
            )
            .child(tr("phone.setup.email"))
            .child(
                div()
                    .debug_selector(|| "shell/islands/main/phone-setup/email".into())
                    .child(Input::new(&self.email).disabled(locked)),
            )
            .child(tr("phone.setup.password"))
            .child(
                div()
                    .debug_selector(|| "shell/islands/main/phone-setup/password".into())
                    .child(
                        Input::new(&self.password)
                            .content_type(InputContentType::Password)
                            .disabled(locked),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .debug_selector(|| "shell/islands/main/phone-setup/save".into())
                            .child(
                                Button::new("phone-save")
                                    .label(tr("common.save"))
                                    .primary()
                                    .disabled(locked || !self.valid_credentials(cx))
                                    .on_click(
                                        cx.listener(|this, _, window, cx| this.save(window, cx)),
                                    ),
                            ),
                    )
                    .when(demo, |line| line.child(tr("phone.setup.demo"))),
            )
            .child(tr("phone.setup.ddns"))
            .child(tr("phone.setup.device"));
        if view.connected {
            let backoff = matches!(view.sync, SyncState::Backoff { .. });
            let state = match view.sync {
                SyncState::Idle => "phone.synced",
                SyncState::Polling => "phone.loading",
                SyncState::Backoff { .. } => "phone.offline",
                SyncState::NeedsAttention(_) => "phone.attention",
            };
            card = card
                .child(
                    h_flex()
                        .gap_2()
                        .child(tr(state))
                        .when(view.ready(), |line| {
                            line.child(
                                Button::new("phone-refresh")
                                    .label(tr(if backoff {
                                        "phone.retry"
                                    } else {
                                        "phone.refresh"
                                    }))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.hub.read(cx).request(if backoff {
                                            Command::Retry
                                        } else {
                                            Command::Refresh
                                        })
                                    })),
                            )
                        })
                        .child(
                            Button::new("phone-pause")
                                .label(tr(if view.paused {
                                    "phone.resume"
                                } else {
                                    "phone.pause"
                                }))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let hub = this.hub.read(cx);
                                    hub.request(Command::Pause(!hub.view.paused));
                                })),
                        ),
                )
                .when(view.numbers.is_empty() && view.ready(), |card| {
                    card.child(tr("phone.no_numbers"))
                })
                .children(view.numbers.iter().map(|n| {
                    h_flex()
                        .gap_3()
                        .child(number_label(&n.e164))
                        .child(tr(if n.sms_enabled {
                            "phone.enabled"
                        } else {
                            "phone.disabled"
                        }))
                }));
        }
        card = card.children(later);
        card = card.child(self.calls_setup(view, cx));
        card = card.child(
            Button::new("phone-settings")
                .label(tr("phone.general"))
                .on_click(cx.listener(|_, _, _, cx| cx.emit(PhonePanelEvent::OpenSettings))),
        );
        div()
            .debug_selector(|| "shell/islands/main/phone-setup".into())
            .flex_1()
            .min_h_0()
            .w_full()
            .child(
                v_flex()
                    .id("phone-setup-scroll")
                    .size_full()
                    .items_center()
                    .overflow_y_scrollbar()
                    .child(card),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use state::phone::setup::{BaresipStatus, CERTIFICATE_REJECTED_REASON, RegState};

    use super::super::worker::SipView;
    use super::calls_setup_lines;
    use crate::i18n::tr;

    fn sip(baresip: BaresipStatus, registration: RegState, running: bool) -> SipView {
        SipView {
            baresip: Some(baresip),
            registration,
            missing: None,
            running,
        }
    }

    #[test]
    fn too_old_baresip_shows_the_versions_and_the_install_hint() {
        let _locale = crate::i18n::locale_test_lock();
        app_base::ui_locale::apply_locale("en");
        let lines = calls_setup_lines(&sip(
            BaresipStatus::TooOld {
                found: "1.0.0".into(),
                need: "1.1.0".into(),
            },
            RegState::NotConfigured,
            false,
        ));
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(
            lines[0],
            (
                "baresip 1.0.0 is installed, version 1.1.0 or newer is needed".to_owned(),
                true
            )
        );
        assert!(lines[1].0.contains("1.1.0 or newer"), "{lines:?}");
        #[cfg(target_os = "linux")]
        assert!(lines[1].0.contains("apt install baresip-core"), "{lines:?}");
    }

    #[test]
    fn a_rejected_certificate_explains_and_offers_no_bypass() {
        let _locale = crate::i18n::locale_test_lock();
        app_base::ui_locale::apply_locale("en");
        let lines = calls_setup_lines(&sip(
            BaresipStatus::Found,
            RegState::CertificateRejected,
            true,
        ));
        assert_eq!(
            lines,
            [
                (tr(CERTIFICATE_REJECTED_REASON), true),
                (tr("phone.calls.setup.certificate_help"), false),
            ]
        );
        assert!(lines[1].0.contains("Calls stay off"));
    }

    struct PasswordHolder {
        input: gpui_kit::Entity<gpui_kit::component::input::InputState>,
    }

    impl gpui_kit::Render for PasswordHolder {
        fn render(
            &mut self,
            _: &mut gpui_kit::Window,
            _: &mut gpui_kit::Context<Self>,
        ) -> impl gpui_kit::IntoElement {
            gpui_kit::component::input::Input::new(&self.input)
                .content_type(gpui_kit::component::input::InputContentType::Password)
        }
    }

    /// `set_value("")` is the public clear. It must drop the typed secret from undo.
    #[gpui_kit::test]
    fn saving_the_api_password_drops_it_from_undo(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::AppContext as _;
        use gpui_kit::component::input::InputState;
        cx.update(gpui_kit::init);
        let secret = "api-secret-undo";
        let (view, window_cx) = cx.add_window_view(|window, cx| {
            let input = cx.new(|cx| InputState::new(window, cx).masked(true));
            PasswordHolder { input }
        });
        window_cx.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.input.update(cx, |field, cx| field.focus(window, cx));
            });
            window.draw(cx).clear(cx);
            for ch in secret.chars() {
                window.dispatch_keystroke(gpui_kit::Keystroke::parse(&ch.to_string()).unwrap(), cx);
            }
            view.update(cx, |this, cx| {
                assert_eq!(this.input.read(cx).value().as_ref(), secret);
                this.input
                    .update(cx, |field, cx| field.set_value("", window, cx));
            });
            window.dispatch_keystroke(gpui_kit::Keystroke::parse("ctrl-z").unwrap(), cx);
            view.update(cx, |this, cx| {
                assert!(
                    !this.input.read(cx).value().contains(secret),
                    "undo restored the API password"
                );
            });
        });
    }
}
