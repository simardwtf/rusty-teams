//! omp's part of a quit (spec 7.6): `crate::quit` hands over here right
//! before it quits. A running turn asks first (stop it and quit, the default,
//! or keep the app open); then the children, model-list probes and the
//! daemon are closed off the UI thread, bounded, and the quit goes on. The
//! workspace's app-quit hook covers quits that skip this.

use gpui_kit::component::WindowExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{Dialog, DialogFooter};
use gpui_kit::component::v_flex;
use gpui_kit::*;

use super::workspace::{OmpWorkspace, QuitPhase, QuitStep, workspace};
use crate::i18n::{tr, tr_with};
use crate::theme;

const DIALOG_WIDTH: f32 = 420.;

fn step(workspace: &OmpWorkspace, question_open: bool) -> QuitStep {
    let turns = if workspace.is_demo() {
        0
    } else {
        workspace.running_turns()
    };
    workspace
        .quit
        .on_request(turns, workspace.has_quit_work(), question_open)
}

/// Whether a quit now would not quit right away: omp asks or closes first.
pub fn would_ask(cx: &App) -> bool {
    workspace(cx).is_some_and(|workspace| step(workspace.read(cx), true) != QuitStep::Proceed)
}

/// Takes over a quit that is about to happen. True when the quit waits: the
/// question or the closing finishes it when done.
pub fn ask_before_quit(cx: &mut App) -> bool {
    let Some(workspace) = workspace(cx) else {
        return false;
    };
    let phase = workspace.read(cx).quit;
    let asking = phase == QuitPhase::Asking;
    let open = asking && question_open(cx);
    let step = step(workspace.read(cx), open);
    match step {
        QuitStep::Proceed => false,
        QuitStep::Wait => {
            if asking {
                crate::main_window::show(cx);
            }
            true
        }
        QuitStep::Ask => {
            set_phase(&workspace, phase.after(step), cx);
            crate::main_window::show(cx);
            cx.defer(move |cx| open_question(workspace, cx));
            true
        }
        QuitStep::Close => {
            close_then_quit(&workspace, cx);
            true
        }
    }
}

fn set_phase(workspace: &Entity<OmpWorkspace>, phase: QuitPhase, cx: &mut App) {
    workspace.update(cx, |workspace, cx| {
        workspace.quit = phase;
        cx.notify();
    });
}

fn close_then_quit(workspace: &Entity<OmpWorkspace>, cx: &mut App) {
    workspace.update(cx, |workspace, cx| {
        workspace.close_for_quit(cx, crate::quit::quit_now)
    });
}

fn question_open(cx: &mut App) -> bool {
    crate::main_window::current(cx)
        .and_then(|window| {
            window
                .update(cx, |_, window, cx| window.has_active_dialog(cx))
                .ok()
        })
        .unwrap_or(false)
}

/// Opens the question. Without a window to show it in, the quit takes the
/// default answer instead of being dropped.
fn open_question(workspace: Entity<OmpWorkspace>, cx: &mut App) {
    if workspace.read(cx).quit != QuitPhase::Asking {
        return;
    }
    let shown = workspace.clone();
    let opened = crate::main_window::current(cx).is_some_and(|window| {
        window
            .update(cx, move |_, window, cx| {
                window.open_dialog(cx, move |dialog: Dialog, _, cx| {
                    question(dialog, shown.clone(), cx)
                });
            })
            .is_ok()
    });
    if !opened {
        answer(&workspace, true, cx);
    }
}

/// "Stop and quit" closes omp and quits; Cancel and Escape keep the app, and
/// end the quit for `crate::quit` too (a call already hung up, or a quit
/// macOS waits for an answer to).
fn answer(workspace: &Entity<OmpWorkspace>, stop: bool, cx: &mut App) {
    let before = workspace.read(cx).quit;
    if before != QuitPhase::Asking {
        return;
    }
    if stop {
        close_then_quit(workspace, cx);
    } else {
        set_phase(workspace, before.answered(false), cx);
        crate::quit::cancel(cx);
    }
}

fn question(dialog: Dialog, workspace: Entity<OmpWorkspace>, cx: &App) -> Dialog {
    let turns = workspace.read(cx).running_turns().to_string();
    let cancelled = workspace.clone();
    let stopped = workspace.clone();
    let closed = workspace;
    let footer = DialogFooter::new()
        .child(
            Button::new("omp-quit-cancel")
                .label(tr("common.cancel"))
                .on_click(move |_, window, cx| {
                    answer(&cancelled, false, cx);
                    window.close_dialog(cx);
                }),
        )
        .child(
            // The default answer: abort the turns, close omp, then quit.
            Button::new("omp-quit-stop")
                .primary()
                .label(tr("omp.quit.stop_and_quit"))
                .on_click(move |_, window, cx| {
                    answer(&stopped, true, cx);
                    window.close_dialog(cx);
                }),
        );
    dialog
        .w(px(DIALOG_WIDTH))
        // Escape and the close button keep the app open, as Cancel does.
        .on_close(move |_, _, cx| {
            if closed.read(cx).quit == QuitPhase::Asking {
                answer(&closed, false, cx);
            }
        })
        .footer(footer)
        .child(
            v_flex()
                .gap(px(12.))
                .text_color(theme::text())
                .child(
                    div()
                        .text_lg()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(tr("omp.quit.title")),
                )
                .child(tr_with("omp.quit.body", &[("count", turns.as_str())])),
        )
}
