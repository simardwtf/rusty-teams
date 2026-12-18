//! The omp settings model over the recorded `omp config list --json` of
//! omp 19.7.1 (708 keys).

use std::collections::HashSet;

use omp::{SetOutcome, SettingEntry, SettingType, parse_list};
use serde_json::json;
use state::omp::{EnumTable, Page, SettingsModel, Widget};

fn recorded() -> Vec<SettingEntry> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../omp/tests/fixtures/config/list.json");
    parse_list(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn recorded_model() -> SettingsModel {
    SettingsModel::build(recorded(), &EnumTable::bundled())
}

fn entry(key: &str, ty: SettingType, value: Option<serde_json::Value>) -> SettingEntry {
    SettingEntry {
        key: key.to_owned(),
        value,
        ty,
        description: String::new(),
        redacted: false,
    }
}

fn leaves<'a>(nodes: &'a [state::omp::Node], out: &mut Vec<&'a str>) {
    for node in nodes {
        if node.is_setting {
            out.push(&node.path);
        }
        leaves(&node.children, out);
    }
}

#[test]
fn every_listed_key_gets_a_widget() {
    let entries = recorded();
    assert_eq!(entries.len(), 708);
    let model = SettingsModel::build(entries.clone(), &EnumTable::bundled());
    for entry in &entries {
        let widget = model.widget_for(&entry.key);
        match (entry.ty, &widget) {
            (_, Widget::Secret) => {}
            (SettingType::Boolean, Widget::Switch)
            | (SettingType::Number, Widget::Number)
            | (SettingType::String, Widget::Text)
            | (SettingType::Array | SettingType::Record, Widget::Json) => {}
            (SettingType::Enum, Widget::Enum(members)) => {
                assert!(!members.is_empty(), "{}", entry.key)
            }
            (ty, widget) => panic!("{}: {ty:?} got {widget:?}", entry.key),
        }
    }
    // Every key is in the tree or in the terminal group, exactly once.
    let mut in_tree = Vec::new();
    leaves(model.tree(), &mut in_tree);
    let terminal: Vec<&str> = model.terminal_ui_keys().map(|e| e.key.as_str()).collect();
    let mut seen: Vec<&str> = in_tree.iter().chain(terminal.iter()).copied().collect();
    seen.sort_unstable();
    let before = seen.len();
    seen.dedup();
    assert_eq!(before, seen.len(), "a key is in both");
    assert_eq!(seen.len(), 708);
}

#[test]
fn the_approval_mode_choices_leave_yolo_out_and_a_profile_on_yolo_still_shows_it() {
    // The recorded profile sets nothing: omp's own default, yolo, is in effect.
    let model = recorded_model();
    let Widget::Enum(choices) = model.widget_for("tools.approvalMode") else {
        panic!("tools.approvalMode is not edited as a choice");
    };
    assert_eq!(choices, ["always-ask", "always-ask-cached", "write"]);
    // What the profile has, set outside the app, is still the value the row
    // shows and what raises the red banner with its fix button.
    assert_eq!(
        model.entry("tools.approvalMode").unwrap().value,
        Some(json!("yolo"))
    );
    assert_eq!(model.editor_text("tools.approvalMode"), "yolo");
    assert_eq!(model.unsafe_mode(), Some("yolo"));

    // Every other choice setting offers all of omp's members.
    let table = EnumTable::bundled();
    let mut others = 0;
    for entry in model.entries() {
        if entry.key == "tools.approvalMode" {
            continue;
        }
        if let Widget::Enum(members) = model.widget_for(&entry.key) {
            assert_eq!(
                Some(members.as_slice()),
                table.members(&entry.key),
                "{}",
                entry.key
            );
            others += 1;
        }
    }
    assert!(others > 50, "only {others} other choice settings");
    // omp's own list of members is not what changed.
    assert!(
        table
            .members("tools.approvalMode")
            .unwrap()
            .iter()
            .any(|member| member == "yolo")
    );
}

#[test]
fn enum_without_table_entry_falls_back_to_text_validated_by_omp() {
    let entries = vec![entry("future.mode", SettingType::Enum, Some(json!("a")))];
    let model = SettingsModel::build(entries, &EnumTable::new(std::iter::empty()));
    assert_eq!(model.widget_for("future.mode"), Widget::Text);
    // A key the model does not know is a text field too.
    assert_eq!(model.widget_for("no.such.key"), Widget::Text);
}

#[test]
fn credential_keys_are_masked_widgets() {
    let mut configured = entry("searxng.token", SettingType::String, None);
    configured.redacted = true;
    let entries = vec![
        configured,
        // Not configured yet: omp does not say it is a credential, the name does.
        entry("mnemopi.llmApiKey", SettingType::String, None),
        entry("hindsight.apiToken", SettingType::String, None),
        entry("images.urls.credentials", SettingType::Record, None),
        entry(
            "compaction.reserveTokens",
            SettingType::Number,
            Some(json!(1)),
        ),
        entry(
            "share.redactSecrets",
            SettingType::Boolean,
            Some(json!(true)),
        ),
        entry("composer.tokenRate", SettingType::Number, Some(json!(1))),
    ];
    let model = SettingsModel::build(entries, &EnumTable::bundled());
    for key in [
        "searxng.token",
        "mnemopi.llmApiKey",
        "hindsight.apiToken",
        "images.urls.credentials",
    ] {
        assert_eq!(model.widget_for(key), Widget::Secret, "{key}");
        assert_eq!(model.editor_text(key), "", "{key}");
    }
    assert_eq!(model.widget_for("compaction.reserveTokens"), Widget::Number);
    assert_eq!(model.widget_for("share.redactSecrets"), Widget::Switch);
    assert_eq!(model.widget_for("composer.tokenRate"), Widget::Number);
    // In the recording, every credential-named key is masked.
    let all = recorded_model();
    for key in [
        "auth.broker.token",
        "dev.autoqaPush.token",
        "live.apiKey",
        "searxng.basicPassword",
    ] {
        assert_eq!(all.widget_for(key), Widget::Secret, "{key}");
    }
}

#[test]
fn a_secret_set_outcome_never_puts_a_value_in_the_model() {
    let mut model = SettingsModel::build(
        vec![entry("searxng.token", SettingType::String, None)],
        &EnumTable::bundled(),
    );
    model.apply_set(
        "searxng.token",
        &SetOutcome {
            written: None,
            overridden_by: None,
        },
    );
    let stored = model.entry("searxng.token").unwrap();
    assert!(stored.redacted);
    assert_eq!(stored.value, None);
    assert_eq!(model.editor_text("searxng.token"), "");
    assert!(model.needs_restart());
}

#[test]
fn tui_keys_land_in_the_collapsed_group() {
    let model = recorded_model();
    let terminal: HashSet<&str> = model.terminal_ui_keys().map(|e| e.key.as_str()).collect();
    assert!(terminal.contains("tui.mouse"));
    assert!(terminal.contains("theme.dark"));
    assert!(
        terminal
            .iter()
            .all(|key| key.starts_with("tui.") || key.starts_with("theme."))
    );
    assert_eq!(terminal.len(), 35 + 2);
    let mut in_tree = Vec::new();
    leaves(model.tree(), &mut in_tree);
    assert!(!in_tree.iter().any(|key| terminal.contains(key)));
    // Keybinding-like keys of a later omp go there too.
    let later = SettingsModel::build(
        vec![
            entry("keybindings.submit", SettingType::String, None),
            entry("editor.keymap", SettingType::String, None),
            entry("retry.enabled", SettingType::Boolean, Some(json!(true))),
        ],
        &EnumTable::bundled(),
    );
    let keys: Vec<&str> = later.terminal_ui_keys().map(|e| e.key.as_str()).collect();
    assert_eq!(keys, ["keybindings.submit", "editor.keymap"]);
}

#[test]
fn change_sets_needs_restart_and_reset_clears_the_entry() {
    let mut model = SettingsModel::build(
        vec![entry(
            "retry.maxRetries",
            SettingType::Number,
            Some(json!(3)),
        )],
        &EnumTable::bundled(),
    );
    assert!(!model.needs_restart());
    model.apply_set(
        "retry.maxRetries",
        &SetOutcome {
            written: Some(json!(5)),
            overridden_by: Some("project".into()),
        },
    );
    assert!(model.needs_restart());
    assert_eq!(
        model.entry("retry.maxRetries").unwrap().value,
        Some(json!(5))
    );
    assert_eq!(model.overridden_by("retry.maxRetries"), Some("project"));
    assert_eq!(
        model.changed_keys().collect::<Vec<_>>(),
        ["retry.maxRetries"]
    );

    // Reset: the entry is what omp reports now, and no layer overrides it.
    model.apply_reset(entry(
        "retry.maxRetries",
        SettingType::Number,
        Some(json!(3)),
    ));
    assert_eq!(
        model.entry("retry.maxRetries").unwrap().value,
        Some(json!(3))
    );
    assert_eq!(model.overridden_by("retry.maxRetries"), None);
    // Running sessions have seen the change until they restart.
    assert!(model.needs_restart());
    model.sessions_restarted();
    assert!(!model.needs_restart());
    assert_eq!(model.changed_keys().count(), 0);

    model.mark_changed("retry.enabled");
    assert!(model.needs_restart());
}

#[test]
fn yolo_effective_value_raises_the_banner_flag() {
    let mut model = recorded_model();
    // omp's default, in a profile that sets nothing, is yolo.
    assert_eq!(model.unsafe_mode(), Some("yolo"));
    model.apply_reset(entry(
        "tools.approvalMode",
        SettingType::Enum,
        Some(json!("always-ask")),
    ));
    assert_eq!(model.unsafe_mode(), None);
    model.apply_set(
        "tools.approvalMode",
        &SetOutcome {
            written: Some(json!("yolo")),
            overridden_by: None,
        },
    );
    assert_eq!(model.unsafe_mode(), Some("yolo"));
    let unknown = SettingsModel::build(Vec::new(), &EnumTable::bundled());
    assert_eq!(unknown.unsafe_mode(), None);
}

#[test]
fn curated_pages_come_first_and_hold_their_keys() {
    let model = recorded_model();
    let keys = |page| -> Vec<String> {
        model
            .page_entries(page)
            .into_iter()
            .map(|e| e.key.clone())
            .collect()
    };
    assert!(keys(Page::Approval).contains(&"tools.approvalMode".to_owned()));
    assert!(
        keys(Page::Retry)
            .iter()
            .all(|key| key.starts_with("retry."))
    );
    assert!(keys(Page::Retry).len() >= 13);
    assert!(keys(Page::Mcp).iter().all(|key| key.starts_with("mcp.")));
    assert!(keys(Page::Models).contains(&"modelRoles".to_owned()));
    assert!(keys(Page::Providers).contains(&"disabledProviders".to_owned()));
    assert!(keys(Page::Context).contains(&"compaction.thresholdTokens".to_owned()));
    assert!(keys(Page::Memory).contains(&"memories.fallbackTokenLimit".to_owned()));
    assert_eq!(
        Page::ALL.map(|p| p.id()),
        [
            "models",
            "providers",
            "approval",
            "context",
            "retry",
            "memory",
            "mcp"
        ]
    );
    // No curated page lists a terminal-UI key.
    for page in Page::ALL {
        assert!(!keys(page).iter().any(|k| k.starts_with("tui.")));
    }
}

#[test]
fn search_matches_key_and_description_case_insensitively() {
    let model = recorded_model();
    let hits: Vec<&str> = model
        .search("APPROVALMODE")
        .iter()
        .map(|e| e.key.as_str())
        .collect();
    assert_eq!(hits, ["tools.approvalMode"]);
    let words = model.search("compaction enabled");
    assert!(words.iter().any(|e| e.key == "compaction.enabled"));
    assert!(model.search("   ").is_empty());
    assert!(model.search("zzz-no-such-setting").is_empty());
}

#[test]
fn locked_keys_veto_a_write() {
    let mut model = recorded_model();
    assert!(model.can_write("tools.approvalMode"));
    model.set_locked_keys(["tools.approvalMode".to_owned()]);
    assert!(model.is_locked("tools.approvalMode"));
    assert!(!model.can_write("tools.approvalMode"));
    assert!(model.can_write("retry.enabled"));
    model.set_locked_keys(Vec::<String>::new());
    assert!(model.can_write("tools.approvalMode"));
}

#[test]
fn editor_text_shows_the_value_a_field_edits() {
    let model = SettingsModel::build(
        vec![
            entry("a.on", SettingType::Boolean, Some(json!(true))),
            entry("a.n", SettingType::Number, Some(json!(2.5))),
            entry("a.s", SettingType::String, Some(json!("hi"))),
            entry("a.list", SettingType::Array, Some(json!(["x", "y"]))),
            entry("a.unset", SettingType::String, None),
        ],
        &EnumTable::bundled(),
    );
    assert_eq!(model.editor_text("a.on"), "true");
    assert_eq!(model.editor_text("a.n"), "2.5");
    assert_eq!(model.editor_text("a.s"), "hi");
    assert_eq!(model.editor_text("a.list"), "[\n  \"x\",\n  \"y\"\n]");
    assert_eq!(model.editor_text("a.unset"), "");
}

#[test]
fn a_config_warning_is_kept_until_cleared() {
    let mut model = recorded_model();
    assert_eq!(model.config_warning(), None);
    model.set_config_warning(Some("Settings config is invalid: x".into()));
    assert_eq!(
        model.config_warning(),
        Some("Settings config is invalid: x")
    );
    model.set_config_warning(None);
    assert_eq!(model.config_warning(), None);
}

#[test]
fn a_tree_node_holds_its_prefix_without_the_terminal_group() {
    let model = recorded_model();
    let keys: Vec<&str> = model
        .entries_under("retry")
        .iter()
        .map(|e| e.key.as_str())
        .collect();
    assert_eq!(keys.len(), 13);
    assert!(keys.iter().all(|k| k.starts_with("retry.")));
    // A prefix is whole segments: `model` is not `modelRoles`.
    assert!(
        model
            .entries_under("model")
            .iter()
            .all(|e| e.key == "model" || e.key.starts_with("model."))
    );
    assert!(model.entries_under("tui").is_empty());
    let node = model.tree().iter().find(|n| n.path == "retry").unwrap();
    assert_eq!(node.count(), 13);
}

#[test]
fn automatic_approval_rules_trigger_the_banner() {
    for (key, ty, safe, unsafe_value) in [
        (
            "tools.approval",
            SettingType::Record,
            json!({"bash":"prompt","edit":"deny"}),
            json!({"bash":"ALLOW"}),
        ),
        (
            "bash.patterns",
            SettingType::Array,
            json!([{"match":"*","approval":"deny"}]),
            json!([{"path":"/project","patterns":[{"match":"touch *","approval":"allow"}]}]),
        ),
    ] {
        for (value, expected) in [(safe, None), (unsafe_value, Some(key))] {
            let model =
                SettingsModel::build(vec![entry(key, ty, Some(value))], &EnumTable::bundled());
            assert_eq!(model.unasked_rules(), expected);
        }
    }
}

#[test]
fn a_pinned_profile_accepts_prompt_and_deny_but_not_automatic_approval() {
    let mut model = recorded_model();
    let cases = [
        (
            "tools.approval",
            r#"{"bash":"allow"}"#,
            r#"{"read":"allow","bash":"prompt"}"#,
        ),
        (
            "bash.patterns",
            r#"[{"match":"touch *","approval":"allow"}]"#,
            r#"[{"match":"*","approval":"deny"}]"#,
        ),
    ];
    for (key, allow, _) in cases {
        assert!(model.check_write(key, allow).is_ok());
    }
    model.set_locked_keys(["tools.approvalMode".to_owned()]);
    for (key, allow, safe) in cases {
        assert!(model.check_write(key, allow).is_err(), "{key}");
        assert!(model.check_write(key, safe).is_ok(), "{key}");
    }
}

#[test]
fn yolo_stays_the_unsafe_mode_and_allow_rules_are_separate() {
    let model = SettingsModel::build(
        vec![entry(
            "tools.approvalMode",
            SettingType::Enum,
            Some(json!("yolo")),
        )],
        &EnumTable::bundled(),
    );
    assert_eq!(model.unsafe_mode(), Some("yolo"));
    assert_eq!(model.unasked_rules(), None);
}
