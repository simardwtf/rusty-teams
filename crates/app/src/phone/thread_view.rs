use std::ops::Range;

use chrono::Local;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{Dialog, DialogFooter};
use gpui_kit::component::{Disableable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use phone_core::{Direction, SmsPeer};
use phone_store::MessageId;
use state::phone::model::{MessageRow, RowStatus};

use super::conversation_list::title;
use super::{Command, PhonePanel, Snapshot, composer::Composer, number_label};
use crate::i18n::tr;
use crate::theme;

/// Frames to keep following the newest message: the scroll extent is known one frame late.
const FOLLOW_FRAMES: u8 = 3;
const BUBBLE_MAX_WIDTH: f32 = 420.;

/// Byte ranges of the web links in a message body. Only `http://` and `https://` links count,
/// and trailing punctuation belongs to the sentence, not to the link.
pub(super) fn links(body: &str) -> Vec<Range<usize>> {
    const SCHEMES: [&str; 2] = ["https://", "http://"];
    const TRAILING: &[char] = &['.', ',', ';', ':', '!', '?', ')', ']', '}', '>', '\'', '"'];
    const LEADING: &[char] = &['(', '[', '{', '<', '\'', '"'];
    let mut found = Vec::new();
    let mut start = None;
    for (index, ch) in body
        .char_indices()
        .chain(std::iter::once((body.len(), ' ')))
    {
        match (start, ch.is_whitespace()) {
            (None, false) => start = Some(index),
            (Some(from), true) => {
                start = None;
                let token = &body[from..index];
                let skipped = token.len() - token.trim_start_matches(LEADING).len();
                let token = token.trim_start_matches(LEADING).trim_end_matches(TRAILING);
                let from = from + skipped;
                let scheme = SCHEMES.iter().find(|scheme| {
                    token.len() > scheme.len()
                        && token.is_char_boundary(scheme.len())
                        && token[..scheme.len()].eq_ignore_ascii_case(scheme)
                });
                if scheme.is_some() {
                    found.push(from..from + token.len());
                }
            }
            _ => {}
        }
    }
    found
}

fn status_key(status: &RowStatus) -> Option<&'static str> {
    match status {
        RowStatus::Received => None,
        RowStatus::Sending => Some("phone.state_sending"),
        RowStatus::Sent => Some("phone.state_sent"),
        RowStatus::NotConfirmed => Some("phone.state_not_confirmed"),
        RowStatus::Failed(_) => Some("phone.state_failed"),
        RowStatus::WillSendOnline => Some("phone.state_will_send"),
    }
}

impl PhonePanel {
    fn body(&self, row: &MessageRow, cx: &App) -> AnyElement {
        let ranges = links(&row.body);
        let marks = ranges.iter().map(|range| {
            (
                range.clone(),
                HighlightStyle {
                    color: Some(theme::accent()),
                    underline: Some(UnderlineStyle {
                        thickness: px(1.),
                        color: Some(theme::accent()),
                        wavy: false,
                    }),
                    ..HighlightStyle::default()
                },
            )
        });
        let text = StyledText::new(row.body.clone()).with_highlights(marks);
        if ranges.is_empty() {
            return text.into_any_element();
        }
        let urls: Vec<String> = ranges
            .iter()
            .map(|range| row.body[range.clone()].to_owned())
            .collect();
        let store = self.app.read(cx).store.clone();
        InteractiveText::new(("sms-body", row.id.0 as usize), text)
            .on_click(ranges, move |index, _, cx| {
                // Opening is the only thing a link ever does; the text is never fetched.
                crate::external_browser::open_url(cx, &store, &urls[index]);
            })
            .into_any_element()
    }

    fn confirm_send_again(&mut self, id: MessageId, window: &mut Window, cx: &mut Context<Self>) {
        if self.retrying == Some(id) {
            return;
        }
        let panel = cx.entity();
        window.open_dialog(cx, move |dialog: Dialog, _, _| {
            let panel = panel.clone();
            dialog
                .title(tr("phone.send_again"))
                .w(px(420.))
                .child(tr("phone.send_again_warning"))
                .child(
                    DialogFooter::new()
                        .child(
                            Button::new("sms-again-cancel")
                                .label(tr("common.cancel"))
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("sms-again-confirm")
                                .label(tr("phone.send_again"))
                                .primary()
                                .on_click(move |_, window, cx| {
                                    panel.update(cx, |panel, cx| {
                                        // A second confirm click while the first is pending.
                                        if panel.retrying == Some(id) {
                                            return;
                                        }
                                        panel.retrying = Some(id);
                                        panel.hub.read(cx).request(Command::ConfirmedAgain(id));
                                    });
                                    window.close_dialog(cx);
                                }),
                        ),
                )
        });
    }

    fn message(&self, row: &MessageRow, today: chrono::NaiveDate, cx: &mut Context<Self>) -> Div {
        let outgoing = row.direction == Direction::Outgoing;
        let id = row.id;
        let failed = matches!(row.status, RowStatus::Failed(_) | RowStatus::NotConfirmed);
        let mut meta = h_flex()
            .gap_2()
            .flex_wrap()
            .text_size(px(11.))
            .text_color(theme::text_muted())
            .child(app_base::format::post_time_label(
                row.at,
                today,
                app_base::format::Zone::Local,
            ));
        if let Some(key) = status_key(&row.status) {
            meta = meta.child(
                div()
                    .text_color(if failed {
                        theme::red_soft()
                    } else {
                        theme::text_muted()
                    })
                    .child(tr(key)),
            );
        }
        if let RowStatus::Failed(reason) = &row.status
            && !reason.is_empty()
        {
            meta = meta.child(div().truncate().child(reason.clone()));
        }
        let action = match row.status {
            RowStatus::Failed(_) => Some(
                Button::new(("sms-retry", id.0 as usize))
                    .label(tr("phone.retry"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.retrying != Some(id) {
                            this.retrying = Some(id);
                            this.hub.read(cx).request(Command::RetrySend(id));
                        }
                    })),
            ),
            RowStatus::NotConfirmed => Some(
                Button::new(("sms-again", id.0 as usize))
                    .label(tr("phone.send_again"))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.confirm_send_again(id, window, cx)
                    })),
            ),
            _ => None,
        };
        let bubble = v_flex()
            .max_w(px(BUBBLE_MAX_WIDTH))
            .min_w_0()
            .gap_1()
            .px_3()
            .py_2()
            .rounded(px(10.))
            .bg(if outgoing {
                theme::bubble_own()
            } else {
                theme::bubble_other()
            })
            .text_size(px(13.))
            .child(self.body(row, cx))
            .child(meta)
            .children(action);
        h_flex()
            .flex_none()
            .w_full()
            .when(outgoing, |line| line.justify_end())
            .child(bubble)
    }

    pub(super) fn thread(
        &mut self,
        view: &Snapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected = view
            .selected
            .and_then(|id| view.model.conversations().iter().find(|row| row.id == id));
        let Some(conversation) = selected else {
            return v_flex()
                .debug_selector(|| "shell/islands/main/phone-thread".into())
                .flex_1()
                .min_w_0()
                .h_full()
                .items_center()
                .justify_center()
                .text_color(theme::text_muted())
                .child(tr("phone.select"))
                .into_any_element();
        };
        let id = conversation.id;
        let messages = view.model.thread(id);
        let latest = (id, messages.last().map(|row| row.id));
        if self.last_message != Some(latest) {
            if self.last_message.is_none_or(|(previous, _)| previous != id) {
                let composer = self.composers.get(&id).cloned();
                window.defer(cx, move |window, cx| {
                    if let Some(composer) = composer {
                        composer.update(cx, |composer, cx| composer.focus(window, cx));
                    }
                });
            }
            self.last_message = Some(latest);
            self.follow = FOLLOW_FRAMES;
        }
        if self.follow > 0 {
            self.follow -= 1;
            self.scroll.scroll_to_bottom();
            cx.notify();
        }
        let hub = self.hub.clone();
        let composer = self
            .composers
            .entry(id)
            .or_insert_with(|| cx.new(|cx| Composer::new(hub, id, window, cx)))
            .clone();
        let today = Local::now().date_naive();
        // Calls go to phone numbers only, not to short codes or alphanumeric senders.
        let callable = match &conversation.peer {
            SmsPeer::Number(number) => Some(number.as_e164().to_owned()),
            SmsPeer::Other(_) => None,
        };
        let can_dial = self.dial_pad.read(cx).can_dial(view);
        let rows: Vec<Div> = messages
            .iter()
            .map(|row| self.message(row, today, cx))
            .collect();
        v_flex()
            .debug_selector(|| "shell/islands/main/phone-thread".into())
            .flex_1()
            .min_w_0()
            .h_full()
            .child(
                h_flex()
                    .flex_none()
                    .px_4()
                    .py_2()
                    .gap_2()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                div()
                                    .truncate()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(title(conversation)),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(12.))
                                    .text_color(theme::text_muted())
                                    .child(format!(
                                        "{} → {}",
                                        number_label(&conversation.own),
                                        super::peer_label(&conversation.peer)
                                    )),
                            ),
                    )
                    .children(callable.map(|number| {
                        div()
                            .debug_selector(|| "shell/islands/main/phone-thread/call".into())
                            .flex_none()
                            .child(
                                Button::new("phone-thread-call")
                                    .label(tr("phone.calls.call"))
                                    .disabled(!can_dial)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.dial(number.clone(), window, cx)
                                    })),
                            )
                    })),
            )
            .child(div().w_full().h(px(1.)).flex_none().bg(theme::border()))
            .child(
                v_flex()
                    .id("sms-thread")
                    .debug_selector(|| "shell/islands/main/phone-thread/messages".into())
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .p_4()
                    .gap_2()
                    .children(rows),
            )
            .child(div().w_full().h(px(1.)).flex_none().bg(theme::border()))
            .child(composer)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::links;

    fn found(body: &str) -> Vec<&str> {
        links(body).into_iter().map(|range| &body[range]).collect()
    }

    #[test]
    fn links_are_found_without_the_punctuation_around_them() {
        assert_eq!(
            found("see https://example.com/a?b=1, or (http://example.org/x)."),
            ["https://example.com/a?b=1", "http://example.org/x"]
        );
        assert_eq!(
            found("HTTPS://EXAMPLE.COM\nnext line http://example.net/"),
            ["HTTPS://EXAMPLE.COM", "http://example.net/"]
        );
    }

    #[test]
    fn only_web_links_are_links() {
        assert!(
            found("javascript:alert(1) file:///etc/passwd tel:+14385550100 https:// http://")
                .is_empty()
        );
        assert!(found("nothttps://example.com example.com www.example.com").is_empty());
    }

    #[test]
    fn multibyte_text_around_a_link_keeps_the_ranges_on_boundaries() {
        let body = "héllo → https://example.com/é ✓";
        assert_eq!(found(body), ["https://example.com/é"]);
    }
}
