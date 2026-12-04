//! A local profile's environment variables as editable rows.

use std::collections::BTreeMap;

use fbterm_config::{ValidationError, env_names_clash};

use super::EditorMsg;

/// One name/value row of the environment section.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EnvRow {
    pub name: String,
    pub value: String,
}

/// Apply one environment row message; returns whether anything changed. An index
/// out of range changes nothing, and an edit that sets the same text is not a
/// change.
pub(super) fn edit(rows: &mut Vec<EnvRow>, msg: EditorMsg) -> bool {
    match msg {
        EditorMsg::EnvAdd => {
            rows.push(EnvRow::default());
            true
        }
        EditorMsg::EnvRemove(i) if i < rows.len() => {
            rows.remove(i);
            true
        }
        EditorMsg::EnvName(i, v) => match rows.get_mut(i) {
            Some(row) if row.name != v => {
                row.name = v;
                true
            }
            _ => false,
        },
        EditorMsg::EnvValue(i, v) => match rows.get_mut(i) {
            Some(row) if row.value != v => {
                row.value = v;
                true
            }
            _ => false,
        },
        _ => false,
    }
}

/// The `env` table the rows save as: a row whose trimmed name and value are both
/// empty is dropped; otherwise the key is the name with leading and trailing
/// whitespace trimmed and the value is exactly as typed. A row with a value and
/// no name therefore keeps the key `""`, which the name rules report.
pub(super) fn to_map(rows: &[EnvRow]) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for row in rows {
        if row.name.trim().is_empty() && row.value.is_empty() {
            continue;
        }
        map.insert(row.name.trim().to_owned(), row.value.clone());
    }
    map
}

/// One [`ValidationError::DuplicateEnv`] for each trimmed name, over the rows
/// [`to_map`] keeps, that clashes with an earlier row's trimmed name (named as
/// typed in the later row), each name reported once. Rows with an empty name are
/// not compared.
pub(super) fn duplicate_rows(profile: &str, rows: &[EnvRow]) -> Vec<ValidationError> {
    let mut errors = Vec::new();
    let mut earlier: Vec<&str> = Vec::new();
    let mut reported: Vec<String> = Vec::new();
    for row in rows {
        let name = row.name.trim();
        if name.is_empty() {
            continue;
        }
        let clash = earlier.iter().any(|e| env_names_clash(e, name));
        if clash && !reported.iter().any(|seen| seen == name) {
            errors.push(ValidationError::DuplicateEnv {
                profile: profile.to_owned(),
                name: name.to_owned(),
            });
            reported.push(name.to_owned());
        }
        earlier.push(name);
    }
    errors
}
