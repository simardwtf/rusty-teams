//! The bundled enum table against the recorded `config list` of the same omp.

use omp::SettingType;
use omp::enum_table::{ENUM_MEMBERS, OMP_VERSION};

fn recorded() -> Vec<omp::SettingEntry> {
    let text = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/config/list.json"),
    )
    .unwrap();
    omp::parse_list(&text).unwrap()
}

#[test]
fn every_recorded_enum_key_has_members_and_nothing_else_is_listed() {
    let entries = recorded();
    let enums: Vec<&str> = entries
        .iter()
        .filter(|e| e.ty == SettingType::Enum)
        .map(|e| e.key.as_str())
        .collect();
    let table: Vec<&str> = ENUM_MEMBERS.iter().map(|(key, _)| *key).collect();
    for key in &enums {
        assert!(table.contains(key), "{key} has no members in the table");
    }
    for key in &table {
        assert!(
            enums.contains(key),
            "{key} is not an enum of omp {OMP_VERSION}"
        );
    }
}

#[test]
fn the_table_is_sorted_and_members_are_distinct() {
    let keys: Vec<&str> = ENUM_MEMBERS.iter().map(|(key, _)| *key).collect();
    let mut sorted = keys.clone();
    sorted.sort_unstable();
    assert_eq!(keys, sorted);
    for (key, members) in ENUM_MEMBERS {
        assert!(!members.is_empty(), "{key}");
        let mut distinct = members.to_vec();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(distinct.len(), members.len(), "{key}");
    }
}

#[test]
fn a_current_value_is_a_member() {
    for entry in recorded() {
        let Some((_, members)) = ENUM_MEMBERS.iter().find(|(key, _)| *key == entry.key) else {
            continue;
        };
        if let Some(value) = entry.value.as_ref().and_then(|v| v.as_str()) {
            assert!(members.contains(&value), "{}: {value}", entry.key);
        }
    }
}
