//! omp's providers and models: who omp can sign in to (keys through a masked
//! field, the rest through the browser), the local engines it discovers with
//! a switch each, a form for a custom provider (`models.yml`), and the model
//! picker with the model roles.
//!
//! A key typed here goes into a [`SecretString`] and to `omp login` on stdin;
//! the field is emptied the moment it is submitted, and nothing keeps or logs
//! the text. Settings are written through `omp config` only
//! ([`::omp::ConfigStore`]); `models.yml` is merged, never rewritten.
//!
//! While the profile has no model omp cannot be asked for anything
//! ([`AskError::NoModel`]): the providers then come from the recorded table
//! ([`providers_without_answer`]), without a word on who is signed in, and
//! both ways of signing in still work (`omp login` needs no model). The page
//! says why omp cannot be asked, and reads omp's own list again after a
//! sign-in.

use std::rc::Rc;
use std::sync::Arc;

use ::omp::login::{self, LoginError, LogoutAccount, ProviderInfo, SecretString};
use ::omp::{ConfigStore, CustomProvider, ModelRow, ProfileDir, models};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use state::omp::{
    ConfigWrite, DISABLED_KEY, ListState, ProviderRow, ProvidersModel, ROLES_KEY, RoleAssignments,
    providers_without_answer,
};
use state::omp_provider_keys::{self, KeyringUnavailable};

use super::model_picker::{OmpModelPicker, PickerEvent};
use super::setting_widgets::{self as widgets, Act};
use super::workspace::{AskError, Backend, OmpWorkspace, Status};
use super::{PROVIDERS_BACK_TAG, PROVIDERS_CONTENT_TAG, PROVIDERS_TAG};
use crate::i18n::{tr, tr_with};
use crate::runtime;
use crate::theme;
use app_ui_kit::settings_controls::text_field;

const HEADER_HEIGHT: f32 = 52.;
/// Models asked of omp's picker: every model it lists.
const PICKER_LIMIT: usize = 2000;

pub enum OmpProvidersEvent {
    Close,
}

enum Load {
    Loading,
    Ready,
    Failed(String),
}

/// The sign-in card that is open, if any.
enum Flow {
    None,
    /// Waiting for a key in the masked field.
    Key {
        provider: ProviderRow,
        error: Option<String>,
    },
    /// The browser sign-in runs; `url` is the page to sign in on (opened by
    /// the app, or by omp itself while the profile has no model).
    Browser {
        provider: ProviderRow,
        url: Option<String>,
        error: Option<String>,
    },
    /// Which stored credential to remove.
    Accounts {
        provider: ProviderRow,
        accounts: Vec<LogoutAccount>,
    },
}

/// What the page says about the last thing it did.
enum Notice {
    Done(String),
    Failed(String),
}

struct Form {
    name: Entity<InputState>,
    base_url: Entity<InputState>,
    models: Entity<InputState>,
    key_env: Entity<InputState>,
    key: Entity<InputState>,
    api: &'static str,
    notice: Option<Notice>,
}

pub struct OmpProvidersPage {
    workspace: Entity<OmpWorkspace>,
    load: Load,
    loading: bool,
    infos: Vec<ProviderInfo>,
    /// Where the providers came from: omp, or the recorded table while omp
    /// has no model and cannot be asked.
    list_state: ListState,
    /// Why the profile's settings could not be read; see
    /// [`ProvidersModel::with_unread_settings`].
    settings_error: Option<String>,
    model: ProvidersModel,
    roles: RoleAssignments,
    picker: Entity<OmpModelPicker>,
    flow: Flow,
    /// The browser sign-in's task; dropping it stops omp's login child.
    browser_login: Option<tokio::task::AbortHandle>,
    busy: bool,
    key_input: Entity<InputState>,
    form: Form,
    notice: Option<Notice>,
    scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<OmpProvidersEvent> for OmpProvidersPage {}

fn demo_infos() -> Vec<ProviderInfo> {
    [
        ("anthropic", "Anthropic", true),
        ("openai", "OpenAI", false),
        ("deepseek", "DeepSeek", false),
        ("ollama", "Ollama", false),
    ]
    .into_iter()
    .map(|(id, name, authenticated)| ProviderInfo {
        id: id.to_owned(),
        name: name.to_owned(),
        available: true,
        authenticated,
    })
    .collect()
}

impl OmpProvidersPage {
    pub fn new(
        workspace: Entity<OmpWorkspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let picker = cx.new(|cx| OmpModelPicker::new(window, cx));
        let key_input = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(tr("omp.providers.key_placeholder"))
        });
        let line = |window: &mut Window, cx: &mut Context<Self>, key: &str| {
            cx.new(|cx| InputState::new(window, cx).placeholder(tr(key)))
        };
        let form = Form {
            name: line(window, cx, "omp.providers.custom_name_placeholder"),
            base_url: line(window, cx, "omp.providers.custom_url_placeholder"),
            models: line(window, cx, "omp.providers.custom_models_placeholder"),
            key_env: line(window, cx, "omp.providers.custom_key_env_placeholder"),
            key: cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .placeholder(tr("omp.providers.key_placeholder"))
            }),
            api: models::API_TYPES[0],
            notice: None,
        };
        let subscriptions = vec![
            cx.observe(&workspace, |this, _, cx| {
                this.load_when_ready(cx);
                cx.notify();
            }),
            cx.subscribe(&picker, |this, _, event: &PickerEvent, cx| match event {
                PickerEvent::Assign {
                    role,
                    row,
                    thinking,
                } => this.assign_role(role, row, thinking.as_deref(), cx),
            }),
            cx.subscribe_in(
                &key_input,
                window,
                |this, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.submit_key(window, cx);
                    }
                },
            ),
        ];
        let mut page = Self {
            workspace,
            load: Load::Loading,
            loading: false,
            infos: Vec::new(),
            list_state: ListState::Listed,
            settings_error: None,
            model: ProvidersModel::default(),
            roles: RoleAssignments::default(),
            picker,
            flow: Flow::None,
            browser_login: None,
            busy: false,
            key_input,
            form,
            notice: None,
            scroll: ScrollHandle::new(),
            _subscriptions: subscriptions,
        };
        page.load_when_ready(cx);
        page
    }

    fn demo(&self, cx: &App) -> bool {
        self.workspace.read(cx).is_demo()
    }

    fn store(&self, cx: &App) -> Option<Arc<ConfigStore>> {
        self.workspace.read(cx).config_store()
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_flow(window, cx);
        cx.emit(OmpProvidersEvent::Close);
    }

    fn act(
        &self,
        cx: &Context<Self>,
        run: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> Act {
        let page = cx.entity();
        Rc::new(move |window, cx| page.update(cx, |this, cx| run(this, window, cx)))
    }

    /// `settings`: the profile's `disabledProviders` and `modelRoles`, or
    /// why they could not be read. The page loads either way.
    fn adopt(
        &mut self,
        infos: Vec<ProviderInfo>,
        rows: Vec<ModelRow>,
        settings: Result<(Vec<serde_json::Value>, RoleAssignments), String>,
        cx: &mut Context<Self>,
    ) {
        let offering: Vec<String> = rows.iter().map(|row| row.provider.clone()).collect();
        let (disabled, roles, error) = match settings {
            Ok((disabled, roles)) => (disabled, roles, None),
            Err(error) => (Vec::new(), RoleAssignments::default(), Some(error)),
        };
        let model = ProvidersModel::build(&infos, &disabled, &offering).with_state(self.list_state);
        self.model = if error.is_some() {
            model.with_unread_settings()
        } else {
            model
        };
        self.settings_error = error;
        self.infos = infos;
        self.roles = roles.clone();
        self.picker
            .update(cx, |picker, cx| picker.set_rows(rows, roles, cx));
        self.load = Load::Ready;
        cx.notify();
    }

    /// Reads the providers, models and the two settings once omp is found.
    fn load_when_ready(&mut self, cx: &mut Context<Self>) {
        if self.loading || !matches!(self.load, Load::Loading) {
            return;
        }
        if self.demo(cx) {
            let rows = super::demo::models();
            let roles = RoleAssignments::from_value(Some(&serde_json::json!({
                "default": "anthropic/claude-sonnet-4-5"
            })));
            self.adopt(
                demo_infos(),
                rows,
                Ok((vec![serde_json::json!("ollama")], roles)),
                cx,
            );
            return;
        }
        let (backend, store) = {
            let workspace = self.workspace.read(cx);
            (workspace.backend(), workspace.config_store())
        };
        match (backend, store) {
            (Some(backend), Some(store)) => self.reload(backend, store, cx),
            _ => {
                let workspace = self.workspace.clone();
                cx.defer(move |cx| {
                    workspace.update(cx, |workspace, cx| workspace.ensure_started(cx))
                });
            }
        }
    }

    fn reload(&mut self, backend: Backend, store: Arc<ConfigStore>, cx: &mut Context<Self>) {
        self.loading = true;
        cx.notify();
        let listed = runtime::spawn(async move {
            let asked = backend
                .with_client(|client| async move {
                    let infos = login::providers(&client).await?;
                    let rows = models::model_picker(&client, "", PICKER_LIMIT).await?;
                    Ok((infos, rows))
                })
                .await;
            // omp answers nothing while it has no model: the providers it
            // can sign in to are the recorded ones, and it offers no model.
            let (infos, rows, state) = match asked {
                Ok((infos, rows)) => (infos, rows, ListState::Listed),
                Err(AskError::NoModel(cause)) => {
                    let (infos, state) = providers_without_answer(cause);
                    (infos, Vec::new(), state)
                }
                Err(AskError::Failed(error)) => return Err(error),
            };
            // The profile layer only. The effective value drops path-scoped
            // entries and can copy another layer into the profile on write.
            // A failed read does not take the page down: see `adopt`.
            let settings = store
                .list_global()
                .await
                .map(|global| {
                    let value = |key| {
                        global
                            .iter()
                            .find(|entry| entry.key == key)
                            .and_then(|entry| entry.value.clone())
                    };
                    let disabled = value(DISABLED_KEY)
                        .and_then(|value| value.as_array().cloned())
                        .unwrap_or_default();
                    let roles = RoleAssignments::from_value(value(ROLES_KEY).as_ref());
                    (disabled, roles)
                })
                .map_err(|error| error.to_string());
            Ok::<_, String>((infos, rows, settings, state))
        });
        cx.spawn(async move |this, cx| {
            let listed = listed.await;
            this.update(cx, |this, cx| {
                this.loading = false;
                match listed {
                    Ok(Ok((infos, rows, settings, state))) => {
                        this.list_state = state;
                        this.workspace.update(cx, |workspace, cx| {
                            workspace.set_no_model(state.cause(), cx)
                        });
                        this.adopt(infos, rows, settings, cx)
                    }
                    Ok(Err(error)) => {
                        this.load = Load::Failed(error);
                        cx.notify();
                    }
                    Err(_) => {
                        this.load = Load::Failed(tr("omp.error.not_ready"));
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    /// Reads everything again, keeping what is on screen meanwhile.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.demo(cx) || self.loading {
            return;
        }
        let (backend, store) = {
            let workspace = self.workspace.read(cx);
            (workspace.backend(), workspace.config_store())
        };
        if let (Some(backend), Some(store)) = (backend, store) {
            self.reload(backend, store, cx);
        }
    }

    fn say(&mut self, notice: Notice, cx: &mut Context<Self>) {
        self.notice = Some(notice);
        cx.notify();
    }

    // ---- settings ----

    /// Writes one setting through `omp config set`.
    fn write_setting(&mut self, write: ConfigWrite, cx: &mut Context<Self>) {
        if self.demo(cx) {
            self.say(Notice::Done(tr("omp.providers.saved")), cx);
            return;
        }
        let Some(store) = self.store(cx) else {
            self.say(Notice::Failed(tr("omp.error.not_ready")), cx);
            return;
        };
        let done = runtime::spawn(async move { store.set(write.key, &write.value).await });
        cx.spawn(async move |this, cx| {
            let result = done.await;
            this.update(cx, |this, cx| match result {
                Ok(Ok(_)) => this.say(Notice::Done(tr("omp.providers.saved")), cx),
                Ok(Err(error)) => {
                    this.say(Notice::Failed(error.to_string()), cx);
                    this.refresh(cx);
                }
                Err(_) => this.say(Notice::Failed(tr("omp.error.not_ready")), cx),
            })
            .ok();
        })
        .detach();
    }

    fn toggle_engine(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(write) = self.model.toggle_disabled(id) {
            self.write_setting(write, cx);
            cx.notify();
        }
    }

    fn assign_role(
        &mut self,
        role: &str,
        row: &ModelRow,
        thinking: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        if let Some(error) = &self.settings_error {
            // The other roles are unknown: writing one would drop them.
            let notice = Notice::Failed(tr_with("omp.settings.failed", &[("error", error)]));
            self.say(notice, cx);
            return;
        }
        if let Some(write) = self.roles.assign(role, row, thinking) {
            let roles = self.roles.clone();
            self.picker
                .update(cx, |picker, cx| picker.set_roles(roles, cx));
            self.write_setting(write, cx);
        }
    }

    // ---- sign in and out ----

    fn cancel_flow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(task) = self.browser_login.take() {
            task.abort();
        }
        self.busy = false;
        self.flow = Flow::None;
        self.key_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        cx.notify();
    }

    fn start_login(&mut self, row: &ProviderRow, window: &mut Window, cx: &mut Context<Self>) {
        self.notice = None;
        if row.key_login {
            self.key_input
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.key_input
                .update(cx, |input, cx| input.focus(window, cx));
            self.flow = Flow::Key {
                provider: row.clone(),
                error: None,
            };
            cx.notify();
        } else if self.demo(cx) {
            self.say(Notice::Failed(tr("omp.providers.demo_login")), cx);
        } else {
            self.start_browser_login(row.clone(), cx);
        }
    }

    /// The key typed: it moves into a [`SecretString`] and the field empties
    /// at once, before anything runs.
    fn submit_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Flow::Key { provider, .. } = &self.flow else {
            return;
        };
        if self.busy {
            return;
        }
        let provider = provider.clone();
        if self.demo(cx) {
            self.key_input
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.say(Notice::Failed(tr("omp.providers.demo_login")), cx);
            return;
        }
        let Some(backend) = self.workspace.read(cx).backend() else {
            self.flow = Flow::Key {
                provider,
                error: Some(tr("omp.error.not_ready")),
            };
            cx.notify();
            return;
        };
        let text = self.key_input.read(cx).value().to_string();
        let key = SecretString::new(text);
        self.key_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.busy = true;
        cx.notify();
        let id = provider.id.clone();
        let done = runtime::spawn(async move {
            login::login_with_key(&backend.binary, &backend.profile, &id, key).await
        });
        cx.spawn(async move |this, cx| {
            let result = done.await;
            this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(Ok(())) => {
                        this.flow = Flow::None;
                        this.say(
                            Notice::Done(tr_with(
                                "omp.providers.signed_in_as",
                                &[("provider", provider.name.as_str())],
                            )),
                            cx,
                        );
                        this.refresh(cx);
                    }
                    Ok(Err(error)) => {
                        this.flow = Flow::Key {
                            provider,
                            error: Some(login_error(&error)),
                        };
                        cx.notify();
                    }
                    Err(_) => {
                        this.flow = Flow::Key {
                            provider,
                            error: Some(tr("omp.error.not_ready")),
                        };
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    /// Signs in through the browser ([`login::login_browser`]): the pages
    /// omp names (http and https only) open in the app's preferred external
    /// browser. While the profile has no model the sign-in runs as `omp
    /// login`, which opens the page in the system's browser itself: the
    /// page is then shown, not opened again.
    fn start_browser_login(&mut self, provider: ProviderRow, cx: &mut Context<Self>) {
        let Some(backend) = self.workspace.read(cx).backend() else {
            self.say(Notice::Failed(tr("omp.error.not_ready")), cx);
            return;
        };
        self.flow = Flow::Browser {
            provider: provider.clone(),
            url: None,
            error: None,
        };
        self.busy = true;
        let (urls, mut pages) = tokio::sync::mpsc::unbounded_channel::<(String, bool)>();
        let id = provider.id.clone();
        let (done, abort) = runtime::spawn_abortable(async move {
            login::login_browser(
                &backend.binary,
                &backend.profile,
                &id,
                move |page: login::SignInPage<'_>| {
                    let _ = urls.send((page.url.to_owned(), page.opened));
                },
            )
            .await
        });
        self.browser_login = Some(abort);
        cx.spawn(async move |this, cx| {
            while let Some((url, opened)) = pages.recv().await {
                if this
                    .update(cx, |this, cx| this.open_login_url(url, opened, cx))
                    .is_err()
                {
                    return;
                }
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            let result = done.await;
            this.update(cx, |this, cx| {
                this.busy = false;
                this.browser_login = None;
                match result {
                    Ok(Ok(())) => {
                        this.flow = Flow::None;
                        this.say(
                            Notice::Done(tr_with(
                                "omp.providers.signed_in_as",
                                &[("provider", provider.name.as_str())],
                            )),
                            cx,
                        );
                        this.refresh(cx);
                    }
                    Ok(Err(error)) => {
                        let url = match &this.flow {
                            Flow::Browser { url, .. } => url.clone(),
                            _ => None,
                        };
                        this.flow = Flow::Browser {
                            provider,
                            url,
                            error: Some(login_error(&error)),
                        };
                        cx.notify();
                    }
                    // Cancelled: the card is already gone.
                    Err(_) => {}
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Shows the sign-in page, and opens it unless omp did (`opened`).
    fn open_login_url(&mut self, url: String, opened: bool, cx: &mut Context<Self>) {
        if !opened {
            let store = self.workspace.read(cx).store(cx);
            crate::external_browser::open_url(cx, &store, &url);
        }
        if let Flow::Browser { url: shown, .. } = &mut self.flow {
            *shown = Some(url);
        }
        cx.notify();
    }

    fn start_logout(&mut self, row: &ProviderRow, cx: &mut Context<Self>) {
        self.notice = None;
        if self.demo(cx) {
            self.say(Notice::Failed(tr("omp.providers.demo_login")), cx);
            return;
        }
        let Some(backend) = self.workspace.read(cx).backend() else {
            self.say(Notice::Failed(tr("omp.error.not_ready")), cx);
            return;
        };
        let id = row.id.clone();
        let listed = runtime::spawn(async move {
            backend
                .with_client(|client| async move { login::logout_accounts(&client, &id).await })
                .await
        });
        let row = row.clone();
        cx.spawn(async move |this, cx| {
            let listed = listed.await;
            this.update(cx, |this, cx| match listed {
                Ok(Ok(mut accounts)) if accounts.len() == 1 => {
                    let account = accounts.remove(0);
                    this.remove_account(row, account.credential_id, cx);
                }
                Ok(Ok(accounts)) if !accounts.is_empty() => {
                    this.flow = Flow::Accounts {
                        provider: row,
                        accounts,
                    };
                    cx.notify();
                }
                Ok(Ok(_)) => this.say(Notice::Failed(tr("omp.providers.no_accounts")), cx),
                Ok(Err(error)) => this.say(Notice::Failed(error.to_string()), cx),
                Err(_) => this.say(Notice::Failed(tr("omp.error.not_ready")), cx),
            })
            .ok();
        })
        .detach();
    }

    fn remove_account(&mut self, row: ProviderRow, credential_id: i64, cx: &mut Context<Self>) {
        let Some(backend) = self.workspace.read(cx).backend() else {
            return;
        };
        self.flow = Flow::None;
        let id = row.id.clone();
        let done = runtime::spawn(async move {
            backend
                .with_client(
                    |client| async move { login::logout(&client, &id, credential_id).await },
                )
                .await
        });
        cx.spawn(async move |this, cx| {
            let done = done.await;
            this.update(cx, |this, cx| match done {
                Ok(Ok(())) => {
                    this.say(
                        Notice::Done(tr_with(
                            "omp.providers.signed_out",
                            &[("provider", row.name.as_str())],
                        )),
                        cx,
                    );
                    this.refresh(cx);
                }
                Ok(Err(error)) => this.say(Notice::Failed(error.to_string()), cx),
                Err(_) => this.say(Notice::Failed(tr("omp.error.not_ready")), cx),
            })
            .ok();
        })
        .detach();
    }

    // ---- custom provider ----

    fn say_custom(&mut self, notice: Notice, cx: &mut Context<Self>) {
        self.form.notice = Some(notice);
        cx.notify();
    }

    fn save_custom(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || self.loading {
            return;
        }
        let text = |input: &Entity<InputState>| input.read(cx).value().trim().to_owned();
        let mut provider = CustomProvider {
            name: text(&self.form.name),
            base_url: text(&self.form.base_url),
            api: self.form.api.to_owned(),
            models: text(&self.form.models)
                .split([',', '\n'])
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .map(str::to_owned)
                .collect(),
            key_env: Some(text(&self.form.key_env)).filter(|env| !env.is_empty()),
        };
        if self.demo(cx) {
            self.form
                .key
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.say_custom(Notice::Done(tr("omp.providers.custom_saved")), cx);
            return;
        }
        let Some(profile) = self.profile(cx) else {
            self.say_custom(Notice::Failed(tr("omp.error.not_ready")), cx);
            return;
        };
        let raw_key = self.form.key.read(cx).value();
        let key = (!raw_key.is_empty()).then(|| SecretString::new(raw_key.to_string()));
        if key.is_some() && provider.key_env.is_none() {
            let name = format!("RUSTY_TEAMS_OMP_KEY_{}", uuid::Uuid::new_v4().simple())
                .to_ascii_uppercase();
            self.form
                .key_env
                .update(cx, |input, cx| input.set_value(name.clone(), window, cx));
            provider.key_env = Some(name);
        }
        self.form.notice = None;
        self.busy = true;
        cx.notify();
        let done = runtime::spawn(async move {
            tokio::task::spawn_blocking(move || omp_provider_keys::save(&profile, &provider, key))
                .await
        });
        cx.spawn_in(window, async move |this, cx| {
            let done = done.await.ok().and_then(Result::ok);
            this.update_in(cx, |this, window, cx| this.custom_saved(done, window, cx))
                .ok();
        })
        .detach();
    }

    /// The save ended (`None`: it never ran). The typed key leaves its field
    /// only once it is stored: after a refused name or URL the user corrects
    /// that and saves again.
    fn custom_saved(
        &mut self,
        done: Option<std::io::Result<()>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.busy = false;
        match done {
            Some(Ok(())) => {
                self.form
                    .key
                    .update(cx, |input, cx| input.set_value("", window, cx));
                self.say_custom(Notice::Done(tr("omp.providers.custom_saved")), cx);
                let (backend, store) = {
                    let workspace = self.workspace.read(cx);
                    (workspace.backend(), workspace.config_store())
                };
                if let (Some(backend), Some(store)) = (backend, store) {
                    self.reload(backend.without_live_client(), store, cx);
                }
            }
            Some(Err(error))
                if error
                    .get_ref()
                    .is_some_and(|source| source.is::<KeyringUnavailable>()) =>
            {
                self.say_custom(
                    Notice::Failed(tr("omp.providers.custom_keyring_unavailable")),
                    cx,
                );
            }
            Some(Err(error)) => self.say_custom(Notice::Failed(error.to_string()), cx),
            None => self.say_custom(Notice::Failed(tr("omp.error.not_ready")), cx),
        }
    }

    fn profile(&self, cx: &App) -> Option<ProfileDir> {
        self.workspace.read(cx).backend().map(|b| b.profile)
    }

    // ---- drawing ----

    fn section(title: String) -> Div {
        div()
            .w_full()
            .pt(px(14.))
            .text_size(px(14.))
            .font_weight(FontWeight::BOLD)
            .child(title)
    }

    fn card() -> Div {
        v_flex()
            .w_full()
            .gap(px(8.))
            .p(px(12.))
            .rounded(px(8.))
            .bg(theme::surface_raised())
    }

    fn provider_rows(&self, cx: &Context<Self>) -> Div {
        let mut list = v_flex().w_full().gap(px(6.));
        for row in self.model.providers() {
            let sign_in = {
                let row = row.clone();
                self.act(cx, move |this, window, cx| {
                    this.start_login(&row, window, cx)
                })
            };
            let sign_out = {
                let row = row.clone();
                self.act(cx, move |this, _, cx| this.start_logout(&row, cx))
            };
            let (label, act, id) = if row.authenticated {
                (tr("omp.providers.logout"), sign_out, "logout")
            } else {
                (tr("omp.providers.login"), sign_in, "login")
            };
            let button = Button::new(SharedString::from(format!("omp-provider-{}-{id}", row.id)))
                .small()
                .outline()
                .label(label)
                .disabled(self.busy)
                .on_click(move |_, window, cx| act(window, cx));
            list = list.child(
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
                            .child(row.name.clone()),
                    )
                    // Only omp knows who is signed in: a list it did not
                    // give says nothing about it.
                    .when(self.model.state().shows_sign_in_state(), |line| {
                        line.child(
                            div()
                                .flex_none()
                                .text_size(px(11.))
                                .text_color(if row.authenticated {
                                    theme::accent_text()
                                } else {
                                    theme::text_faint()
                                })
                                .child(tr(if row.authenticated {
                                    "omp.providers.signed_in"
                                } else {
                                    "omp.providers.signed_out_state"
                                })),
                        )
                    })
                    .child(button),
            );
        }
        list
    }

    fn flow_card(&self, cx: &mut Context<Self>) -> Option<Div> {
        let cancel = self.act(cx, |this, window, cx| this.cancel_flow(window, cx));
        let cancel_button = |cancel: Act| {
            Button::new("omp-flow-cancel")
                .small()
                .ghost()
                .label(tr("omp.providers.cancel"))
                .on_click(move |_, window, cx| cancel(window, cx))
        };
        match &self.flow {
            Flow::None => None,
            Flow::Key { provider, error } => {
                let submit = self.act(cx, |this, window, cx| this.submit_key(window, cx));
                Some(
                    Self::card()
                        .child(
                            div()
                                .text_size(px(13.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(tr_with(
                                    "omp.providers.key_title",
                                    &[("provider", provider.name.as_str())],
                                )),
                        )
                        .child(widgets::note(
                            tr("omp.providers.key_warning"),
                            theme::amber(),
                        ))
                        .child(text_field(&self.key_input, false, error.is_some(), cx))
                        .when_some(error.clone(), |card, error| {
                            card.child(widgets::note(error, theme::red_soft()))
                        })
                        .child(
                            h_flex()
                                .gap(px(8.))
                                .child(
                                    Button::new("omp-key-submit")
                                        .small()
                                        .primary()
                                        .label(tr("omp.providers.key_submit"))
                                        .disabled(self.busy)
                                        .on_click(move |_, window, cx| submit(window, cx)),
                                )
                                .child(cancel_button(cancel)),
                        ),
                )
            }
            Flow::Browser {
                provider,
                url,
                error,
            } => Some(
                Self::card()
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(tr_with(
                                "omp.providers.browser_title",
                                &[("provider", provider.name.as_str())],
                            )),
                    )
                    .child(widgets::note(
                        tr(if url.is_some() {
                            "omp.providers.browser_waiting"
                        } else {
                            "omp.providers.browser_starting"
                        }),
                        theme::text_muted(),
                    ))
                    .when_some(url.clone(), |card, url| card.child(widgets::read_only(url)))
                    .when_some(error.clone(), |card, error| {
                        card.child(widgets::note(error, theme::red_soft()))
                    })
                    .child(cancel_button(cancel)),
            ),
            Flow::Accounts { provider, accounts } => {
                let mut card = Self::card().child(
                    div()
                        .text_size(px(13.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(tr_with(
                            "omp.providers.logout_pick",
                            &[("provider", provider.name.as_str())],
                        )),
                );
                for account in accounts {
                    let row = provider.clone();
                    let id = account.credential_id;
                    let act = self.act(cx, move |this, _, cx| {
                        this.remove_account(row.clone(), id, cx)
                    });
                    let label = if account.detail.is_empty() {
                        account.label.clone()
                    } else {
                        format!("{} · {}", account.label, account.detail)
                    };
                    card = card.child(
                        h_flex()
                            .w_full()
                            .gap(px(8.))
                            .items_center()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(12.))
                                    .child(label),
                            )
                            .child(
                                Button::new(SharedString::from(format!("omp-account-{id}")))
                                    .small()
                                    .outline()
                                    .label(tr("omp.providers.logout"))
                                    .on_click(move |_, window, cx| act(window, cx)),
                            ),
                    );
                }
                Some(card.child(cancel_button(cancel)))
            }
        }
    }

    fn engine_rows(&self, cx: &Context<Self>) -> Div {
        let engines = self.model.engines();
        if engines.is_empty() {
            return v_flex().child(widgets::note(
                tr("omp.providers.engines_none"),
                theme::text_muted(),
            ));
        }
        let writable = self.model.settings_read();
        let mut list = v_flex()
            .w_full()
            .gap(px(6.))
            .children(self.settings_error.as_ref().map(|error| {
                widgets::note(
                    tr_with("omp.settings.failed", &[("error", error)]),
                    theme::red_soft(),
                )
            }));
        for engine in engines {
            let id = engine.id.clone();
            let toggle = self.act(cx, move |this, _, cx| this.toggle_engine(&id, cx));
            list = list.child(
                h_flex()
                    .w_full()
                    .gap(px(8.))
                    .items_center()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(13.))
                                    .child(engine.name.clone()),
                            )
                            .child(widgets::note(
                                tr(match (engine.discovered, engine.disabled) {
                                    (_, true) => "omp.providers.engine_disabled",
                                    (true, false) => "omp.providers.engine_found",
                                    (false, false) => "omp.providers.engine_idle",
                                }),
                                theme::text_faint(),
                            )),
                    )
                    .when(writable, |row| {
                        row.child(widgets::note(
                            tr("omp.providers.engine_use"),
                            theme::text_muted(),
                        ))
                        .child(widgets::switch(
                            &format!("engine-{}", engine.id),
                            !engine.disabled,
                            false,
                            toggle,
                        ))
                    }),
            );
        }
        list
    }

    fn custom_form(&self, cx: &mut Context<Self>) -> Div {
        let field = |label: &str, input: &Entity<InputState>, cx: &App| {
            v_flex()
                .w_full()
                .gap(px(4.))
                .child(widgets::note(label.to_owned(), theme::text_muted()))
                .child(text_field(input, false, false, cx))
        };
        let page = cx.entity();
        let current = self.form.api;
        let api_menu = widgets::enum_menu(
            "custom-api",
            Some(current),
            &models::API_TYPES
                .iter()
                .map(|api| (*api).to_owned())
                .collect::<Vec<_>>(),
            false,
            Rc::new(move |member, _, cx| {
                let member = member.to_owned();
                page.update(cx, |this, cx| {
                    if let Some(api) = models::API_TYPES.iter().find(|api| **api == member) {
                        this.form.api = api;
                    }
                    cx.notify();
                })
            }),
        );
        let save = self.act(cx, |this, window, cx| this.save_custom(window, cx));
        Self::card()
            .child(field(&tr("omp.providers.custom_name"), &self.form.name, cx))
            .child(field(
                &tr("omp.providers.custom_url"),
                &self.form.base_url,
                cx,
            ))
            .child(
                v_flex()
                    .w_full()
                    .gap(px(4.))
                    .child(widgets::note(
                        tr("omp.providers.custom_api"),
                        theme::text_muted(),
                    ))
                    .child(api_menu),
            )
            .child(field(
                &tr("omp.providers.custom_models"),
                &self.form.models,
                cx,
            ))
            .child(field(
                &tr("omp.providers.custom_key_env"),
                &self.form.key_env,
                cx,
            ))
            .child(field(&tr("omp.providers.custom_key"), &self.form.key, cx))
            .child(widgets::note(
                tr("omp.providers.custom_key_hint"),
                theme::text_faint(),
            ))
            .children(self.form.notice.as_ref().map(|notice| match notice {
                Notice::Done(text) => widgets::note(text.clone(), theme::accent_text()),
                Notice::Failed(text) => widgets::note(text.clone(), theme::red_soft()),
            }))
            .child(
                Button::new("omp-custom-save")
                    .small()
                    .primary()
                    .label(tr("omp.providers.custom_save"))
                    .disabled(self.busy || self.loading)
                    .on_click(move |_, window, cx| save(window, cx)),
            )
    }
}

fn login_error(error: &LoginError) -> String {
    tr_with(
        "omp.providers.login_failed",
        &[("error", &error.to_string())],
    )
}

impl Render for OmpProvidersPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let back = cx.entity();
        let header = h_flex()
            .w_full()
            .h(px(HEADER_HEIGHT))
            .flex_none()
            .px(px(8.))
            .gap(px(8.))
            .items_center()
            .border_b_1()
            .border_color(theme::border())
            .child(
                div().debug_selector(|| PROVIDERS_BACK_TAG.into()).child(
                    Button::new("omp-providers-back")
                        .ghost()
                        .small()
                        .icon(IconName::ArrowLeft)
                        .tooltip(tr("omp.settings.back"))
                        .on_click(move |_, window, cx| {
                            back.update(cx, |this, cx| this.close(window, cx))
                        }),
                ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(16.))
                    .font_weight(FontWeight::BOLD)
                    .child(tr("omp.providers.title")),
            );
        let ready = self.demo(cx) || self.workspace.read(cx).status == Status::Ready;
        let body = match &self.load {
            Load::Loading => centered(if ready || self.loading {
                tr("omp.providers.loading")
            } else {
                tr("omp.error.not_ready")
            }),
            Load::Failed(error) => {
                let retry = self.act(cx, |this, _, cx| {
                    this.load = Load::Loading;
                    this.load_when_ready(cx);
                });
                centered(tr_with(
                    "omp.providers.failed",
                    &[("error", error.as_str())],
                ))
                .child(
                    Button::new("omp-providers-retry")
                        .label(tr("common.retry"))
                        .on_click(move |_, window, cx| retry(window, cx)),
                )
            }
            Load::Ready => {
                let notice = self.notice.as_ref().map(|notice| match notice {
                    Notice::Done(text) => widgets::note(text.clone(), theme::accent_text()),
                    Notice::Failed(text) => widgets::note(text.clone(), theme::red_soft()),
                });
                // Said first: it explains why nothing is shown as signed in.
                let no_model = self
                    .list_state
                    .note_key()
                    .map(|key| widgets::note(tr(key), theme::amber()));
                let flow = self.flow_card(cx);
                let content = v_flex()
                    .w_full()
                    .px(px(20.))
                    .pb(px(20.))
                    .gap(px(8.))
                    .children(notice)
                    .children(no_model)
                    .child(Self::section(tr("omp.providers.providers")))
                    .children(flow)
                    .child(self.provider_rows(cx))
                    .child(Self::section(tr("omp.providers.engines")))
                    .child(self.engine_rows(cx))
                    .child(Self::section(tr("omp.providers.custom")))
                    .child(self.custom_form(cx))
                    .child(Self::section(tr("omp.providers.models")))
                    .child(self.picker.clone())
                    .child(widgets::note(
                        tr("omp.settings.restart_hint"),
                        theme::text_faint(),
                    ));
                v_flex()
                    .debug_selector(|| PROVIDERS_CONTENT_TAG.into())
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .id("omp-providers-content")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scrollbar()
                            .track_scroll(&self.scroll)
                            .child(content),
                    )
            }
        };
        v_flex()
            .debug_selector(|| PROVIDERS_TAG.into())
            .flex_1()
            .w_full()
            .min_w_0()
            .h_full()
            .rounded(px(10.))
            .bg(theme::surface())
            .overflow_hidden()
            .child(header)
            .child(body)
    }
}

fn centered(text: String) -> Div {
    v_flex()
        .flex_1()
        .min_h_0()
        .items_center()
        .justify_center()
        .gap(px(12.))
        .px(px(24.))
        .text_center()
        .text_size(px(13.))
        .text_color(theme::text_muted())
        .child(text)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui_kit::{AppContext as _, TestAppContext};
    use store::Store;

    use ::omp::{ModelRow, ProviderInfo};

    use super::{Notice, OmpProvidersPage};
    use crate::app_state::{AppState, Mode};
    use crate::omp::workspace::{OmpWorkspace, SetupProblem, Status};

    fn page(
        cx: &mut TestAppContext,
    ) -> (
        gpui_kit::Entity<OmpProvidersPage>,
        &mut gpui_kit::VisualTestContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::apply(cx);
        });
        let store = Arc::new(Store::open_in_memory().expect("in-memory store"));
        cx.add_window_view(|window, cx| {
            let app = cx.new(|_| AppState::new(store, Mode::default()));
            // omp was looked for and not found: the page starts nothing.
            let workspace = cx.new(|cx| {
                let mut workspace = OmpWorkspace::new(app, false, cx);
                workspace.status = Status::Setup(SetupProblem::NotFound);
                workspace
            });
            OmpProvidersPage::new(workspace, window, cx)
        })
    }

    /// `omp config list` failed. The page still lists what omp answered;
    /// the engine toggle and the roles, which would replace settings the
    /// page never read, write nothing and say why.
    #[gpui_kit::test]
    fn a_failed_settings_read_loads_the_page_without_its_writes(cx: &mut TestAppContext) {
        let (page, cx) = page(cx);
        let row = ModelRow {
            provider: "ollama".into(),
            id: "local".into(),
            name: "local".into(),
            ..ModelRow::default()
        };
        let info = ProviderInfo {
            id: "anthropic".into(),
            name: "Anthropic".into(),
            available: true,
            authenticated: true,
        };
        cx.update(|_, cx| {
            page.update(cx, |page, cx| {
                page.adopt(vec![info], vec![row.clone()], Err("config broke".into()), cx);
                assert!(matches!(page.load, super::Load::Ready));
                assert_eq!(page.model.providers().len(), 1);
                assert_eq!(page.model.engines().len(), 1);

                page.toggle_engine("ollama", cx);
                assert!(!page.model.engines()[0].disabled);
                page.assign_role("default", &row, None, cx);
                assert_eq!(page.roles.get("default"), None);
                assert!(
                    matches!(&page.notice, Some(Notice::Failed(text)) if text.contains("config broke")),
                    "the page does not say why"
                );
            });
        });
    }

    /// A save that was refused (a bad URL, a reserved variable name, a
    /// locked keyring) leaves the typed key in its field for the next try.
    #[gpui_kit::test]
    fn the_typed_key_stays_until_the_provider_is_saved(cx: &mut TestAppContext) {
        let (page, cx) = page(cx);
        cx.update(|window, cx| {
            let key = page.read(cx).form.key.clone();
            key.update(cx, |input, cx| input.set_value("synthetic-key", window, cx));
        });
        let typed = |cx: &mut gpui_kit::VisualTestContext| {
            cx.update(|_, cx| page.read(cx).form.key.read(cx).value().to_string())
        };

        cx.update(|window, cx| {
            page.update(cx, |page, cx| {
                let refused = std::io::Error::new(std::io::ErrorKind::InvalidInput, "refused");
                page.custom_saved(Some(Err(refused)), window, cx);
                assert!(matches!(page.form.notice, Some(Notice::Failed(_))));
            });
        });
        assert_eq!(typed(cx), "synthetic-key");

        cx.update(|window, cx| {
            page.update(cx, |page, cx| {
                page.custom_saved(Some(Ok(())), window, cx);
                assert!(matches!(page.form.notice, Some(Notice::Done(_))));
            });
        });
        assert_eq!(typed(cx), "");
    }
}
