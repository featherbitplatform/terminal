//! Environment section rules: a local profile's variables as rows.

use fbterm_secrets::MemoryStore;

use super::tests::{editor, file, local, ssh};
use super::*;

/// A local profile with `env` filled from `env` (map order sorts the keys).
fn local_with_env(name: &str, env: &[(&str, &str)]) -> Profile {
    let mut p = local(name);
    if let ProfileKind::Local(l) = &mut p.kind {
        for (key, value) in env {
            l.env.insert((*key).into(), (*value).into());
        }
    }
    p
}

/// The environment rows of a draft, as typed.
fn rows(ed: &EditorState, id: ProfileId) -> Vec<(String, String)> {
    match &ed.draft(id).unwrap().kind {
        DraftKind::Local(l) => l
            .env
            .iter()
            .map(|r| (r.name.clone(), r.value.clone()))
            .collect(),
        DraftKind::Ssh(_) => unreachable!(),
    }
}

/// The `env` table a store holds for a profile.
fn saved_env(store: &ProfileStore, id: ProfileId) -> BTreeMap<String, String> {
    match &store.get(id).unwrap().kind {
        ProfileKind::Local(l) => l.env.clone(),
        ProfileKind::Ssh(_) => unreachable!(),
    }
}

fn env_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

#[test]
fn existing_variables_are_listed_sorted_by_name() {
    let shell = local_with_env("zsh", &[("B", "2"), ("A", "1")]);
    let store = ProfileStore {
        profiles: vec![shell.clone()],
    };
    let (mut ed, _) = editor(&store);
    ed.update(EditorMsg::Select(shell.id));
    assert_eq!(
        rows(&ed, shell.id),
        vec![
            ("A".to_owned(), "1".to_owned()),
            ("B".to_owned(), "2".to_owned())
        ],
        "the rows follow the file's order, sorted by name"
    );
}

#[test]
fn add_edit_and_save_a_variable() {
    let shell = local("zsh");
    let mut store = ProfileStore {
        profiles: vec![shell.clone()],
    };
    let (mut ed, _) = editor(&store);
    ed.update(EditorMsg::Select(shell.id));
    ed.update(EditorMsg::EnvAdd);
    ed.update(EditorMsg::EnvName(0, "EDITOR".into()));
    ed.update(EditorMsg::EnvValue(0, "nvim".into()));
    assert!(ed.dirty);
    let path = file();
    ed.save(&mut store, &path).unwrap();
    let expected = env_map(&[("EDITOR", "nvim")]);
    assert_eq!(saved_env(&store, shell.id), expected);
    let reloaded = ProfileStore::load(&path).unwrap();
    assert_eq!(
        saved_env(&reloaded, shell.id),
        expected,
        "the file holds it"
    );
}

#[test]
fn editing_a_value_keeps_other_variables() {
    let shell = local_with_env("zsh", &[("A", "1"), ("B", "2")]);
    let mut store = ProfileStore {
        profiles: vec![shell.clone()],
    };
    let (mut ed, _) = editor(&store);
    ed.update(EditorMsg::Select(shell.id));
    ed.update(EditorMsg::EnvValue(1, "3".into()));
    ed.save(&mut store, &file()).unwrap();
    assert_eq!(
        saved_env(&store, shell.id),
        env_map(&[("A", "1"), ("B", "3")])
    );
}

#[test]
fn renaming_a_variable_replaces_its_key() {
    let shell = local_with_env("zsh", &[("A", "1")]);
    let mut store = ProfileStore {
        profiles: vec![shell.clone()],
    };
    let (mut ed, _) = editor(&store);
    ed.update(EditorMsg::Select(shell.id));
    ed.update(EditorMsg::EnvName(0, "Z".into()));
    ed.save(&mut store, &file()).unwrap();
    assert_eq!(saved_env(&store, shell.id), env_map(&[("Z", "1")]));
}

#[test]
fn removing_a_variable_deletes_it() {
    let shell = local_with_env("zsh", &[("A", "1"), ("B", "2")]);
    let mut store = ProfileStore {
        profiles: vec![shell.clone()],
    };
    let (mut ed, _) = editor(&store);
    ed.update(EditorMsg::Select(shell.id));
    ed.update(EditorMsg::EnvRemove(0));
    ed.save(&mut store, &file()).unwrap();
    assert_eq!(saved_env(&store, shell.id), env_map(&[("B", "2")]));
}

#[test]
fn values_are_kept_byte_for_byte() {
    let shell = local("zsh");
    let mut store = ProfileStore {
        profiles: vec![shell.clone()],
    };
    let (mut ed, _) = editor(&store);
    ed.update(EditorMsg::Select(shell.id));
    ed.update(EditorMsg::EnvAdd);
    ed.update(EditorMsg::EnvName(0, "V".into()));
    let value = "  a=b \"c\" d  ";
    ed.update(EditorMsg::EnvValue(0, value.into()));
    let path = file();
    ed.save(&mut store, &path).unwrap();
    assert_eq!(saved_env(&store, shell.id)["V"], value);
    let reloaded = ProfileStore::load(&path).unwrap();
    assert_eq!(
        saved_env(&reloaded, shell.id)["V"],
        value,
        "the file keeps it"
    );
}

#[test]
fn names_are_trimmed_on_save() {
    let shell = local("zsh");
    let mut store = ProfileStore {
        profiles: vec![shell.clone()],
    };
    let (mut ed, _) = editor(&store);
    ed.update(EditorMsg::Select(shell.id));
    ed.update(EditorMsg::EnvAdd);
    ed.update(EditorMsg::EnvName(0, "  A  ".into()));
    ed.update(EditorMsg::EnvValue(0, "1".into()));
    ed.save(&mut store, &file()).unwrap();
    assert_eq!(saved_env(&store, shell.id), env_map(&[("A", "1")]));
}

#[test]
fn an_untouched_name_with_spaces_keeps_its_key() {
    let shell = local_with_env("zsh", &[(" A ", "1"), ("B", "2")]);
    let mut store = ProfileStore {
        profiles: vec![shell.clone()],
    };
    let (mut ed, _) = editor(&store);
    ed.update(EditorMsg::Select(shell.id));
    ed.update(EditorMsg::EnvValue(1, "3".into()));
    ed.save(&mut store, &file()).unwrap();
    assert_eq!(
        saved_env(&store, shell.id),
        env_map(&[(" A ", "1"), ("B", "3")]),
        "the loaded key is written back as it was"
    );
}

#[test]
fn a_retyped_name_is_trimmed() {
    let shell = local_with_env("zsh", &[(" A ", "1")]);
    let mut store = ProfileStore {
        profiles: vec![shell.clone()],
    };
    let (mut ed, _) = editor(&store);
    ed.update(EditorMsg::Select(shell.id));
    ed.update(EditorMsg::EnvName(0, " C ".into()));
    ed.save(&mut store, &file()).unwrap();
    assert_eq!(saved_env(&store, shell.id), env_map(&[("C", "1")]));
}

#[test]
fn loaded_keys_that_differ_only_by_spaces_still_save() {
    let shell = local_with_env("zsh", &[(" A ", "1"), ("A", "2")]);
    let mut store = ProfileStore {
        profiles: vec![shell.clone()],
    };
    let expected = saved_env(&store, shell.id);
    let (mut ed, _) = editor(&store);
    ed.update(EditorMsg::Select(shell.id));
    ed.update(EditorMsg::Name("zsh2".into()));
    ed.save(&mut store, &file()).unwrap();
    assert_eq!(
        saved_env(&store, shell.id),
        expected,
        "both keys survive a save that never touched them"
    );
}

#[test]
fn blank_rows_are_dropped_on_save() {
    let shell = local_with_env("zsh", &[("A", "1")]);
    let mut store = ProfileStore {
        profiles: vec![shell.clone()],
    };
    let (mut ed, _) = editor(&store);
    ed.update(EditorMsg::Select(shell.id));
    ed.update(EditorMsg::EnvAdd);
    ed.update(EditorMsg::EnvAdd);
    ed.save(&mut store, &file()).unwrap();
    assert_eq!(
        saved_env(&store, shell.id),
        env_map(&[("A", "1")]),
        "a row typed and left blank never blocks a save"
    );
}

#[test]
fn a_value_without_a_name_blocks_the_save() {
    let shell = local("zsh");
    let mut store = ProfileStore {
        profiles: vec![shell.clone()],
    };
    let before = store.clone();
    let (mut ed, _) = editor(&store);
    ed.update(EditorMsg::Select(shell.id));
    ed.update(EditorMsg::EnvAdd);
    ed.update(EditorMsg::EnvValue(0, "x".into()));
    let path = file();
    let Err(SaveError::Invalid(errs)) = ed.save(&mut store, &path) else {
        panic!("refused")
    };
    assert_eq!(
        errs,
        vec![ValidationError::EmptyEnvName {
            profile: "zsh".into()
        }]
    );
    assert_eq!(ed.errors, errs);
    assert_eq!(store, before, "store and file are untouched");
    assert!(!path.exists());
}

#[test]
fn an_equals_sign_in_a_name_blocks_the_save() {
    let shell = local("zsh");
    let mut store = ProfileStore {
        profiles: vec![shell.clone()],
    };
    let (mut ed, _) = editor(&store);
    ed.update(EditorMsg::Select(shell.id));
    ed.update(EditorMsg::EnvAdd);
    ed.update(EditorMsg::EnvName(0, "A=B".into()));
    let Err(SaveError::Invalid(errs)) = ed.save(&mut store, &file()) else {
        panic!("refused")
    };
    assert_eq!(
        errs,
        vec![ValidationError::EnvName {
            profile: "zsh".into(),
            name: "A=B".into(),
        }]
    );
}

#[test]
fn duplicate_names_block_the_save_and_keep_both_rows() {
    let shell = local("zsh");
    let mut store = ProfileStore {
        profiles: vec![shell.clone()],
    };
    let (mut ed, _) = editor(&store);
    ed.update(EditorMsg::Select(shell.id));
    ed.update(EditorMsg::EnvAdd);
    ed.update(EditorMsg::EnvName(0, "A".into()));
    ed.update(EditorMsg::EnvValue(0, "1".into()));
    ed.update(EditorMsg::EnvAdd);
    ed.update(EditorMsg::EnvName(1, "A".into()));
    ed.update(EditorMsg::EnvValue(1, "2".into()));
    let path = file();
    let Err(SaveError::Invalid(errs)) = ed.save(&mut store, &path) else {
        panic!("refused")
    };
    assert_eq!(
        errs,
        vec![ValidationError::DuplicateEnv {
            profile: "zsh".into(),
            name: "A".into(),
        }],
        "the duplicate row must block the save"
    );
    assert_eq!(
        rows(&ed, shell.id),
        vec![
            ("A".to_owned(), "1".to_owned()),
            ("A".to_owned(), "2".to_owned())
        ],
        "no row is silently lost while the save is refused"
    );
    assert!(!path.exists());
}

#[test]
fn the_duplicate_error_names_the_saved_profile_name() {
    let shell = local("zsh");
    let mut store = ProfileStore {
        profiles: vec![shell.clone()],
    };
    let (mut ed, _) = editor(&store);
    ed.update(EditorMsg::Select(shell.id));
    ed.update(EditorMsg::Name("zsh  ".into()));
    ed.update(EditorMsg::EnvAdd);
    ed.update(EditorMsg::EnvName(0, "A".into()));
    ed.update(EditorMsg::EnvValue(0, "1".into()));
    ed.update(EditorMsg::EnvAdd);
    ed.update(EditorMsg::EnvName(1, "A".into()));
    ed.update(EditorMsg::EnvValue(1, "2".into()));
    let Err(SaveError::Invalid(errs)) = ed.save(&mut store, &file()) else {
        panic!("refused")
    };
    assert_eq!(
        errs,
        vec![ValidationError::DuplicateEnv {
            profile: "zsh".into(),
            name: "A".into(),
        }],
        "the error names the profile as the save writes it, without the trailing spaces"
    );
}

#[test]
fn three_rows_with_one_name_report_once() {
    let shell = local("zsh");
    let mut store = ProfileStore {
        profiles: vec![shell.clone()],
    };
    let (mut ed, _) = editor(&store);
    ed.update(EditorMsg::Select(shell.id));
    for (i, value) in ["1", "2", "3"].into_iter().enumerate() {
        ed.update(EditorMsg::EnvAdd);
        ed.update(EditorMsg::EnvName(i, "A".into()));
        ed.update(EditorMsg::EnvValue(i, value.into()));
    }
    let Err(SaveError::Invalid(errs)) = ed.save(&mut store, &file()) else {
        panic!("refused")
    };
    assert_eq!(
        errs,
        vec![ValidationError::DuplicateEnv {
            profile: "zsh".into(),
            name: "A".into(),
        }],
        "one name clash, reported once"
    );
}

#[test]
fn a_duplicate_does_not_hide_another_problem() {
    let shell = local("zsh");
    let mut store = ProfileStore {
        profiles: vec![shell.clone()],
    };
    let (mut ed, _) = editor(&store);
    ed.update(EditorMsg::Select(shell.id));
    ed.update(EditorMsg::EnvAdd);
    ed.update(EditorMsg::EnvName(0, "A".into()));
    ed.update(EditorMsg::EnvValue(0, "1".into()));
    ed.update(EditorMsg::EnvAdd);
    ed.update(EditorMsg::EnvName(1, "A".into()));
    ed.update(EditorMsg::EnvValue(1, "2".into()));
    ed.update(EditorMsg::EnvAdd);
    ed.update(EditorMsg::EnvName(2, "B=C".into()));
    ed.update(EditorMsg::EnvValue(2, "3".into()));
    let Err(SaveError::Invalid(errs)) = ed.save(&mut store, &file()) else {
        panic!("refused")
    };
    assert_eq!(
        errs,
        vec![
            ValidationError::DuplicateEnv {
                profile: "zsh".into(),
                name: "A".into(),
            },
            ValidationError::EnvName {
                profile: "zsh".into(),
                name: "B=C".into(),
            },
        ],
        "the duplicate row and the bad name are both reported"
    );
}

#[test]
fn names_differing_by_case_follow_the_system_rule() {
    let shell = local("zsh");
    let mut store = ProfileStore {
        profiles: vec![shell.clone()],
    };
    let (mut ed, _) = editor(&store);
    ed.update(EditorMsg::Select(shell.id));
    ed.update(EditorMsg::EnvAdd);
    ed.update(EditorMsg::EnvName(0, "Path".into()));
    ed.update(EditorMsg::EnvValue(0, "1".into()));
    ed.update(EditorMsg::EnvAdd);
    ed.update(EditorMsg::EnvName(1, "PATH".into()));
    ed.update(EditorMsg::EnvValue(1, "2".into()));
    if cfg!(windows) {
        let Err(SaveError::Invalid(errs)) = ed.save(&mut store, &file()) else {
            panic!("refused")
        };
        assert_eq!(
            errs,
            vec![ValidationError::DuplicateEnv {
                profile: "zsh".into(),
                name: "PATH".into(),
            }],
            "one variable on Windows, named as typed in the later row"
        );
    } else {
        ed.save(&mut store, &file()).unwrap();
        assert_eq!(
            saved_env(&store, shell.id),
            env_map(&[("PATH", "2"), ("Path", "1")]),
            "two variables elsewhere"
        );
    }
}

#[test]
fn an_untouched_profile_saves_the_same_table() {
    let shell = local_with_env("zsh", &[("A", "1"), ("B", "x y")]);
    let mut store = ProfileStore {
        profiles: vec![shell.clone()],
    };
    let expected = saved_env(&store, shell.id);
    let (mut ed, _) = editor(&store);
    ed.update(EditorMsg::Select(shell.id));
    ed.update(EditorMsg::Name("zsh2".into()));
    ed.save(&mut store, &file()).unwrap();
    assert_eq!(store.get(shell.id).unwrap().name, "zsh2");
    assert_eq!(
        saved_env(&store, shell.id),
        expected,
        "the env table is written unchanged"
    );
}

#[test]
fn stale_row_indices_change_nothing() {
    let shell = local_with_env("zsh", &[("A", "1")]);
    let store = ProfileStore {
        profiles: vec![shell.clone()],
    };
    let (mut ed, _) = editor(&store);
    ed.update(EditorMsg::Select(shell.id));
    ed.update(EditorMsg::EnvRemove(5));
    ed.update(EditorMsg::EnvName(5, "x".into()));
    ed.update(EditorMsg::EnvValue(5, "x".into()));
    assert!(!ed.dirty);
    assert_eq!(rows(&ed, shell.id), vec![("A".to_owned(), "1".to_owned())]);
}

#[test]
fn edits_mark_the_draft_changed_and_same_text_does_not() {
    let shell = local_with_env("zsh", &[("A", "1")]);
    let store = ProfileStore {
        profiles: vec![shell.clone()],
    };
    let (mut ed, _) = editor(&store);
    ed.update(EditorMsg::Select(shell.id));
    ed.update(EditorMsg::EnvValue(0, "1".into()));
    assert!(!ed.dirty, "setting the same text is not a change");
    ed.update(EditorMsg::EnvValue(0, "2".into()));
    assert!(ed.dirty);
}

#[test]
fn adding_and_removing_rows_mark_the_draft_changed() {
    let shell = local_with_env("zsh", &[("A", "1")]);
    let store = ProfileStore {
        profiles: vec![shell.clone()],
    };
    let (mut ed, _) = editor(&store);
    ed.update(EditorMsg::Select(shell.id));
    ed.update(EditorMsg::EnvAdd);
    assert!(ed.dirty, "adding a row is a change");
    let (mut ed, _) = editor(&store);
    ed.update(EditorMsg::Select(shell.id));
    ed.update(EditorMsg::EnvRemove(0));
    assert!(ed.dirty, "removing a row is a change");
}

#[test]
fn a_read_only_editor_ignores_env_edits() {
    let shell = local("zsh");
    let store = ProfileStore {
        profiles: vec![shell.clone()],
    };
    let err = ConfigError {
        path: "/tmp/profiles.toml".into(),
        line: Some(3),
        message: "expected `=`".into(),
    };
    let mut ed = EditorState::new(&store, Arc::new(MemoryStore::new()), Some(err));
    ed.update(EditorMsg::Select(shell.id));
    ed.update(EditorMsg::EnvAdd);
    ed.update(EditorMsg::EnvName(0, "A".into()));
    ed.update(EditorMsg::EnvValue(0, "1".into()));
    ed.update(EditorMsg::EnvRemove(0));
    assert!(rows(&ed, shell.id).is_empty());
    assert!(!ed.dirty);
}

#[test]
fn ssh_drafts_ignore_env_messages() {
    let web = ssh("web", "10.0.0.5", vec![]);
    let store = ProfileStore {
        profiles: vec![web.clone()],
    };
    let (mut ed, _) = editor(&store);
    ed.update(EditorMsg::Select(web.id));
    ed.update(EditorMsg::EnvAdd);
    assert!(!ed.dirty);
}
