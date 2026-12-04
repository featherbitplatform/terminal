//! A local profile's environment variables as editable rows.

use std::collections::BTreeMap;

use fbterm_config::{ValidationError, env_names_clash};

use super::EditorMsg;

/// One name/value row of the environment section.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EnvRow {
    pub name: String,
    pub value: String,
    /// The key exactly as the profile holds it, for a row loaded from a profile;
    /// `None` for a row the editor adds. Editing a row never changes it, so a
    /// name left as loaded keeps the key it was loaded with (see [`EnvRow::key`]).
    pub(super) original: Option<String>,
}

impl EnvRow {
    /// The key this row saves as: the name exactly as loaded while the name text
    /// still is that key, otherwise the name trimmed.
    pub(super) fn key(&self) -> &str {
        if self.original.as_deref() == Some(self.name.as_str()) {
            &self.name
        } else {
            self.name.trim()
        }
    }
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

/// The `env` table the rows save as: a row the editor adds whose [`EnvRow::key`]
/// and value are both empty is dropped; a loaded row keeps its key even when it
/// is blank (a loaded `""` key is written back as it was, and the name rules
/// report it), unless its name was retyped, and a retyped or added name is
/// trimmed. The value is exactly as typed, so a row with a value and no name
/// keeps the key `""`, which the name rules report.
pub(super) fn to_map(rows: &[EnvRow]) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for row in rows {
        let retyped = row.original.as_deref() != Some(row.name.as_str());
        if retyped && row.key().is_empty() && row.value.is_empty() {
            continue;
        }
        map.insert(row.key().to_owned(), row.value.clone());
    }
    map
}

/// One [`ValidationError::DuplicateEnv`] for each [`EnvRow::key`] that clashes
/// with an earlier row's key, over the rows [`to_map`] keeps (named as the later
/// row keys it), each key reported once. Rows whose key is empty are not compared.
pub(super) fn duplicate_rows(profile: &str, rows: &[EnvRow]) -> Vec<ValidationError> {
    let mut errors = Vec::new();
    let mut earlier: Vec<&str> = Vec::new();
    let mut reported: Vec<String> = Vec::new();
    for row in rows {
        let name = row.key();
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
