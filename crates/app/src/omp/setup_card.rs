//! Shown instead of sessions while omp cannot be used: not found, not
//! runnable, or older than the version the panel speaks to. Nothing spawns
//! until a check passes.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::v_flex;
use gpui_kit::*;

use super::panel::OmpPanel;
use super::workspace::SetupProblem;
use crate::i18n::{tr, tr_with};
use crate::theme;

const CARD_WIDTH: f32 = 460.;

fn texts(problem: &SetupProblem) -> (String, String) {
    match problem {
        SetupProblem::NotFound => (tr("omp.setup.not_found"), tr("omp.setup.not_found_detail")),
        SetupProblem::NotExecutable(path) => (
            tr("omp.setup.not_executable"),
            tr_with(
                "omp.setup.not_executable_detail",
                &[("path", path.display().to_string().as_str())],
            ),
        ),
        SetupProblem::TooOld { found, need } => (
            tr("omp.setup.too_old"),
            tr_with(
                "omp.setup.too_old_detail",
                &[("found", found.as_str()), ("need", need.as_str())],
            ),
        ),
        SetupProblem::VersionUnreadable => (
            tr("omp.setup.unreadable"),
            tr("omp.setup.unreadable_detail"),
        ),
        SetupProblem::NoProfile => (
            tr("omp.setup.no_profile"),
            tr("omp.setup.no_profile_detail"),
        ),
    }
}

impl OmpPanel {
    pub(super) fn setup_card(&self, problem: &SetupProblem, panel: &Entity<OmpPanel>) -> Div {
        let (title, detail) = texts(problem);
        let checker = panel.clone();
        v_flex()
            .flex_1()
            .min_h_0()
            .items_center()
            .justify_center()
            .px(px(24.))
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(CARD_WIDTH))
                    .p(px(20.))
                    .gap(px(12.))
                    .rounded(px(10.))
                    .bg(theme::surface_raised())
                    .child(
                        div()
                            .text_size(px(15.))
                            .font_weight(FontWeight::BOLD)
                            .child(title),
                    )
                    .child(div().text_size(px(13.)).child(detail))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::text_muted())
                            .child(tr_with(
                                "omp.setup.install",
                                &[("version", ::omp::MIN_OMP_VERSION)],
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::text_faint())
                            .child(tr("omp.setup.path")),
                    )
                    .child(
                        div()
                            .w_full()
                            .px(px(10.))
                            .py(px(6.))
                            .rounded(px(8.))
                            .bg(theme::surface())
                            .child(
                                Input::new(&self.path_input)
                                    .appearance(false)
                                    .bordered(false),
                            ),
                    )
                    .child(
                        div().child(
                            Button::new("omp-setup-check")
                                .primary()
                                .label(tr("omp.setup.check"))
                                .on_click(move |_, _, cx| {
                                    checker.update(cx, |this, cx| {
                                        let path = this.path_input.read(cx).value().to_string();
                                        this.workspace.update(cx, |workspace, cx| {
                                            workspace.set_binary_path(&path, cx)
                                        })
                                    })
                                }),
                        ),
                    ),
            )
    }
}
