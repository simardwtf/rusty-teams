//! The question a quit asks while omp turns run (spec 7.6): stop them and quit,
//! the default, or keep the app open. `crate::quit` asks here first; the
//! children themselves are closed by the workspace's app-quit hook, whatever
//! path the quit took.

use gpui_kit::component::WindowExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{Dialog, DialogFooter};
use gpui_kit::component::v_flex;
use gpui_kit::*;

use super::workspace::{OmpWorkspace, QuitPhase, workspace};
use crate::i18n::{tr, tr_with};
use crate::quit::QuitFrom;
use crate::theme;

const DIALOG_WIDTH: f32 = 420.;

/// Whether a quit now would ask first: an omp turn runs and the question was
/// not answered with "Stop and quit" yet.
pub fn would_ask(cx: &App) -> bool {
    workspace(cx).is_some_and(|workspace| {
        let workspace = workspace.read(cx);
        workspace.quit != QuitPhase::Confirmed && asks(workspace)
    })
}

fn asks(workspace: &OmpWorkspace) -> bool {
    !workspace.is_demo() && workspace.running_turns() > 0
}

/// Shows the question instead of quitting. True when the quit waits for it:
/// its "Stop and quit" asks [`crate::quit::request`] again.
pub fn ask_before_quit(from: QuitFrom, cx: &mut App) -> bool {
    let Some(workspace) = workspace(cx) else {
        return false;
    };
    let phase = workspace.read(cx).quit;
    match phase {
        QuitPhase::Confirmed => return false,
        // The turns are being stopped; the quit follows on its own.
        QuitPhase::Stopping => return true,
        QuitPhase::Asking if question_open(cx) => {
            crate::main_window::show(cx);
            return true;
        }
        // The question went away with its window (closed into the tray):
        // ask again.
        QuitPhase::Asking | QuitPhase::Idle => {}
    }
    if !asks(workspace.read(cx)) {
        set_phase(&workspace, QuitPhase::Idle, cx);
        return false;
    }
    set_phase(&workspace, QuitPhase::Asking, cx);
    crate::main_window::show(cx);
    cx.defer(move |cx| open_question(workspace, from, cx));
    true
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

fn open_question(workspace: Entity<OmpWorkspace>, from: QuitFrom, cx: &mut App) {
    if workspace.read(cx).quit != QuitPhase::Asking {
        return;
    }
    let Some(window) = crate::main_window::current(cx) else {
        set_phase(&workspace, QuitPhase::Idle, cx);
        return;
    };
    let shown = workspace.clone();
    let opened = window.update(cx, move |_, window, cx| {
        window.open_dialog(cx, move |dialog: Dialog, _, cx| {
            question(dialog, shown.clone(), from, cx)
        });
    });
    if opened.is_err() {
        set_phase(&workspace, QuitPhase::Idle, cx);
    }
}

fn question(dialog: Dialog, workspace: Entity<OmpWorkspace>, from: QuitFrom, cx: &App) -> Dialog {
    let turns = workspace.read(cx).running_turns().to_string();
    let cancelled = workspace.clone();
    let stopped = workspace.clone();
    let closed = workspace;
    let footer = DialogFooter::new()
        .child(
            Button::new("omp-quit-cancel")
                .label(tr("common.cancel"))
                .on_click(move |_, window, cx| {
                    set_phase(&cancelled, QuitPhase::Idle, cx);
                    window.close_dialog(cx);
                }),
        )
        .child(
            // The default answer: abort the turns, then quit.
            Button::new("omp-quit-stop")
                .primary()
                .label(tr("omp.quit.stop_and_quit"))
                .on_click(move |_, window, cx| {
                    stopped.update(cx, |workspace, cx| {
                        workspace.stop_for_quit(cx, move |cx| crate::quit::request(from, cx))
                    });
                    window.close_dialog(cx);
                }),
        );
    dialog
        .w(px(DIALOG_WIDTH))
        // Escape and the close button keep the app open, as Cancel does.
        .on_close(move |_, _, cx| {
            if closed.read(cx).quit == QuitPhase::Asking {
                set_phase(&closed, QuitPhase::Idle, cx);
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
