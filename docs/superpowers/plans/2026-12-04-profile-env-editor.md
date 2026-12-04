# Profile Environment Editor Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A local profile's `env` table is shown in the profile editor as name/value rows that can be edited, removed and added, and bad names are refused on save.

**Architecture:** `fbterm-config` gains the name rules as `ValidationError` variants checked by `ProfileStore::validate` (so hand-edited files are covered too) and one helper that says whether two names are the same variable on this system. The editor's `LocalDraft` holds the variables as an ordered list of rows instead of a map; a new `editor/env.rs` edits the rows and reports duplicate rows, and a new `editor/env_view.rs` draws the section. The file format does not change.

**Tech Stack:** Rust, iced (existing editor widgets), serde/TOML (unchanged).

**Spec:** `docs/superpowers/specs/2026-12-04-profile-env-editor-design.md`

## Global Constraints

- Branch `feature/profile-env-editor`. Conventional Commits. No `Co-Authored-By` trailer, no attribution or session lines.
- Never name or compare to another terminal application in code, comments, docs or commit messages.
- No emoji and no em-dashes in product copy or docs.
- Code builds and tests on macOS, Linux and Windows; anything used only under one `cfg` is gated with the same `cfg` (Windows clippy fails on unused items).
- `profiles.toml` format is unchanged: `env` stays a table of strings on local profiles. SSH profiles get nothing.
- A profile opened and saved without touching the section writes the identical `env` table.
- Gate before each commit: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`.
- Exact copy: section title `Environment`; button `Add variable`; hint `Saved as plain text in profiles.toml. Do not put passwords or tokens here.`; placeholders `NAME` and `value`.

## Review Focus

1. Two rows with the same name: the save is refused and no row is silently lost (the saved map cannot hold both). Test in Task 2.
2. `Path` and `PATH` on Windows are one variable; elsewhere they are two. Tests in Task 1 (helper, both modes) and Task 2.
3. A value containing spaces, `=` or quotes is kept byte for byte through edit, save and reload. Test in Task 2.
4. A row left completely blank (the user pressed `Add variable` and typed nothing) never blocks a save and never writes an empty name. Test in Task 2.
5. An index from a stale message (remove or edit of a row that no longer exists) changes nothing and does not panic. Test in Task 2.

---

### Task 1: Name rules in fbterm-config

**Files:**
- Modify: `crates/fbterm-config/src/store.rs` (`ValidationError`, its `Display`, `ProfileStore::validate`)
- Modify: `crates/fbterm-config/src/profile.rs` (the helpers) and `crates/fbterm-config/src/lib.rs` (re-export, next to the other profile exports)
- Test: `crates/fbterm-config/tests/config.rs`

**Interfaces:**
- Produces, in `profile.rs`, re-exported from the crate root:
  - `pub fn env_names_clash(a: &str, b: &str) -> bool`: `same_env_name(a, b, cfg!(windows))`.
  - `pub fn same_env_name(a: &str, b: &str, ignore_case: bool) -> bool`: equal, or equal ignoring ASCII case when `ignore_case`.
  - `pub fn env_name_problem(name: &str) -> Option<EnvNameProblem>` with `pub enum EnvNameProblem { Empty, Forbidden }`: `Empty` when `name.trim()` is empty, `Forbidden` when it contains `=` or `\0`.
- Produces, in `ValidationError` (all `profile` and `name` are `String`):
  - `EmptyEnvName { profile }` displays `profile "zsh" has a variable without a name`
  - `EnvName { profile, name }` displays `variable "A=B" of profile "zsh" cannot contain "=" or a NUL character`
  - `EnvValue { profile, name }` displays `variable "A" of profile "zsh" has a NUL character in its value`
  - `DuplicateEnv { profile, name }` displays `profile "zsh" has two variables named "PATH"`
  (use `{name:?}` / `{profile:?}` like the existing arms.)

- [ ] **Step 1: Write the failing tests** in `tests/config.rs`, using that file's existing profile helpers (see the test near line 1190 that inserts into `l.env`):

```rust
#[test]
fn env_names_compare_by_system_rule() {
    assert!(same_env_name("PATH", "PATH", false));
    assert!(!same_env_name("Path", "PATH", false));
    assert!(same_env_name("Path", "PATH", true));
    assert!(!same_env_name("PATH", "PATHS", true));
    assert_eq!(env_names_clash("Path", "PATH"), cfg!(windows));
}

#[test]
fn env_name_rules() {
    assert_eq!(env_name_problem(""), Some(EnvNameProblem::Empty));
    assert_eq!(env_name_problem("  "), Some(EnvNameProblem::Empty));
    assert_eq!(env_name_problem("A=B"), Some(EnvNameProblem::Forbidden));
    assert_eq!(env_name_problem("A\0"), Some(EnvNameProblem::Forbidden));
    assert_eq!(env_name_problem("EDITOR"), None);
    assert_eq!(env_name_problem("my var"), None);
}

#[test]
fn bad_env_names_and_values_are_validation_errors() {
    // a local profile "zsh" with env { "": "x", "A=B": "1", "OK": "a\0b", "FINE": "a=b c" }
    // validate() == [EmptyEnvName{profile:"zsh"}, EnvName{profile:"zsh",name:"A=B"},
    //                EnvValue{profile:"zsh",name:"OK"}]   (map order: "", "A=B", "FINE", "OK")
}

#[test]
fn env_names_differing_only_by_case_are_duplicates_on_windows_only() {
    // env { "PATH": "a", "Path": "b" }
    // cfg!(windows): validate() == [DuplicateEnv{profile:"zsh", name:"Path"}]; else empty
}

#[test]
fn a_plain_env_table_validates() {
    // env { "EDITOR": "nvim", "LANG": "en_US.UTF-8" } -> validate().is_empty()
}
```

Write the three commented tests out in full with `assert_eq!`.

- [ ] **Step 2: Run** `cargo test -p fbterm-config --test config env_` and see them fail to compile (names missing).

- [ ] **Step 3: Implement.** Add the helpers and variants. In `ProfileStore::validate`, check a local profile's `env` before the existing `let ProfileKind::Ssh(ssh) = &p.kind else { continue; }` (turn that into a `match` or check local first): for each `(name, value)` in map order push `EmptyEnvName` or `EnvName` from `env_name_problem`, else `EnvValue` when the value contains `\0`; then push one `DuplicateEnv` (naming the later key) for each key that `env_names_clash` with an earlier key.

- [ ] **Step 4: Run** the three gate commands from Global Constraints; all pass.

- [ ] **Step 5: Commit** `feat(config): validate environment variable names of local profiles`

### Task 2: Environment section in the profile editor

**Files:**
- Create: `crates/fbterm/src/editor/env.rs` (row editing and row checks), `crates/fbterm/src/editor/env_view.rs` (the section), `crates/fbterm/src/editor/env_tests.rs`
- Modify: `crates/fbterm/src/editor/mod.rs` (`EditorMsg`, `LocalDraft`, `Draft::from_profile`, `Draft::to_profile`, `EditorState::prepare`, the edit `match` near the end, the new-local draft near line 776, `mod` lines)
- Modify: `crates/fbterm/src/editor/view.rs` (`form`, local branch near line 437)
- Modify: `website/docs/profiles.mdx`

**Interfaces:**
- Consumes from Task 1: `fbterm_config::{env_names_clash, ValidationError::{EmptyEnvName, EnvName, EnvValue, DuplicateEnv}}`.
- Produces:
  - `EditorMsg::EnvAdd`, `EnvRemove(usize)`, `EnvName(usize, String)`, `EnvValue(usize, String)`.
  - `LocalDraft.env: Vec<EnvRow>` (was `BTreeMap<String, String>`), `pub struct EnvRow { pub name: String, pub value: String }` (`Debug, Clone, PartialEq, Eq, Default`), defined in `env.rs`.
  - `env.rs`: `pub(super) fn edit(rows: &mut Vec<EnvRow>, msg: EditorMsg) -> bool` (returns whether anything changed; an index out of range returns false), `pub(super) fn to_map(rows: &[EnvRow]) -> BTreeMap<String, String>`, `pub(super) fn duplicate_rows(profile: &str, rows: &[EnvRow]) -> Vec<ValidationError>`.
  - `env_view.rs`: `pub(super) fn environment<'a>(t: &'static Tokens, l: &'a LocalDraft, editable: bool) -> Element<'a, Message>`.

Rules the code must follow:
- `from_profile` fills the rows from the map in its order (sorted by name).
- Review ruling (2026-12-04), which overrides the next rule for loaded rows: `EnvRow` also holds `original: Option<String>` (the key as loaded), and `EnvRow::key()` returns the name untrimmed while it still equals `original`, trimmed otherwise; `to_map` and `duplicate_rows` use `key()`, and a loaded row with an unchanged name is never skipped as blank.
- `to_map`: a row whose trimmed name and whose value are both empty is skipped; otherwise key = the name with leading and trailing whitespace trimmed, value exactly as typed. A row with an empty name and a value therefore becomes the key `""`, which Task 1's rule reports.
- `duplicate_rows`: over the rows `to_map` keeps, one `DuplicateEnv { profile, name }` for each trimmed name that `env_names_clash` with an earlier row's trimmed name (name as typed in the later row), each name reported once. Rows with an empty name are not compared.
- `EditorState::prepare`: collect `duplicate_rows` for every local draft and add them to the errors from `store.validate()`; skip a `DuplicateEnv` that is already there (Windows reports case clashes from both). Any error refuses the save exactly as today (`self.errors`, `Err`).
- `edit`: `EnvAdd` appends `EnvRow::default()`; `EnvRemove(i)` removes; `EnvName`/`EnvValue` replace the text; an edit that sets the same text returns false.
- View: mirror `tunnels` and `tunnel_row` in `ssh_view.rs` (lines 307-498) for controls: `section(t, "Environment")` pushed after the `Working directory` field, then per row a `row!` of the name input (`input(t, "NAME", &r.name, true, ..)`, width 220), the value input (`input(t, "value", &r.value, true, ..)`, fill), and the same `ui::ICON_X` ghost remove button; then `ui::text_button(t, "Add variable", .., ui::secondary)`; then the hint line in `UI_FONT` 12.5 `t.text_muted`. `input` takes a `fn(String) -> EditorMsg`, which cannot capture the row index: do what `tunnel_input` does. Read-only editors (`editable == false`) pass no handlers.
- Docs, `website/docs/profiles.mdx`, under the local profiles table: the editor's **Environment** section lists the profile's variables and edits, removes and adds them; values are saved as plain text, so no passwords or tokens; names ignore case on Windows; a shell's own startup files run afterwards and can override a variable; a profile that runs WSL passes a variable on only when `WSLENV` lists it; changes apply to tabs opened after the save. Keep the `env` table row.

- [ ] **Step 1: Write the failing tests** in `env_tests.rs` (`#[cfg(test)] mod env_tests;` in `mod.rs`; reuse `tests.rs` helpers `local`, `editor`, `file` by making them `pub(super)`). Helper `rows(ed, id) -> Vec<(String, String)>` reads the selected local draft. Each test selects the local profile with `EditorMsg::Select(id)` first.

```rust
existing_variables_are_listed_sorted_by_name
    // profile env {B:2, A:1} -> rows == [("A","1"),("B","2")]
add_edit_and_save_a_variable
    // EnvAdd, EnvName(0,"EDITOR"), EnvValue(0,"nvim"), save -> store profile env == {EDITOR: nvim};
    // reload the file from disk: same map
editing_a_value_keeps_other_variables
    // env {A:1,B:2}; EnvValue(1,"3"); save -> {A:1,B:3}
renaming_a_variable_replaces_its_key
    // env {A:1}; EnvName(0,"Z"); save -> {Z:1}
removing_a_variable_deletes_it
    // env {A:1,B:2}; EnvRemove(0); save -> {B:2}
values_are_kept_byte_for_byte
    // EnvValue "  a=b \"c\" d  " -> saved value identical, reloaded identical
names_are_trimmed_on_save
    // EnvName(0,"  A  ") value "1" -> {A:1}
blank_rows_are_dropped_on_save
    // env {A:1}; EnvAdd; EnvAdd; save succeeds -> {A:1}
a_value_without_a_name_blocks_the_save
    // EnvAdd; EnvValue(0,"x") -> Err(SaveError::Invalid([EmptyEnvName{..}])), store and file untouched
an_equals_sign_in_a_name_blocks_the_save
    // EnvName(0,"A=B") -> Invalid([EnvName{name:"A=B",..}])
duplicate_names_block_the_save_and_keep_both_rows
    // rows A=1, A=2 -> Invalid([DuplicateEnv{name:"A",..}]); rows still both there; "duplicate row" message asserted with
    // assert_eq!(.., "the duplicate row must block the save")
names_differing_by_case_follow_the_system_rule
    // rows Path=1, PATH=2 -> cfg!(windows): Invalid([DuplicateEnv{name:"PATH"}]) exactly once; else saved as two keys
an_untouched_profile_saves_the_same_table
    // env {A:1,B:"x y"}; edit only the profile name; save -> env equal to the original map
stale_row_indices_change_nothing
    // env {A:1}; EnvRemove(5), EnvName(5,"x"), EnvValue(5,"x") each leave ed.dirty false and the rows unchanged (EditorState::update returns nothing)
edits_mark_the_draft_changed_and_same_text_does_not
    // however tests.rs observes "unsaved changes" today; EnvValue(0,"1") on value "1" is not a change
a_read_only_editor_ignores_env_edits
    // same setup as read_only_editor_ignores_edits in tests.rs
ssh_drafts_ignore_env_messages
    // EnvAdd on an SSH draft leaves ed.dirty false
```

- [ ] **Step 2: Run** `cargo test -p fbterm editor::env_tests` and see it fail to compile.

- [ ] **Step 3: Implement** `env.rs`, the `mod.rs` changes and `prepare`, per the rules above.

- [ ] **Step 4: Run** `cargo test -p fbterm editor::` ; all pass, including the existing editor, duplicate and archive tests.

- [ ] **Step 5: Implement** `env_view.rs`, call it from `form`, and write the docs paragraph. `cargo run -p fbterm` is not part of this step (the controller checks the screen).

- [ ] **Step 6: Prove the tests.** For each of `duplicate_names_block_the_save_and_keep_both_rows`, `blank_rows_are_dropped_on_save`, `a_value_without_a_name_blocks_the_save`, `values_are_kept_byte_for_byte` and `an_untouched_profile_saves_the_same_table`, save a mutation patch (the smallest change to non-test code that brings the bug back) under the workspace's `mutations/` and include the `prove-test.sh` output in the report.

- [ ] **Step 7: Run** the three gate commands, and `cd website && npm run build`; all pass.

- [ ] **Step 8: Commit** `feat(editor): edit a local profile's environment variables`
