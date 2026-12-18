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
    let mut again = ProvidersModel::build(&providers, &["llama.cpp".to_owned()], &[]);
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
