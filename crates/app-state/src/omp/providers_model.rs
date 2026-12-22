//! View model of omp's providers and models page: the providers to sign in
//! to, the local engines omp discovers (each with a disable toggle), the
//! model roles and the thinking slider of a model. It decides what a click
//! writes; the page runs the write through `ConfigStore::set`.

use std::collections::BTreeMap;

use omp::{ModelRow, NoModelCause, ProviderInfo, login::accepts_key};
use serde_json::{Value, json};

/// The setting that lists providers omp does not use.
pub const DISABLED_KEY: &str = "disabledProviders";
/// The setting that maps a model role to a model.
pub const ROLES_KEY: &str = "modelRoles";

/// Engines omp discovers on this machine without being configured (checked
/// against omp's models documentation: Ollama, llama.cpp, LM Studio), with
/// the name shown for each.
pub const LOCAL_ENGINES: [(&str, &str); 3] = [
    ("ollama", "Ollama"),
    ("llama.cpp", "llama.cpp"),
    ("lm-studio", "LM Studio"),
];

/// The roles the page offers; omp's `default` is the model of a new session.
pub const ROLES: [&str; 5] = ["default", "smol", "slow", "plan", "commit"];

/// One `omp config set`: `key` and the value text it takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigWrite {
    pub key: &'static str,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRow {
    pub id: String,
    pub name: String,
    pub authenticated: bool,
    /// Signs in with a key; the others use a browser.
    pub key_login: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineRow {
    pub id: String,
    pub name: String,
    /// omp offers models from it right now.
    pub discovered: bool,
    pub disabled: bool,
}

/// Where the list of providers came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ListState {
    /// omp answered: who is signed in is known.
    #[default]
    Listed,
    /// omp could not be asked, it has no model to start on: the list is the
    /// recorded one, and who is signed in is not known.
    Unanswered(NoModelCause),
}

impl ListState {
    /// Whether the rows may say who is signed in.
    pub fn shows_sign_in_state(self) -> bool {
        self == ListState::Listed
    }

    /// Why omp could not be asked, which the panel's banner and the model
    /// list also show.
    pub fn cause(self) -> Option<NoModelCause> {
        match self {
            ListState::Listed => None,
            ListState::Unanswered(cause) => Some(cause),
        }
    }

    /// The locale key of the note the page shows above the list.
    pub fn note_key(self) -> Option<&'static str> {
        self.cause().map(|cause| match cause {
            NoModelCause::NoModel => "omp.providers.no_model",
            NoModelCause::EnabledModels => "omp.providers.no_enabled_models",
        })
    }
}

/// The providers to list when omp could not be asked for them (it has no
/// model to start on): the recorded table with none signed in, and the state
/// that says so. The page falls back to this when its request fails with
/// [`omp::RpcError::no_model_cause`].
pub fn providers_without_answer(cause: NoModelCause) -> (Vec<ProviderInfo>, ListState) {
    (omp::known_providers(), ListState::Unanswered(cause))
}

#[derive(Debug, Clone, Default)]
pub struct ProvidersModel {
    providers: Vec<ProviderRow>,
    engines: Vec<EngineRow>,
    /// The profile layer's `disabledProviders`, objects included.
    disabled: Vec<Value>,
    state: ListState,
    /// The profile's settings could not be read: nothing here writes them.
    unread_settings: bool,
}

fn engine_name(id: &str) -> Option<&'static str> {
    LOCAL_ENGINES
        .iter()
        .find(|(engine, _)| *engine == id)
        .map(|(_, name)| *name)
}

impl ProvidersModel {
    /// `providers` from `get_login_providers`; `disabled` the value of
    /// [`DISABLED_KEY`]; `offering` the providers of the picker's models
    /// (a disabled engine offers none, so it is listed from `disabled`).
    pub fn build(providers: &[ProviderInfo], disabled: &[Value], offering: &[String]) -> Self {
        let mut rows: Vec<ProviderRow> = providers
            .iter()
            .filter(|p| engine_name(&p.id).is_none())
            .map(|p| ProviderRow {
                id: p.id.clone(),
                name: p.name.clone(),
                authenticated: p.authenticated,
                key_login: accepts_key(&p.id),
            })
            .collect();
        rows.sort_by(|a, b| {
            b.authenticated
                .cmp(&a.authenticated)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        let engines = LOCAL_ENGINES
            .iter()
            .filter_map(|(id, name)| {
                let discovered = offering.iter().any(|p| p == id);
                let disabled_here = disabled.iter().any(|p| p.as_str() == Some(*id));
                (discovered || disabled_here).then(|| EngineRow {
                    id: (*id).to_owned(),
                    name: (*name).to_owned(),
                    discovered,
                    disabled: disabled_here,
                })
            })
            .collect();
        Self {
            providers: rows,
            engines,
            disabled: disabled.to_vec(),
            state: ListState::Listed,
            unread_settings: false,
        }
    }

    /// Marks where the list came from; see [`providers_without_answer`].
    pub fn with_state(mut self, state: ListState) -> Self {
        self.state = state;
        self
    }

    pub fn state(&self) -> ListState {
        self.state
    }

    /// The profile's settings could not be read (`omp config list` failed).
    /// A toggle or a role would replace a value the page never saw, so the
    /// page offers neither; providers, engines and models are still listed.
    pub fn with_unread_settings(mut self) -> Self {
        self.unread_settings = true;
        self
    }

    /// Whether the page knows the profile's `disabledProviders` and
    /// `modelRoles`, and so may write them.
    pub fn settings_read(&self) -> bool {
        !self.unread_settings
    }

    pub fn providers(&self) -> &[ProviderRow] {
        &self.providers
    }

    pub fn engines(&self) -> &[EngineRow] {
        &self.engines
    }

    /// Flips `id` in `disabledProviders` and returns what to write. `None`
    /// for a provider the page does not list, and while the settings are
    /// unread. Path-scoped entries stay.
    pub fn toggle_disabled(&mut self, id: &str) -> Option<ConfigWrite> {
        if self.unread_settings {
            return None;
        }
        let engine = self.engines.iter_mut().find(|e| e.id == id)?;
        engine.disabled = !engine.disabled;
        if engine.disabled {
            self.disabled.push(Value::String(id.to_owned()));
        } else {
            self.disabled.retain(|entry| entry.as_str() != Some(id));
        }
        Some(ConfigWrite {
            key: DISABLED_KEY,
            value: serde_json::to_string(&self.disabled).unwrap_or_else(|_| "[]".to_owned()),
        })
    }
}

/// The strings of a setting's array value.
pub fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect()
}

/// `modelRoles`: the model of each role as omp stores it (`provider/id`,
/// optionally `:thinking`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoleAssignments(BTreeMap<String, String>);

impl RoleAssignments {
    pub fn from_value(value: Option<&Value>) -> Self {
        Self(
            value
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .filter_map(|(role, model)| Some((role.clone(), model.as_str()?.to_owned())))
                .collect(),
        )
    }

    pub fn get(&self, role: &str) -> Option<&str> {
        self.0.get(role).map(String::as_str)
    }

    /// Whether `role` is `model`'s, whatever thinking suffix it carries.
    pub fn holds(&self, role: &str, model: &ModelRow) -> bool {
        self.get(role)
            .is_some_and(|text| text.split(':').next() == Some(&pattern(model)))
    }

    /// Gives `role` to `model` (at `thinking`, if one is chosen); every other
    /// role stays as it is. `None` for a role the page does not offer.
    pub fn assign(
        &mut self,
        role: &str,
        model: &ModelRow,
        thinking: Option<&str>,
    ) -> Option<ConfigWrite> {
        let role = ROLES.iter().find(|r| **r == role)?;
        let text = match thinking {
            Some(level) => format!("{}:{level}", pattern(model)),
            None => pattern(model),
        };
        self.0.insert((*role).to_owned(), text);
        Some(ConfigWrite {
            key: ROLES_KEY,
            value: json!(self.0).to_string(),
        })
    }
}

/// `provider/id`, how omp names a model in a setting.
pub fn pattern(model: &ModelRow) -> String {
    format!("{}/{}", model.provider, model.id)
}

/// The steps of the thinking slider: omp's own for the model, lowest first.
pub fn thinking_steps(model: &ModelRow) -> &[String] {
    &model.thinking
}

/// Slider position of the level the model would run at (the first step when
/// omp names none or a level the model lacks).
pub fn thinking_index(model: &ModelRow, level: Option<&str>) -> usize {
    let level = level.or(model.thinking_level.as_deref());
    level
        .and_then(|l| model.thinking.iter().position(|step| step == l))
        .unwrap_or(0)
}

/// The level at slider position `index`, clamped to the steps.
pub fn thinking_level(model: &ModelRow, index: usize) -> Option<&str> {
    model
        .thinking
        .get(index.min(model.thinking.len().saturating_sub(1)))
        .map(String::as_str)
}
