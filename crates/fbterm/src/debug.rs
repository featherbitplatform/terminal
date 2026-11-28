//! Debug-build aids that set up a scene at startup (see the list in `main.rs`).

use std::path::PathBuf;

use fbterm_config::ProfileId;
use fbterm_secrets::SecretKind;
use iced::Task;

use crate::app::{App, Delivered, Message, debug_env};
use crate::editor::EditorMsg;
use crate::layout::{Axis, Layout};
use crate::output_log::LogMsg;
use crate::prompts::{Ask, Dialog};
use crate::tabs::Pane;

/// Each join: the axis and the index of the name joined to everything before it.
type Joins = Vec<(Axis, usize)>;

/// Parses an `FBTERM_SPLITS` layout: profile names joined by `|` (side by side) and `/`
/// (stacked), binding left to right with equal halves: `A|B/C` is `A` beside `B`, both above
/// `C`. Returns the names in reading order and a tree over their indices.
fn parse_splits(spec: &str) -> Option<(Vec<String>, Joins)> {
    let mut names = Vec::new();
    let mut joins = Vec::new();
    let mut axis = None;
    let mut name = String::new();
    for c in spec.chars().chain(std::iter::once('\0')) {
        let next = match c {
            '|' => Some(Axis::Row),
            '/' => Some(Axis::Column),
            '\0' => None,
            _ => {
                name.push(c);
                continue;
            }
        };
        let n = name.trim().to_string();
        if n.is_empty() {
            return None;
        }
        names.push(n);
        name.clear();
        if let Some(a) = axis {
            joins.push((a, names.len() - 1));
        }
        axis = next;
    }
    Some((names, joins))
}

impl App {
    /// `FBTERM_OPEN_TABS=name,name` (debug aid): extra tabs opened in the first window at
    /// startup, by profile name. Such runs do not save the session (`state_saving_enabled`).
    pub(crate) fn open_debug_tabs(&mut self) -> Task<Message> {
        let Some(list) = debug_env("FBTERM_OPEN_TABS") else {
            return Task::none();
        };
        let list = list.to_string_lossy().into_owned();
        let Some(&wid) = self.windows.keys().next() else {
            return Task::none();
        };
        let ids: Vec<ProfileId> = list
            .split(',')
            .filter_map(|n| self.profiles.profiles.iter().find(|p| p.name == n.trim()))
            .map(|p| p.id)
            .collect();
        let tasks: Vec<_> = ids.into_iter().map(|id| self.open_tab(wid, id)).collect();
        // They open in the background; the first tab stays active.
        if let Some(w) = self.windows.get_mut(&wid) {
            w.active = 0;
        }
        Task::batch(tasks)
    }

    /// `FBTERM_SPLITS=<layout>` (debug aid): the first tab of the first window replaced by
    /// panes of these profiles (by name) in this layout (see `parse_splits`), for screenshots.
    pub(crate) fn open_debug_splits(&mut self) -> Task<Message> {
        let Some(spec) = debug_env("FBTERM_SPLITS") else {
            return Task::none();
        };
        let Some((names, joins)) = parse_splits(&spec.to_string_lossy()) else {
            tracing::warn!("FBTERM_SPLITS: not a layout");
            return Task::none();
        };
        let Some(panes) = names
            .iter()
            .map(|n| self.profiles.profiles.iter().find(|p| p.name == *n))
            .map(|p| p.map(Pane::for_profile))
            .collect::<Option<Vec<Pane>>>()
        else {
            tracing::warn!("FBTERM_SPLITS: unknown profile name");
            return Task::none();
        };
        let Some(&wid) = self.windows.keys().next() else {
            return Task::none();
        };
        let ids: Vec<_> = panes.iter().map(|p| p.id).collect();
        let mut layout = Layout::Pane(ids[0]);
        for (axis, i) in joins {
            layout = Layout::Split {
                axis,
                ratio: 0.5,
                first: Box::new(layout),
                second: Box::new(Layout::Pane(ids[i])),
            };
        }
        let Some(tab) = self.windows.get_mut(&wid).and_then(|w| w.tabs.first_mut()) else {
            return Task::none();
        };
        tab.layout = layout;
        tab.panes = panes;
        tab.focused = ids[0];
        tab.maximized = None;
        tab.recent = vec![ids[0]];
        let tasks: Vec<_> = ids.into_iter().map(|id| self.start(wid, id)).collect();
        Task::batch(tasks)
    }

    /// `FBTERM_PALETTE_QUERY=text` (debug aid): the palette open and pre-filled in the first window.
    pub(crate) fn open_debug_palette(&mut self) -> Task<Message> {
        let Some(query) = debug_env("FBTERM_PALETTE_QUERY") else {
            return Task::none();
        };
        match self.windows.keys().next().copied() {
            Some(wid) => self.open_palette(wid, query.to_string_lossy().into_owned()),
            None => Task::none(),
        }
    }

    /// `FBTERM_OPEN_EDITOR=<profile name>` (debug aid): open the editor at startup with that
    /// profile selected (any other value selects the first).
    pub(crate) fn open_debug_editor(&mut self) -> Task<Message> {
        let Some(name) = debug_env("FBTERM_OPEN_EDITOR") else {
            return Task::none();
        };
        let task = self.open_editor();
        let name = name.to_string_lossy().into_owned();
        if let Some(p) = self.profiles.profiles.iter().find(|p| p.name == name)
            && let Some((_, ed)) = &mut self.editor
        {
            ed.update(EditorMsg::Select(p.id));
        }
        task
    }

    /// `FBTERM_OPEN_SETTINGS=1` (debug aid): open the Settings tab at startup.
    pub(crate) fn open_debug_settings(&mut self) -> Task<Message> {
        let Some(value) = debug_env("FBTERM_OPEN_SETTINGS") else {
            return Task::none();
        };
        let open = self.open_settings();
        let page = self.settings_win.as_ref().map(|(_, s)| s.page.clone());
        match page {
            // `secrets`: scrolled down to the Saved secrets section once it is laid out.
            Some(page) if value == "secrets" => open.chain(
                Task::perform(
                    async { tokio::time::sleep(std::time::Duration::from_millis(400)).await },
                    |()| (),
                )
                .then(move |()| {
                    iced::widget::operation::scroll_to(
                        page.clone(),
                        iced::widget::operation::AbsoluteOffset { x: 0.0, y: 470.0 },
                    )
                }),
            ),
            _ => open,
        }
    }

    /// `FBTERM_DEMO_VAULT=1` (debug aid, with `FBTERM_SECRETS=memory` only): make the
    /// in-memory backend's vault in its temporary folder (main password `demo`) at startup,
    /// on the blocking pool, so Settings shows `Reset vault`. A screenshot waits for it.
    pub(crate) fn open_debug_vault(&mut self) -> Task<Message> {
        if debug_env("FBTERM_DEMO_VAULT").is_none() || !self.backend.is_in_memory() {
            return Task::none();
        }
        self.vault.demo_pending = true;
        let backend = self.backend.clone();
        self.run_blocking(
            move || {
                if let Err(e) = fbterm_secrets::SecretStore::create_vault(backend.as_ref(), "demo")
                {
                    tracing::warn!(error = %e, "demo vault not made");
                }
            },
            |_| (),
            |()| Message::Vault(crate::saved_secrets::VaultMsg::DemoReady),
        )
    }

    /// `FBTERM_OPEN_SCHEMES=1` (debug aid): open the Color schemes tab in the first window at
    /// startup; any other value selects the scheme of that name. With `FBTERM_DEMO_GALLERY=1`,
    /// the tab shows its gallery with a sample catalog (one theme to install, one installed, one
    /// with an update, one withdrawn, and a worst-case row with a very long name and credit),
    /// never fetched. With a non-empty `FBTERM_CONFIG_DIR` as well, the installed ones are written to
    /// that folder's `schemes/` first; without it nothing is written and every row offers
    /// Install. `FBTERM_DEMO_GALLERY=question` also asks about updating the sample theme
    /// `Meadow` as edited on this machine (with `FBTERM_CONFIG_DIR`, its installed copy is
    /// written edited and the gallery's own Update raises the question).
    pub(crate) fn open_debug_schemes(&mut self) -> Task<Message> {
        let Some(value) = debug_env("FBTERM_OPEN_SCHEMES") else {
            return Task::none();
        };
        let demo = debug_env("FBTERM_DEMO_GALLERY");
        let question = demo.as_deref().is_some_and(|v| v == "question");
        // Installed copies only in a config folder chosen for the run, never the real one.
        let own_dir = std::env::var_os("FBTERM_CONFIG_DIR").is_some_and(|d| !d.is_empty());
        let mut task = Task::none();
        if demo.is_some() {
            let (catalog, installed) = crate::schemes_window::gallery::demo_catalog();
            if own_dir {
                let dir = self.paths.schemes();
                for mut s in installed {
                    if question && s.id == "gallery-meadow" {
                        // Edited here: its colors no longer match what the gallery installed.
                        s.colors.background.r ^= 0x08;
                    }
                    if let Err(e) = fbterm_config::schemes::save_user(&dir, &s) {
                        tracing::warn!(error = %e, "demo gallery scheme not written");
                    }
                }
                task = self.reload_schemes();
            }
            self.gallery_catalog = Some(catalog);
        }
        let value = value.to_string_lossy();
        let select = self
            .schemes
            .all()
            .iter()
            .find(|s| s.name == value)
            .map(|s| s.id.clone());
        let mut task = task.chain(self.open_schemes(select));
        if demo.is_some()
            && let Some((_, state)) = &mut self.schemes_win
        {
            state.showing_gallery = true;
            if question && !own_dir {
                // Nothing installed to edit: show the question as it would read.
                state.pending_update = Some("meadow".into());
            }
        }
        if question && own_dir {
            task = task.chain(
                self.schemes_msg(crate::schemes_window::SchemesMsg::Update("meadow".into())),
            );
        }
        task
    }

    /// `FBTERM_OPEN_WELCOME=1` (debug aid): open the Welcome tab at startup, due or not.
    pub(crate) fn open_debug_welcome(&mut self) -> Task<Message> {
        if debug_env("FBTERM_OPEN_WELCOME").is_none() {
            return Task::none();
        }
        self.ask_welcome = false;
        self.show_page(crate::tabs::Page::Welcome).1
    }

    /// `FBTERM_OPEN_TUNNELS=1` (debug aid): open the first window's tunnels panel at startup.
    pub(crate) fn open_debug_tunnels(&mut self) -> Task<Message> {
        self.debug_tunnels(debug_env("FBTERM_OPEN_TUNNELS").is_some())
    }

    /// [`App::open_debug_tunnels`] when `on`.
    pub(crate) fn debug_tunnels(&mut self, on: bool) -> Task<Message> {
        match self.windows.keys().next().copied() {
            Some(wid) if on => self.open_tunnels_panel(wid),
            _ => Task::none(),
        }
    }

    /// `FBTERM_OPEN_ARCHIVE=export|import` (debug aid): open the export and import window at
    /// startup in that mode. With `FBTERM_DEMO_ARCHIVE=1`, export starts with the profiles
    /// others jump through unchecked (so they show as included for jump hosts) and key files
    /// on; import shows a sample archive built in memory against the current profiles (never
    /// read from disk), with its key folder in the temporary folder, so pressing Import writes
    /// only there and to the config folder in use.
    pub(crate) fn open_debug_archive(&mut self) -> Task<Message> {
        use crate::archive_window::ArchiveMode;
        let Some(value) = debug_env("FBTERM_OPEN_ARCHIVE") else {
            return Task::none();
        };
        let mode = if value == "import" {
            ArchiveMode::Import
        } else {
            ArchiveMode::Export
        };
        let task = self.open_archive(mode);
        if debug_env("FBTERM_DEMO_ARCHIVE").is_some() {
            self.demo_archive(mode);
        }
        task
    }

    fn demo_archive(&mut self, mode: crate::archive_window::ArchiveMode) {
        use crate::archive_window::ArchiveMode;
        let profiles = self.profiles.clone();
        let schemes = self.schemes.clone();
        let Some((_, state)) = &mut self.archive_win else {
            return;
        };
        match mode {
            ArchiveMode::Export => {
                for p in &profiles.profiles {
                    if let fbterm_config::ProfileKind::Ssh(s) = &p.kind {
                        state.export.unchecked.extend(s.jump.iter().copied());
                    }
                }
                // Key files on, so a missing one shows in the warnings.
                state.export.include_keys = true;
                self.refresh_export_preview();
            }
            ArchiveMode::Import => {
                let archive = crate::archive_window::demo_archive(&profiles);
                match crate::archive_import::plan(&profiles, &archive, &schemes) {
                    Ok(plan) => {
                        state.import.file = Some(std::env::temp_dir().join(
                            crate::archive_window::default_file_name(
                                chrono::Local::now().date_naive(),
                            ),
                        ));
                        state.import.key_dir = Some(std::env::temp_dir().join("fbterm-demo-keys"));
                        state.import.opened = Some(crate::archive_window::Opened { archive, plan });
                    }
                    Err(e) => state.import.problem = Some(e),
                }
            }
        }
    }

    /// `FBTERM_DEMO_FILES=<folder>:<item>,<item>,...` (debug aid): the first window's file
    /// panel open, serving this sample listing for every SSH pane (connected or not) and every
    /// folder without touching the network, with a sample transfer queue (a running and a
    /// finished download and a failed upload); see [`crate::file_panel::Demo::parse`]. With
    /// `FBTERM_DEMO_UPLOAD=<name>,<name>` those names are uploaded into the first listing
    /// shown, which raises the clash dialog for names the listing has.
    pub(crate) fn open_debug_files(&mut self) -> Task<Message> {
        let Some(spec) = debug_env("FBTERM_DEMO_FILES") else {
            return Task::none();
        };
        let demo = crate::file_panel::Demo::parse(&spec.to_string_lossy());
        let rows = || demo.sample_rows();
        self.file_panels.demo = true;
        if let Some(&wid) = self.windows.keys().next() {
            self.close_tunnels_panel(wid);
            self.file_panels.show(wid);
            if let Some(names) = debug_env("FBTERM_DEMO_UPLOAD") {
                let paths = names
                    .to_string_lossy()
                    .split(',')
                    .map(str::trim)
                    .filter(|n| !n.is_empty())
                    .map(std::path::PathBuf::from)
                    .collect();
                self.file_panels.demo_upload = Some((wid, paths));
            }
        }
        self.file_panel_work.backend = std::sync::Arc::new(crate::file_panel::Demo {
            home: demo.home.clone(),
            entries: demo.entries.clone(),
        });
        self.sync_file_panels();
        // Every session opened for the demo shows a sample transfer queue.
        for panel in self.file_panels.by_profile.values_mut() {
            panel.transfers.extend(rows());
        }
        Task::none()
    }

    /// `FBTERM_FIND=<text>` / `FBTERM_FIND_ALL=<text>` (debug aids): the find bar of the first
    /// window's active tab, or the find-in-all-tabs box, open with that query once the tabs
    /// have had a second to print something.
    pub(crate) fn open_debug_find(&mut self) -> Task<Message> {
        let tasks = [("FBTERM_FIND", false), ("FBTERM_FIND_ALL", true)]
            .into_iter()
            .filter_map(|(name, all)| {
                let query = debug_env(name)?.to_string_lossy().into_owned();
                Some(Task::perform(
                    async { tokio::time::sleep(std::time::Duration::from_millis(900)).await },
                    move |()| Message::DebugFind {
                        all,
                        query: query.clone(),
                    },
                ))
            });
        Task::batch(tasks)
    }

    /// `FBTERM_DEMO_RENAME=<text>` (debug aid): the rename field on the first window's active
    /// tab, holding that text, once the tabs are up (for screenshots).
    pub(crate) fn open_debug_rename(&mut self) -> Task<Message> {
        let Some(text) = debug_env("FBTERM_DEMO_RENAME") else {
            return Task::none();
        };
        let text = text.to_string_lossy().into_owned();
        Task::perform(
            async { tokio::time::sleep(std::time::Duration::from_millis(900)).await },
            move |()| Message::DebugRename(text.clone()),
        )
    }

    pub(crate) fn debug_rename(&mut self, text: String) -> Task<Message> {
        let Some(&wid) = self.windows.keys().next() else {
            return Task::none();
        };
        let start = self.rename_active_tab(wid);
        let _ = self.rename_msg(crate::tab_rename::RenameMsg::Edit(text));
        start
    }

    pub(crate) fn debug_find(&mut self, all: bool, query: String) -> Task<Message> {
        let Some(&wid) = self.windows.keys().next() else {
            return Task::none();
        };
        if all {
            return self.open_find_all(wid, query);
        }
        // Open, then type: the field ends with the cursor after the query.
        let _ = self.find(wid, crate::find::FindMsg::Open);
        let search = self.find(wid, crate::find::FindMsg::Query(query));
        let input = self
            .windows
            .get(&wid)
            .and_then(|w| w.active_tab())
            .and_then(|t| t.focused_pane().find.as_ref())
            .map(|bar| bar.input.clone());
        let focus = input.map_or(Task::none(), |id| {
            iced::widget::operation::focus(id.clone())
                .chain(iced::widget::operation::move_cursor_to_end(id))
        });
        Task::batch([search, focus])
    }

    /// `FBTERM_DEMO_LOG=<path>` (debug aid): start logging a window's active tab's focused pane
    /// to that file about a second after startup (for screenshots): the first window with such a
    /// pane, lowest window id first, so a window whose active tab is a page tab or still dialing
    /// is passed over for the next one. The Save dialog is answered by this aid itself, so no
    /// dialog opens; while no window has a pane ready it waits, retrying, and gives up rather
    /// than hang a screenshot.
    pub(crate) fn open_debug_log(&mut self) -> Task<Message> {
        let Some(path) = debug_env("FBTERM_DEMO_LOG") else {
            return Task::none();
        };
        self.demo_log_pending = true;
        let path = PathBuf::from(path);
        Task::perform(
            async { tokio::time::sleep(std::time::Duration::from_millis(900)).await },
            move |()| Message::DebugLog {
                path: path.clone(),
                left: 8,
            },
        )
    }

    pub(crate) fn debug_log(&mut self, path: PathBuf, left: u8) -> Task<Message> {
        let ready = self.windows.iter().find_map(|(wid, w)| {
            let pane = w.active_tab()?.focused_pane();
            let terminal = pane.terminal()?.clone();
            Some((*wid, pane.id, terminal))
        });
        let Some((wid, pane, terminal)) = ready else {
            if left > 1 {
                return Task::perform(
                    async { tokio::time::sleep(std::time::Duration::from_millis(400)).await },
                    move |()| Message::DebugLog {
                        path: path.clone(),
                        left: left - 1,
                    },
                );
            }
            self.demo_log_pending = false;
            tracing::warn!("FBTERM_DEMO_LOG: no pane was up to log");
            return Task::none();
        };
        // Answer the Save dialog this aid skipped: the file work starts on the blocking
        // pool, as the answer of a real dialog does. The aid stops waiting for its pane at
        // the `Started` message this answer produces, with the log's real state (see
        // `App::log_msg`).
        self.log_msg(LogMsg::Chosen {
            window: wid,
            pane,
            terminal: Delivered::new(terminal),
            path: Some(path),
        })
    }

    /// `FBTERM_DEMO_PROMPT=hostkey|password|keyfile|changed|unlock|setpassword` (debug aid): show a sample dialog in the
    /// first window. Nothing waits for its answer.
    pub(crate) fn open_debug_prompt(&mut self) -> Task<Message> {
        let Some(kind) = debug_env("FBTERM_DEMO_PROMPT") else {
            return Task::none();
        };
        let Some(&w) = self.windows.keys().next() else {
            return Task::none();
        };
        let dialog = match kind.to_string_lossy().as_ref() {
            "hostkey" => Ask::HostKey {
                host: "127.0.0.1".into(),
                port: 2222,
                fingerprint: "SHA256:uNiVztksCsDhcc0u9e8BujQXVUpKZIDTMczCvj3tD2s".into(),
                reply: tokio::sync::oneshot::channel().0,
            },
            "password" => Ask::Secret {
                profile: "bastion".into(),
                kind: SecretKind::Password,
                retry: true,
                reply: tokio::sync::oneshot::channel().0,
            },
            "keyfile" => Ask::KeyFile {
                profile: "bastion".into(),
                reply: tokio::sync::oneshot::channel().0,
            },
            // The main password dialogs, as a connect and Settings show them.
            // `setpassword` would really move secrets: only over the in-memory backend.
            "setpassword" if !self.backend.is_in_memory() => {
                tracing::warn!("FBTERM_DEMO_PROMPT=setpassword needs FBTERM_SECRETS=memory");
                return Task::none();
            }
            "unlock" | "setpassword" => {
                let (kind, purpose) = if kind == "unlock" {
                    (
                        crate::saved_secrets::Kind::Unlock,
                        crate::saved_secrets::Purpose::Connect,
                    )
                } else {
                    (
                        crate::saved_secrets::Kind::Set,
                        crate::saved_secrets::Purpose::Switch(fbterm_config::SecretStorage::Vault),
                    )
                };
                return self.open_vault_dialog(w, kind, purpose);
            }
            "changed" => {
                self.prompts.push(
                    w,
                    None,
                    Dialog::Changed {
                        host: "127.0.0.1".into(),
                        port: 2222,
                    },
                );
                return Task::none();
            }
            other => {
                tracing::warn!(%other, "unknown FBTERM_DEMO_PROMPT");
                return Task::none();
            }
        };
        self.prompts.ask(w, u64::MAX, dialog);
        self.focus_prompt(w)
    }
}

#[cfg(test)]
mod tests {
    use super::parse_splits;
    use crate::layout::Axis;

    #[test]
    fn splits_bind_left_to_right() {
        let (names, joins) = parse_splits("A|B / C").unwrap();
        assert_eq!(names, ["A", "B", "C"]);
        assert_eq!(joins, [(Axis::Row, 1), (Axis::Column, 2)]);
        assert_eq!(parse_splits("solo").unwrap().1, []);
        assert!(parse_splits("A||B").is_none());
        assert!(parse_splits("A|").is_none());
    }
}
