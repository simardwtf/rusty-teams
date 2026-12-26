//! omp's part of a quit (spec 7.6), in two steps. A running turn asks first
//! (stop it and quit, the default, or keep the app open), which closes
//! nothing: MailCraft may still keep the app open. Right before the app goes,
//! the children, model-list probes and the daemon are closed off the UI
//! thread, bounded. The workspace's app-quit hook covers quits that skip this.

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
    workspace.quit.on_request(turns, question_open)
}

fn leaving_step(workspace: &OmpWorkspace) -> QuitStep {
    workspace.quit.on_leaving(workspace.has_quit_work())
}

/// Whether a quit now would not quit right away: omp asks or closes first.
pub fn would_ask(cx: &App) -> bool {
    workspace(cx).is_some_and(|workspace| {
        let workspace = workspace.read(cx);
        step(workspace, true) != QuitStep::Proceed || leaving_step(workspace) != QuitStep::Proceed
    })
}

/// Asks about a running turn, once in a quit. True when the quit waits: the
/// answer goes on with it or ends it.
pub fn ask_before_quit(cx: &mut App) -> bool {
    let Some(workspace) = workspace(cx) else {
        return false;
    };
    let phase = workspace.read(cx).quit;
    let asking = phase == QuitPhase::Asking;
    let open = asking && question_open(cx);
    let step = step(workspace.read(cx), open);
    match step {
        QuitStep::Proceed | QuitStep::Close => false,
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
    }
}

/// Closes omp when nothing can keep the app open any more. True when the quit
/// waits for that: `then` runs when it is done.
pub fn close_before_leaving(then: fn(&mut App), cx: &mut App) -> bool {
    let Some(workspace) = workspace(cx) else {
        return false;
    };
    match leaving_step(workspace.read(cx)) {
        QuitStep::Proceed | QuitStep::Ask => false,
        QuitStep::Wait => true,
        QuitStep::Close => {
            workspace.update(cx, |workspace, cx| workspace.close_for_quit(cx, then));
            true
        }
    }
}

/// The app stays open: "Stop and quit" was for that quit only.
pub fn cancelled(cx: &mut App) {
    if let Some(workspace) = workspace(cx) {
        let phase = workspace.read(cx).quit.cancelled();
        set_phase(&workspace, phase, cx);
    }
}

fn set_phase(workspace: &Entity<OmpWorkspace>, phase: QuitPhase, cx: &mut App) {
    workspace.update(cx, |workspace, cx| {
        workspace.quit = phase;
        cx.notify();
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

/// "Stop and quit" goes on with the quit; Cancel and Escape keep the app, and
/// end it for `crate::quit` too (a call already hung up, or a quit
/// macOS waits for an answer to).
fn answer(workspace: &Entity<OmpWorkspace>, stop: bool, cx: &mut App) {
    let before = workspace.read(cx).quit;
    if before != QuitPhase::Asking {
        return;
    }
    set_phase(workspace, before.answered(stop), cx);
    if stop {
        // Outside the update of the window the question is in.
        cx.defer(crate::quit::quit_now);
    } else {
        crate::quit::cancel(cx);
    }
}

/// Answers the open question as its buttons do.
#[cfg(test)]
pub(crate) fn answer_for_test(stop: bool, cx: &mut App) {
    let workspace = workspace(cx).expect("omp's workspace");
    answer(&workspace, stop, cx);
    if let Some(window) = crate::main_window::current(cx) {
        window
            .update(cx, |_, window, cx| window.close_dialog(cx))
            .ok();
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
