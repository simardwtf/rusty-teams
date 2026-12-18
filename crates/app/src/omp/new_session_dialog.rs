//! New session: a working folder (required, there is no default; recent
//! folders and Browse help pick it) and a model from omp's picker
//! (`get_model_picker`). The same dialog asks for a model when a saved
//! session's model is gone (`HostError::ModelRestore`).

use std::path::{Path, PathBuf};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::*;

use super::workspace::{ModelRow, Models, OmpWorkspace};
use crate::i18n::{tr, tr_with};
use crate::theme::{self, ElevatedSurface as _};
use crate::views::widgets::icon;

const CARD_WIDTH: f32 = 480.;
const CARD_PADDING: f32 = 16.;
const CARD_MARGIN: f32 = 24.;
const LABEL_WIDTH: f32 = 72.;
const FIELD_HEIGHT: f32 = 32.;
const BACKDROP_OPACITY: f32 = 0.45;
const MENU_WIDTH: f32 = 380.;
const MENU_HEIGHT: f32 = 320.;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialogPurpose {
    New,
    /// Open `session_id` again on another model: `saved` is gone.
    Restore {
        session_id: String,
        saved: String,
    },
}

pub enum NewSessionDialogEvent {
    Close,
    /// Close, and show the providers page: omp has no model to start a
    /// session on.
    Providers,
    /// Close, and show omp's settings: `enabledModels` matches no model.
    Settings,
}

pub struct NewSessionDialog {
    workspace: Entity<OmpWorkspace>,
    purpose: DialogPurpose,
    folder_input: Entity<InputState>,
    /// `None`: the profile's default model.
    model: Option<ModelRow>,
    error: Option<String>,
    starting: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<NewSessionDialogEvent> for NewSessionDialog {}

/// The folder typed in: `~` is the home folder; anything else must be a full
/// path, since omp starts in it.
pub fn folder_from_input(text: &str, home: Option<&Path>) -> Result<PathBuf, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err(tr("omp.dialog.folder_required"));
    }
    let path = match (text.strip_prefix('~'), home) {
        (Some(""), Some(home)) => home.to_path_buf(),
        (Some(rest), Some(home)) if rest.starts_with('/') || rest.starts_with('\\') => {
            home.join(&rest[1..])
        }
        _ => PathBuf::from(text),
    };
    if !path.is_absolute() {
        return Err(tr("omp.dialog.folder_absolute"));
    }
    Ok(path)
}

fn home_dir() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|dirs| dirs.home_dir().to_path_buf())
}

fn model_label(model: Option<&ModelRow>) -> String {
    match model {
        Some(model) => format!("{} · {}", model.name, model.provider),
        None => tr("omp.dialog.default_model"),
    }
}

impl NewSessionDialog {
    pub fn new(
        workspace: Entity<OmpWorkspace>,
        purpose: DialogPurpose,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let folder_input = cx
            .new(|cx| InputState::new(window, cx).placeholder(tr("omp.dialog.folder_placeholder")));
        if purpose == DialogPurpose::New {
            folder_input.update(cx, |input, cx| input.focus(window, cx));
        }
        let subscriptions = vec![
            cx.observe(&workspace, |_, _, cx| cx.notify()),
            cx.subscribe(
                &folder_input,
                |this, _, event: &InputEvent, cx| match event {
                    InputEvent::PressEnter { .. } => this.start(cx),
                    InputEvent::Change if this.error.is_some() => {
                        this.error = None;
                        cx.notify();
                    }
                    _ => {}
                },
            ),
        ];
        workspace.update(cx, |workspace, cx| workspace.load_models(cx));
        NewSessionDialog {
            workspace,
            purpose,
            folder_input,
            model: None,
            error: None,
            starting: false,
            _subscriptions: subscriptions,
        }
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        cx.emit(NewSessionDialogEvent::Close);
    }

    fn choose_model(&mut self, model: Option<ModelRow>, cx: &mut Context<Self>) {
        self.model = model;
        self.error = None;
        cx.notify();
    }

    fn set_folder(&mut self, folder: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let text = folder.display().to_string();
        self.folder_input
            .update(cx, |input, cx| input.set_value(text, window, cx));
        self.error = None;
        cx.notify();
    }

    fn browse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: None,
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            this.update_in(cx, |this, window, cx| this.set_folder(&path, window, cx))
                .ok();
        })
        .detach();
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        if self.starting {
            return;
        }
        match self.purpose.clone() {
            DialogPurpose::New => {
                let text = self.folder_input.read(cx).value().to_string();
                let folder = match folder_from_input(&text, home_dir().as_deref()) {
                    Ok(folder) => folder,
                    Err(error) => {
                        self.error = Some(error);
                        cx.notify();
                        return;
                    }
                };
                self.starting = true;
                self.error = None;
                let model = self.model.clone();
                let started = self.workspace.update(cx, |workspace, cx| {
                    workspace.start_session(folder, model, cx)
                });
                cx.spawn(async move |this, cx| {
                    let started = started.await;
                    this.update(cx, |this, cx| match started {
                        Ok(()) => this.close(cx),
                        Err(error) => {
                            this.starting = false;
                            this.error = Some(error);
                            cx.notify();
                        }
                    })
                    .ok();
                })
                .detach();
                cx.notify();
            }
            DialogPurpose::Restore { session_id, .. } => {
                let Some(model) = self.model.clone() else {
                    self.error = Some(tr("omp.dialog.model_required"));
                    cx.notify();
                    return;
                };
                self.workspace.update(cx, |workspace, cx| {
                    workspace.resume_with_model(&session_id, model, cx)
                });
                self.close(cx);
            }
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key == "escape" {
            self.close(cx);
            cx.stop_propagation();
        }
    }

    fn field(label: String, control: impl IntoElement) -> Div {
        h_flex()
            .w_full()
            .items_center()
            .gap(px(12.))
            .child(
                div()
                    .w(px(LABEL_WIDTH))
                    .flex_none()
                    .text_size(px(11.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::text_faint())
                    .child(label),
            )
            .child(div().flex_1().min_w_0().child(control))
    }

    fn folder_field(&self, cx: &mut Context<Self>) -> Div {
        let recent = self.workspace.read(cx).recent_folders();
        let dialog = cx.entity();
        let menu_button = Button::new("omp-dialog-recent")
            .ghost()
            .small()
            .icon(IconName::ChevronDown)
            .tooltip(tr("omp.dialog.recent"))
            .dropdown_menu(move |menu, _, _| {
                let mut menu = menu
                    .min_w(px(MENU_WIDTH))
                    .max_w(px(MENU_WIDTH))
                    .max_h(px(MENU_HEIGHT))
                    .scrollable(true);
                if !recent.is_empty() {
                    menu = menu.item(PopupMenuItem::label(tr("omp.dialog.recent")));
                }
                for folder in &recent {
                    let chooser = dialog.clone();
                    let chosen = folder.clone();
                    menu = menu.item(PopupMenuItem::new(folder.display().to_string()).on_click(
                        move |_, window, cx| {
                            chooser.update(cx, |this, cx| this.set_folder(&chosen, window, cx))
                        },
                    ));
                }
                if !recent.is_empty() {
                    menu = menu.item(PopupMenuItem::separator());
                }
                let browser = dialog.clone();
                menu.item(PopupMenuItem::new(tr("omp.dialog.browse")).on_click(
                    move |_, window, cx| browser.update(cx, |this, cx| this.browse(window, cx)),
                ))
            });
        Self::field(
            tr("omp.dialog.folder"),
            h_flex()
                .w_full()
                .h(px(FIELD_HEIGHT))
                .pl(px(10.))
                .pr(px(2.))
                .gap(px(4.))
                .items_center()
                .rounded(px(8.))
                .bg(theme::surface_raised())
                .child(
                    div().flex_1().min_w_0().child(
                        Input::new(&self.folder_input)
                            .appearance(false)
                            .bordered(false),
                    ),
                )
                .child(menu_button),
        )
    }

    fn model_field(&self, cx: &mut Context<Self>) -> Div {
        let models = self.workspace.read(cx).models.clone();
        let restore = matches!(self.purpose, DialogPurpose::Restore { .. });
        let rows = match &models {
            Models::Ready(rows) => rows.clone(),
            _ => Vec::new(),
        };
        let note = match &models {
            Models::Loading | Models::Unknown => Some(tr("omp.dialog.models_loading")),
            Models::Failed(error) => Some(tr_with("omp.dialog.models_failed", &[("error", error)])),
            Models::NoModel(cause) => Some(super::workspace::no_model_text(*cause)),
            Models::Ready(rows) if rows.is_empty() => Some(tr("omp.dialog.models_none")),
            Models::Ready(_) => None,
        };
        let no_model = match &models {
            Models::NoModel(cause) => Some(*cause),
            _ => None,
        };
        let dialog = cx.entity();
        let selected = self.model.clone();
        let value = match (&selected, restore) {
            (None, true) => tr("omp.dialog.pick_model"),
            (model, _) => model_label(model.as_ref()),
        };
        let select = Button::new("omp-dialog-model")
            .ghost()
            .w_full()
            .h(px(FIELD_HEIGHT))
            .px(px(10.))
            .rounded(px(8.))
            .bg(theme::surface_raised())
            .child(
                h_flex()
                    .w_full()
                    .gap(px(8.))
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(13.))
                            .child(value),
                    )
                    .child(icon(IconName::ChevronDown, 14., theme::text_muted())),
            )
            .dropdown_menu(move |menu, _, _| {
                let mut menu = menu
                    .min_w(px(MENU_WIDTH))
                    .max_w(px(MENU_WIDTH))
                    .max_h(px(MENU_HEIGHT))
                    .scrollable(true);
                if !restore {
                    let chooser = dialog.clone();
                    menu = menu.item(
                        PopupMenuItem::new(tr("omp.dialog.default_model"))
                            .checked(selected.is_none())
                            .on_click(move |_, _, cx| {
                                chooser.update(cx, |this, cx| this.choose_model(None, cx))
                            }),
                    );
                }
                for row in &rows {
                    let chooser = dialog.clone();
                    let chosen = row.clone();
                    let label = if row.current {
                        tr_with(
                            "omp.dialog.current_model",
                            &[("model", &model_label(Some(row)))],
                        )
                    } else {
                        model_label(Some(row))
                    };
                    menu = menu.item(
                        PopupMenuItem::new(label)
                            .checked(selected.as_ref() == Some(row))
                            .on_click(move |_, _, cx| {
                                let chosen = chosen.clone();
                                chooser.update(cx, |this, cx| this.choose_model(Some(chosen), cx))
                            }),
                    );
                }
                menu
            });
        v_flex()
            .w_full()
            .gap(px(4.))
            .child(Self::field(tr("omp.dialog.model"), select))
            .children(note.map(|note| {
                div()
                    .pl(px(LABEL_WIDTH + 12.))
                    .text_size(px(11.))
                    .text_color(theme::text_muted())
                    .child(note)
            }))
            .children(no_model.map(|cause| {
                let enabled = cause == ::omp::NoModelCause::EnabledModels;
                div().pl(px(LABEL_WIDTH + 12.)).child(
                    Button::new("omp-dialog-providers")
                        .small()
                        .outline()
                        .label(tr(if enabled {
                            "common.settings"
                        } else {
                            "omp.providers.button"
                        }))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(if enabled {
                                NewSessionDialogEvent::Settings
                            } else {
                                NewSessionDialogEvent::Providers
                            })
                        })),
                )
            }))
    }
}

impl Render for NewSessionDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let restore = match &self.purpose {
            DialogPurpose::Restore { saved, .. } => Some(saved.clone()),
            DialogPurpose::New => None,
        };
        let title = if restore.is_some() {
            tr("omp.dialog.restore_title")
        } else {
            tr("omp.dialog.new_title")
        };
        let start_label = if restore.is_some() {
            tr("common.open")
        } else if self.starting {
            tr("omp.dialog.starting")
        } else {
            tr("omp.dialog.start")
        };
        let folder = restore.is_none().then(|| self.folder_field(cx));
        let model = self.model_field(cx);
        div()
            .id("omp-dialog-layer")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .id("omp-dialog-backdrop")
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .bg(black().opacity(BACKDROP_OPACITY))
                    .occlude()
                    .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
            )
            .child(
                v_flex()
                    .id("omp-dialog-card")
                    .w(px(CARD_WIDTH))
                    .max_w(relative(1.))
                    .max_h(relative(1.))
                    .m(px(CARD_MARGIN))
                    .p(px(CARD_PADDING))
                    .gap(px(12.))
                    .rounded(px(10.))
                    .dialog_surface()
                    .text_color(theme::text())
                    .occlude()
                    .capture_key_down(cx.listener(Self::on_key_down))
                    .child(
                        div()
                            .text_size(px(15.))
                            .font_weight(FontWeight::BOLD)
                            .child(title),
                    )
                    .children(restore.map(|saved| {
                        div()
                            .text_size(px(13.))
                            .text_color(theme::text_soft())
                            .child(tr_with("omp.dialog.model_gone", &[("model", &saved)]))
                    }))
                    .children(folder)
                    .child(model)
                    .children(self.error.clone().map(|error| {
                        div()
                            .text_size(px(12.))
                            .text_color(theme::red_soft())
                            .child(error)
                    }))
                    .child(
                        h_flex()
                            .w_full()
                            .gap(px(8.))
                            .justify_end()
                            .child(
                                Button::new("omp-dialog-cancel")
                                    .label(tr("common.cancel"))
                                    .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
                            )
                            .child(
                                Button::new("omp-dialog-start")
                                    .primary()
                                    .label(start_label)
                                    .disabled(self.starting)
                                    .on_click(cx.listener(|this, _, _, cx| this.start(cx))),
                            ),
                    ),
            )
    }
}

// Windows paths need a drive to be absolute.
#[cfg(all(test, unix))]
mod tests {
    use std::path::{Path, PathBuf};

    use super::folder_from_input;

    #[test]
    fn a_folder_is_required_and_must_be_a_full_path() {
        let home = Path::new("/home/demo");
        assert!(folder_from_input("   ", Some(home)).is_err());
        assert!(folder_from_input("src/app", Some(home)).is_err());
        assert_eq!(
            folder_from_input(" /work/app ", Some(home)),
            Ok(PathBuf::from("/work/app"))
        );
        assert_eq!(
            folder_from_input("~/src", Some(home)),
            Ok(PathBuf::from("/home/demo/src"))
        );
        assert_eq!(folder_from_input("~", Some(home)), Ok(home.to_path_buf()));
        assert!(
            folder_from_input("~/src", None).is_err(),
            "no home folder: ~ stays a relative path"
        );
    }
}
