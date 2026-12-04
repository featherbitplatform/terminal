# Environment variables in the profile editor - short design

Status: approved 2026-12-04.

## Problem
A local profile's `env` table (extra environment variables for its shell) can only be set by editing `profiles.toml` by hand. The profile editor keeps the table through a save but neither shows nor changes it. The owner wants to see, for each profile, what is configured there, and to change values, delete variables and add new ones from the Profiles tab.

## Goals and non-goals
- Goal: everything `env` can hold is visible and editable in the editor; a save writes the same `env` table the file format already has. No format change.
- Non-goal: environment variables for SSH profiles. `SshProfile` has no `env` field, and sending variables to a remote host is a separate feature. The owner's direction (2026-12-04) is a post-login script on SSH profiles, which could do the exports; that gets its own design.
- Non-goal: storing values as secrets. `env` stays plain text in `profiles.toml`.
- Anti-goal: an edit in the GUI must never lose or reorder-away a variable the user did not touch, and a profile opened and saved without touching the section must write the same table as before.

## Approaches
1. A list of name/value rows with add and remove (chosen): one row per variable, modelled on the tunnels list of SSH profiles. Values may hold spaces and `=`, and a problem can be shown on the row that has it.
2. One multi-line `KEY=value` text box: less code, but it needs a parser with quoting rules, cannot mark the bad line, and hides which variables exist at a glance. Dropped.
3. A separate dialog opened from a button: an extra step for a list that is usually short. Dropped.

## Design
- A section `Environment` on local profiles, below `Working directory`:

  ```
  Environment
    [ EDITOR      ] [ nvim     ] [x]
    [ AWS_PROFILE ] [ staging  ] [x]
    [+ Add variable]
  ```

  Name and value are text fields in Geist Mono (they are real values); the remove button and `Add variable` use the same controls and icons as the tunnels list. With no variables the section shows only `Add variable`.
- Under the section, one muted line: `Saved as plain text in profiles.toml. Do not put passwords or tokens here.`
- The draft holds the rows as an ordered list of (name, value), filled from the profile's `env` in its stored order (sorted by name). Rows keep their position while the user edits; `Add variable` appends an empty row and focuses nothing else. After a save and reload the rows are again sorted by name.
- Every row edit, add or remove marks the draft as changed, like any other field (so Save, Discard and the unsaved-changes guards behave as they do today).
- On save:
  - a row whose name and value are both empty is dropped;
  - a row with a value but an empty name, a name containing `=` or a NUL character, a value containing a NUL character, or a name used by an earlier row (compared ignoring ASCII case on Windows, where `Path` and `PATH` are one variable and the PTY library keeps only one; exactly elsewhere), refuses the save, with the editor's usual problem line naming the profile and the variable in the wording of the existing problems (`profile "zsh" has a variable without a name`, `variable "A=B" of profile "zsh" cannot contain "=" or a NUL character`, `profile "zsh" has two variables named "PATH"`);
  - names are used exactly as typed (no trimming of inner characters, no case folding); leading and trailing whitespace of a name the user typed is trimmed, while a name loaded from the file and not retyped is written back exactly as it was (review ruling, 2026-12-04: an untouched row must never be renamed); a value is kept exactly.
- Hand-edited files: the profile store's validation gains the same name rule (empty name, `=`, NUL), so a bad name written by hand is reported instead of failing at spawn. Builder's call, not the owner's.
- Duplicating a profile copies its variables (it already copies the profile); shared export archives leave local profiles out as today, so nothing changes there.
- Running tabs are not touched: variables apply to sessions started after the save, as today.
- Shells: variables are set on the child process, so they reach every shell the same way (`$NAME`, `$env:NAME` in PowerShell, `%NAME%` in cmd). Nothing shell-specific is built.
- Docs: `website/docs/profiles.mdx` says the editor's `Environment` section edits `env`, with the plain-text warning, that names ignore case on Windows, that a shell's own startup files run afterwards and can override a variable, and that a WSL profile passes a variable on only when `WSLENV` lists it.
- Tests: editor tests for showing existing variables, add, edit name, edit value, remove, each refusal, dropping blank rows, and an untouched profile saving the identical table; a store test for the name rule.

## Left to the builder
- Message and type names, where the duplicate-name check lives (the draft, since the saved table cannot hold duplicates), and column widths within the editor's existing minimum width (770).
