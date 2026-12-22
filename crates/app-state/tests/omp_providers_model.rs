//! The providers and models page's view model (no GPUI).

use omp::{ModelRow, ProviderInfo};
use serde_json::json;
use state::omp::{
    DISABLED_KEY, ProvidersModel, ROLES_KEY, RoleAssignments, thinking_index, thinking_level,
};

fn provider(id: &str, name: &str, authenticated: bool) -> ProviderInfo {
    ProviderInfo {
        id: id.to_owned(),
        name: name.to_owned(),
        available: true,
        authenticated,
    }
}

fn model(provider: &str, id: &str, thinking: &[&str], level: Option<&str>) -> ModelRow {
    ModelRow {
        provider: provider.to_owned(),
        id: id.to_owned(),
        name: id.to_owned(),
        thinking: thinking.iter().map(|s| (*s).to_owned()).collect(),
        thinking_level: level.map(str::to_owned),
        ..ModelRow::default()
    }
}

#[test]
fn discovered_local_engine_is_listed_with_a_disable_toggle() {
    let providers = [
        provider("deepseek", "DeepSeek", false),
        provider("anthropic", "Anthropic", true),
        provider("ollama", "Ollama", false),
    ];
    // omp offers qwen from llama.cpp; Ollama is not running.
    let mut model = ProvidersModel::build(&providers, &[], &["llama.cpp".to_owned()]);
    let engines: Vec<_> = model.engines().iter().map(|e| e.id.as_str()).collect();
    assert_eq!(engines, ["llama.cpp"]);
    assert!(model.engines()[0].discovered && !model.engines()[0].disabled);
    // An engine is not a provider to sign in to; signed-in ones come first.
    let ids: Vec<_> = model.providers().iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, ["anthropic", "deepseek"]);

    // The toggle writes disabledProviders as the list omp takes.
    let write = model.toggle_disabled("llama.cpp").unwrap();
    assert_eq!(write.key, DISABLED_KEY);
    assert_eq!(write.value, r#"["llama.cpp"]"#);
    assert!(model.engines()[0].disabled);

    // Disabled, it offers no models, and is still listed: from the setting.
    let mut again = ProvidersModel::build(&providers, &[json!("llama.cpp")], &[]);
    assert_eq!(again.engines().len(), 1);
    assert!(again.engines()[0].disabled && !again.engines()[0].discovered);
    let write = again.toggle_disabled("llama.cpp").unwrap();
    assert_eq!(write.value, "[]");
    assert!(again.toggle_disabled("not-listed").is_none());
}

#[test]
fn key_providers_sign_in_with_a_key_and_the_rest_with_a_browser() {
    let providers = [
        provider("deepseek", "DeepSeek", false),
        provider("anthropic", "Anthropic", false),
    ];
    let model = ProvidersModel::build(&providers, &[], &[]);
    let by_id = |id: &str| model.providers().iter().find(|p| p.id == id).unwrap();
    assert!(by_id("deepseek").key_login);
    assert!(!by_id("anthropic").key_login);
}

#[test]
fn assigning_a_role_keeps_the_others_and_names_the_thinking_level() {
    let existing = json!({"default": "anthropic/claude-x", "custom": "x/y"});
    let mut roles = RoleAssignments::from_value(Some(&existing));
    let qwen = model("llama.cpp", "qwen", &["off", "low", "high"], None);
    let write = roles.assign("smol", &qwen, Some("low")).unwrap();
    assert_eq!(write.key, ROLES_KEY);
    let written: serde_json::Value = serde_json::from_str(&write.value).unwrap();
    assert_eq!(
        written,
        json!({"default": "anthropic/claude-x", "custom": "x/y", "smol": "llama.cpp/qwen:low"})
    );
    assert!(roles.holds("smol", &qwen));
    assert!(!roles.holds("default", &qwen));
    assert!(roles.assign("nonsense", &qwen, None).is_none());
}

#[test]
fn the_thinking_slider_runs_over_the_models_own_steps() {
    let m = model("a", "b", &["off", "low", "high"], Some("high"));
    assert_eq!(thinking_index(&m, None), 2);
    assert_eq!(thinking_index(&m, Some("low")), 1);
    assert_eq!(thinking_index(&m, Some("unknown")), 0);
    assert_eq!(thinking_level(&m, 1), Some("low"));
    assert_eq!(thinking_level(&m, 9), Some("high"));
    assert_eq!(thinking_level(&model("a", "b", &[], None), 0), None);
}

#[test]
fn a_profile_without_a_model_lists_the_recorded_providers_and_marks_none() {
    use omp::NoModelCause;
    use state::omp::{ListState, providers_without_answer};

    // What omp answered is what the page shows, signed in or not.
    let listed = ProvidersModel::build(&[provider("anthropic", "Anthropic", true)], &[], &[]);
    assert_eq!(listed.state(), ListState::Listed);
    assert!(listed.state().shows_sign_in_state());
    assert_eq!(listed.state().cause(), None);
    assert_eq!(listed.state().note_key(), None);

    for (cause, note) in [
        (NoModelCause::NoModel, "omp.providers.no_model"),
        (
            NoModelCause::EnabledModels,
            "omp.providers.no_enabled_models",
        ),
    ] {
        let (infos, state) = providers_without_answer(cause);
        // The recorded table, none of it marked signed in, and the page is
        // told it cannot say where the user is signed in.
        assert!(infos.len() > 50, "{} providers", infos.len());
        assert!(infos.iter().all(|p| !p.authenticated));
        assert!(infos.iter().any(|p| p.id == "anthropic"));
        assert_eq!(state.cause(), Some(cause));
        assert!(!state.shows_sign_in_state());
        assert_eq!(state.note_key(), Some(note));

        let model = ProvidersModel::build(&infos, &[], &[]).with_state(state);
        assert_eq!(model.state(), state);
        let keys: Vec<_> = model.providers().iter().filter(|p| p.key_login).collect();
        assert!(!keys.is_empty(), "key sign-in still offered");
        assert!(
            model.providers().iter().any(|p| !p.key_login),
            "browser sign-in too"
        );
    }
    // The two causes read differently: one says sign in, one says enabledModels.
    assert_ne!(
        providers_without_answer(NoModelCause::NoModel).1,
        providers_without_answer(NoModelCause::EnabledModels).1
    );
    // An answer from omp lifts the state.
    assert_eq!(ListState::default(), ListState::Listed);
}

#[test]
fn toggling_a_global_engine_preserves_path_scoped_provider_entries() {
    let scoped = json!({"path":"/project","providers":["ollama","lm-studio"]});
    let mut model = ProvidersModel::build(&[], &[scoped.clone()], &["ollama".to_owned()]);
    assert!(!model.engines()[0].disabled);
    let write = model.toggle_disabled("ollama").unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&write.value).unwrap(),
        json!([scoped, "ollama"])
    );
    let write = model.toggle_disabled("ollama").unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&write.value).unwrap(),
        json!([scoped])
    );
}

/// `omp config list` failed, so the profile's `disabledProviders` is not
/// known. The engines omp offers are still listed; a toggle would replace a
/// list the page never read, so there is none.
#[test]
fn an_engine_is_listed_but_not_toggled_while_the_profile_settings_are_unread() {
    let mut model = ProvidersModel::build(&[], &[], &["ollama".to_owned()]).with_unread_settings();
    assert!(!model.settings_read());
    assert_eq!(model.engines().len(), 1);
    assert!(model.toggle_disabled("ollama").is_none());
    assert!(!model.engines()[0].disabled, "the row did not flip either");
    assert!(ProvidersModel::build(&[], &[], &[]).settings_read());
}
