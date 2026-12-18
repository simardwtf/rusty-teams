//! The message box under a session's transcript: what it may send, and its
//! buttons (Send, Steer while a turn runs, Stop).

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Textarea;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{Sizable as _, h_flex, v_flex};
use gpui_kit::*;

use super::panel::OmpPanel;
use crate::i18n::{tr, tr_with};
use crate::theme;

pub const COMPOSER_TAG: &str = "shell/islands/main/omp-session/composer";

/// Longest message the composer sends: one omp command frame
/// (`MAX_FRAME_BYTES`) minus room for the JSON envelope.
pub const LIMIT: usize = ::omp::MAX_PROMPT_BYTES;
const BUTTON_HEIGHT: f32 = 32.;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerError {
    /// Nothing but whitespace.
    Empty,
    /// The text does not fit one command frame.
    TooLarge { limit: usize },
}

/// Whether `text` can be sent as one prompt. The limit counts the bytes the
/// text takes inside the JSON frame, so a quote, a backslash or a control
/// character (newline, NUL) counts as its escape. Text is sent as data, never
/// as arguments: a leading `-` is fine.
pub fn validate(text: &str) -> Result<(), ComposerError> {
    if text.trim().is_empty() {
        return Err(ComposerError::Empty);
    }
    if encoded_len(text) > LIMIT {
        return Err(ComposerError::TooLarge { limit: LIMIT });
    }
    Ok(())
}

/// Bytes `text` takes as a JSON string body, as `serde_json` writes it.
fn encoded_len(text: &str) -> usize {
    text.chars()
        .map(|c| match c {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            c if (c as u32) < 0x20 => 6,
            c => c.len_utf8(),
        })
        .sum()
}

/// The refusal shown under the composer.
pub fn error_text(error: ComposerError) -> Option<String> {
    match error {
        ComposerError::Empty => None,
        ComposerError::TooLarge { limit } => Some(tr_with(
            "omp.composer.too_large",
            &[("limit", &(limit / 1024).to_string())],
        )),
    }
}

/// How a message sent while a turn runs is queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendMode {
    Prompt,
    Steer,
    FollowUp,
}

impl SendMode {
    pub fn behavior(self) -> Option<::omp::StreamingBehavior> {
        match self {
            SendMode::Prompt => None,
            SendMode::Steer => Some(::omp::StreamingBehavior::Steer),
            SendMode::FollowUp => Some(::omp::StreamingBehavior::FollowUp),
        }
    }
}

impl OmpPanel {
    /// The box, its refusal line and its buttons. `busy`: a turn runs, so
    /// Send steers it (or queues a follow-up) and Stop aborts it.
    pub(super) fn composer(&self, busy: bool, panel: &Entity<OmpPanel>) -> Div {
        let sender = panel.clone();
        let send = Button::new("omp-send")
            .primary()
            .h(px(BUTTON_HEIGHT))
            .label(if busy {
                tr("omp.composer.steer")
            } else {
                tr("common.send")
            })
            .tooltip(if busy {
                tr("omp.composer.steer_hint")
            } else {
                tr("omp.composer.send_hint")
            })
            .on_click(move |_, window, cx| {
                let mode = if busy {
                    SendMode::Steer
                } else {
                    SendMode::Prompt
                };
                sender.update(cx, |this, cx| this.send(mode, window, cx));
            });
        let queue = busy.then(|| {
            let panel = panel.clone();
            Button::new("omp-send-mode")
                .ghost()
                .small()
                .icon(IconName::ChevronDown)
                .tooltip(tr("omp.composer.more"))
                .dropdown_menu(move |menu, _, _| {
                    let steer = panel.clone();
                    let follow = panel.clone();
                    menu.item(PopupMenuItem::new(tr("omp.composer.steer_now")).on_click(
                        move |_, window, cx| {
                            steer.update(cx, |this, cx| this.send(SendMode::Steer, window, cx))
                        },
                    ))
                    .item(
                        PopupMenuItem::new(tr("omp.composer.follow_up")).on_click(
                            move |_, window, cx| {
                                follow.update(cx, |this, cx| {
                                    this.send(SendMode::FollowUp, window, cx)
                                })
                            },
                        ),
                    )
                })
        });
        let stopper = panel.clone();
        let stop = busy.then(|| {
            Button::new("omp-stop")
                .danger()
                .h(px(BUTTON_HEIGHT))
                .label(tr("common.stop"))
                .tooltip(tr("omp.composer.stop_hint"))
                .on_click(move |_, _, cx| stopper.update(cx, |this, cx| this.stop(cx)))
        });
        v_flex()
            .debug_selector(|| COMPOSER_TAG.into())
            .w_full()
            .flex_none()
            .px(px(16.))
            .pt(px(8.))
            .pb(px(12.))
            .gap(px(6.))
            .children(self.composer_error.clone().map(|error| {
                div()
                    .text_size(px(12.))
                    .text_color(theme::red_soft())
                    .child(error)
            }))
            .child(
                h_flex()
                    .w_full()
                    .items_end()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .px(px(12.))
                            .py(px(8.))
                            .rounded(px(8.))
                            .bg(theme::surface_raised())
                            .child(
                                Textarea::new(&self.composer_input)
                                    .appearance(false)
                                    .bordered(false),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_none()
                            .items_center()
                            .gap(px(4.))
                            .child(send)
                            .children(queue)
                            .children(stop),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{ComposerError, LIMIT, validate};

    #[test]
    fn empty_and_blank_text_is_not_sent() {
        assert_eq!(validate(""), Err(ComposerError::Empty));
        assert_eq!(validate(" \n\t  "), Err(ComposerError::Empty));
    }

    #[test]
    fn text_that_looks_like_a_flag_is_a_message() {
        assert_eq!(validate("-rf"), Ok(()));
        assert_eq!(validate("--help"), Ok(()));
    }

    #[test]
    fn the_limit_is_inclusive() {
        assert_eq!(LIMIT, ::omp::MAX_PROMPT_BYTES);
        assert_eq!(validate(&"a".repeat(LIMIT)), Ok(()));
        assert_eq!(
            validate(&"a".repeat(LIMIT + 1)),
            Err(ComposerError::TooLarge { limit: LIMIT })
        );
        // Multi-byte text is measured in bytes, not characters.
        let euros = "€".repeat(LIMIT / 3 + 1);
        assert_eq!(
            validate(&euros),
            Err(ComposerError::TooLarge { limit: LIMIT })
        );
    }

    #[test]
    fn nul_and_newlines_are_text_and_count_as_their_escapes() {
        assert_eq!(validate("line one\nline two\0end\r\n"), Ok(()));
        // Each newline takes two bytes in the frame (`\n`): half the limit in
        // newlines plus a letter no longer fits.
        let lines = format!("x{}", "\n".repeat(LIMIT / 2));
        assert_eq!(
            validate(&lines),
            Err(ComposerError::TooLarge { limit: LIMIT })
        );
        let fits = format!("x{}", "\n".repeat(LIMIT / 2 - 1));
        assert_eq!(validate(&fits), Ok(()));
    }
}
