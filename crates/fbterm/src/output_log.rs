//! Per-pane output logging, the app's side: the action, the save dialog, the state saying
//! which panes log to which file, the notice under the tab bar, and what quitting waits for.
//!
//! `fbterm_term`'s `log` module does the writing; this module decides which pane logs where
//! and reports what the writer says. Nothing a program prints starts, stops or redirects a
//! log: only the user's action, tab menu, Settings scrollback change or quit does.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use fbterm_term::{
    ExportFormat, LogEnded, LogError, LogHandle, SharedTerminal, start_log, wait_all_logs,
};
use iced::widget::{button, container, row, text};
use iced::{Alignment, Color, Element, Length, Padding, Task, window};

use crate::app::{App, Delivered, Message};
use crate::export::{ExportNotice, NoticeKind};
use crate::layout::PaneId;
use crate::tabs::Pane;
use crate::theme::{Tokens, UI_FONT};
use crate::ui::{ICON_X, icon};

/// How long a quit waits for every running log to finish its final flush before exiting
/// anyway. This is the one accepted wait on the UI thread, and only at quit (see
/// [`App::finish_logs`]).
pub(crate) const LOG_FLUSH_WAIT: Duration = Duration::from_secs(2);

/// The one file-type filter the log dialog offers: `.txt` (plain) or `.ansi` (colors), the
/// extension of the name deciding the format as in [`fbterm_term::ExportFormat`]. Gzip names
/// [`fbterm_term::start_log`] itself refuses: a compressed live log reads as nothing until it
/// finishes, and a crash would leave a broken file.
pub const LOG_FILTER_LABEL: &str = "Text (.txt, .ansi)";
pub const LOG_FILTER_EXTENSIONS: [&str; 2] = ["txt", "ansi"];

/// The Save dialog's title. Rows that open a dialog carry the ellipsis in their own lists
/// (the palette row, the keyboard settings), as the export rows do.
const DIALOG_TITLE: &str = "Log output to file";

/// What the action and its palette row read while the focused pane logs: pressing it then
/// stops that pane instead of asking for a file.
pub const STOP_LABEL: &str = "Stop logging output";

/// What the log dialog's task and the writer thread report back. [`LogHandle`] and
/// [`LogEnded`] are one-use values that are not `Clone`, so `Message` carries them in a
/// [`Delivered`], exactly as the export messages carry the terminal.
#[derive(Debug, Clone)]
pub enum LogMsg {
    /// The Save dialog closed: where to write, or `None` when it was cancelled.
    Chosen {
        window: window::Id,
        pane: PaneId,
        terminal: Delivered<SharedTerminal>,
        path: Option<PathBuf>,
    },
    /// What [`start_log`] said about starting the pane's log. `Ok` is the running log: its
    /// handle waits on the blocking pool and the writer's report comes back as
    /// [`LogMsg::Ended`].
    Started {
        window: window::Id,
        pane: PaneId,
        /// The chosen file, kept for `output_logs` and for the notice on an error.
        path: PathBuf,
        started: Delivered<Result<LogHandle, String>>,
    },
    /// The writer closed the file, with the error that stopped it, if any.
    Ended {
        pane: PaneId,
        ended: Delivered<LogEnded>,
    },
    /// The `X` on the notice.
    Dismiss,
}

/// A notice under the tab bar about logging, in the shape the export notices use.
fn notice(window: window::Id, kind: NoticeKind, text: String) -> ExportNotice {
    ExportNotice {
        window,
        kind,
        text,
        path: None,
    }
}

/// The file's own name, as a tip or notice calls it; a path with no file name (a root, a
/// trailing `..`) is named by its whole display.
fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into(),
    )
}

/// The tab icon's tooltip: one line per pane of that tab that is logging, in the tab's own
/// pane order (`logs` maps every logging pane to its file and log id). `None` when the tab
/// logs none.
pub(crate) fn tab_log_lines(
    panes: &[Pane],
    logs: &HashMap<PaneId, (PathBuf, u64)>,
) -> Option<String> {
    let lines: Vec<String> = panes
        .iter()
        .filter_map(|pane| {
            logs.get(&pane.id)
                .map(|(path, _)| format!("Logging to {}", file_name(path)))
        })
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// A path as the file it names: the parent folder canonicalized when it can be (a folder that
/// does not exist yet leaves the path as given, and nothing opens at it below), so two names
/// for one file — `a/../out.txt` and `out.txt` — compare the same to the check below.
fn log_key(path: &Path) -> PathBuf {
    let name = path.file_name().map(Path::new);
    match path
        .parent()
        .and_then(|parent| parent.canonicalize().ok())
        .zip(name)
    {
        Some((folder, name)) => folder.join(name),
        None => path.to_path_buf(),
    }
}

/// Whether some pane other than `pane` already logs to `path`'s file. One file holds one
/// running log: a writer has it open, and a second start would truncate what the first is
/// still appending, so the app refuses the second file choice before anything opens.
fn another_log_to(logs: &HashMap<PaneId, (PathBuf, u64)>, pane: PaneId, path: &Path) -> bool {
    let key = log_key(path);
    logs.iter()
        .any(|(other, (logged, _))| *other != pane && log_key(logged) == key)
}

/// The notice text for a start that failed: [`LogError`]'s own words, except for the file
/// that could not be opened: that one has to name the file the dialog chose.
fn start_text(path: &Path, e: &LogError) -> String {
    match e {
        LogError::Io(err) => {
            let name = file_name(path);
            format!("Could not start logging {name}: {err}")
        }
        other => other.to_string(),
    }
}

/// The save dialog: a sheet on the window (`set_parent`), offering one filter whose two
/// extensions decide the format through the name, as the export dialog does.
fn dialog(name: String) -> rfd::AsyncFileDialog {
    rfd::AsyncFileDialog::new()
        .set_title(DIALOG_TITLE)
        .set_file_name(name)
        .add_filter(LOG_FILTER_LABEL, &LOG_FILTER_EXTENSIONS)
}

/// Stands in for the [`App::run_blocking`] start whose job panicked, so the pane is left
/// not logging and the notice says why, instead of the update loop losing the message.
fn start_fallback(e: String) -> Result<LogHandle, String> {
    Err(format!("Could not start logging: {e}"))
}

impl App {
    /// Whether `pane` is logging right now: the source for menus, the tab icon and the
    /// palette row, and the state [`Self::toggle_log`] flips.
    pub(crate) fn pane_logging(&self, pane: PaneId) -> bool {
        self.output_logs.contains_key(&pane)
    }

    /// Turn `pane`'s output log on or off (`None`: the focused pane of `wid`'s active tab;
    /// a given pane is looked up among the window's tabs, so a background tab's menu can
    /// reach its own tab). Logging: end it (the writer flushes the screen rows down to the
    /// cursor, closes the file, and its [`LogMsg::Ended`] removes the pane). Not logging: ask
    /// for a file, then start on the writer thread [`start_log`] sets up. A pane with no
    /// terminal (a page tab's, a never-connected one) is told there is nothing to log; so is
    /// every start while the scrollback setting is 0, which [`start_log`] itself refuses.
    /// What a program prints can never reach this: only the action, the tab menu, the palette
    /// row and (through quit) the app itself do. While a pane's dialog is open another press
    /// does nothing for it, so one pane never queues two files.
    pub(crate) fn toggle_log(
        &mut self,
        wid: Option<window::Id>,
        pane: Option<PaneId>,
    ) -> Task<Message> {
        let Some(wid) = wid else {
            return Task::none();
        };
        // A named pane lives on whichever tab holds it (the tab menu names a pane of its
        // own tab, which may be a background one); no pane means the active tab's focused.
        let Some(tab) = self.windows.get(&wid).and_then(|w| {
            pane.map_or_else(
                || w.active_tab(),
                |pane| w.tabs.iter().find(|t| t.panes.iter().any(|p| p.id == pane)),
            )
        }) else {
            return Task::none();
        };
        let pane = pane.unwrap_or(tab.focused);
        // One Save dialog at a time per pane, as the export dialog guards its window: while
        // one is open this row answers nothing; its answer starts the log or nothing.
        if self.log_dialogs.contains(&pane) {
            return Task::none();
        }
        let Some(p) = tab.pane(pane) else {
            return Task::none();
        };
        if self.output_logs.contains_key(&pane) {
            // The user's stop. `stop_log` takes the terminal's own lock, hands the writer
            // the rows that newly entered history and the screen, and the `Ended` message
            // (from the wait `Started` set up) removes the pane. A pane already closed
            // while its log's `Ended` is still on its way has no terminal here; its writer
            // is finishing anyway.
            if let Some(term) = p.terminal() {
                term.lock().stop_log();
            }
            return Task::none();
        }
        let Some(terminal) = p.terminal().cloned() else {
            self.log_notice = Some(notice(
                wid,
                NoticeKind::Info,
                "This pane has nothing to log yet.".into(),
            ));
            return Task::none();
        };
        if self.settings.scrollback_lines == 0 {
            self.log_notice = Some(notice(
                wid,
                NoticeKind::Info,
                LogError::NoScrollback.to_string(),
            ));
            return Task::none();
        }
        let name = crate::export::default_file_name(&p.title, chrono::Local::now().naive_local());
        let terminal = Delivered::new(terminal);
        // The dialog is open from here: the guard lifts when it answers (see `log_msg`).
        self.log_dialogs.insert(pane);
        // The dialog belongs to the window (a sheet on macOS).
        window::run(wid, move |w| dialog(name).set_parent(w)).then(move |d| {
            let terminal = terminal.clone();
            Task::perform(
                async move { d.save_file().await.map(|f| f.path().to_path_buf()) },
                move |path| {
                    Message::Log(LogMsg::Chosen {
                        window: wid,
                        pane,
                        terminal,
                        path,
                    })
                },
            )
        })
    }

    /// What the dialog answered, what `start_log` said, and what the writer reports at the
    /// end. The file work is on the blocking pool, never on the UI thread.
    pub(crate) fn log_msg(&mut self, msg: LogMsg) -> Task<Message> {
        match msg {
            LogMsg::Chosen {
                window,
                pane,
                terminal,
                path,
            } => {
                // The dialog answered or was cancelled: this pane may have one again.
                self.log_dialogs.remove(&pane);
                let (Some(path), Some(terminal)) = (path, terminal.take()) else {
                    // Cancelled: nothing was opened, and the guard lifts either way.
                    return Task::none();
                };
                // The pane closed while the dialog was open: no log starts on its way out,
                // and because the file opens only below, none appears at its chosen path.
                if self.pane_mut(pane).is_none() {
                    return Task::none();
                }
                // One file holds one running log: another pane's writer has this path open,
                // and opening it again would truncate the log that file is under. Refuse
                // before anything opens — the running log's file is left exactly as it is.
                if another_log_to(&self.output_logs, pane, &path) {
                    self.log_notice = Some(notice(
                        window,
                        NoticeKind::Info,
                        format!("Another pane is already logging to {}.", file_name(&path)),
                    ));
                    return Task::none();
                }
                let format = ExportFormat::from_path(&path);
                let path_for_msg = path.clone();
                self.run_blocking(
                    move || start_log(&terminal, &path, format).map_err(|e| start_text(&path, &e)),
                    start_fallback,
                    move |started| {
                        Message::Log(LogMsg::Started {
                            window,
                            pane,
                            path: path_for_msg,
                            started: Delivered::new(started),
                        })
                    },
                )
            }
            LogMsg::Started {
                window,
                pane,
                path,
                started,
            } => {
                // `FBTERM_DEMO_LOG` (see `App::debug_log`): the start is answered now, so
                // the screenshot aid no longer holds the first window back — and only now:
                // the log's state changes with this message, not when the dialog answered.
                self.demo_log_pending = false;
                let Some(started) = started.take() else {
                    return Task::none();
                };
                match started {
                    Ok(handle) => {
                        tracing::info!(path = %path.display(), "logging a pane");
                        // The record carries the log's id: it is what this log's `Ended`
                        // answers to, and what a refused file check compares against never
                        // — only the path does (see [`another_log_to`]).
                        let log_id = handle.id;
                        self.output_logs.insert(pane, (path.clone(), log_id));
                        // The handle's wait on the blocking pool is what carries the
                        // writer's end (a toggle, a Settings scrollback change, the pane's
                        // close or a write error) back as an `Ended` message.
                        Task::perform(
                            async move {
                                tokio::task::spawn_blocking(move || handle.wait())
                                    .await
                                    .unwrap_or_else(|e| LogEnded {
                                        id: log_id,
                                        path,
                                        error: Some(format!("Could not wait for the log: {e}")),
                                    })
                            },
                            move |ended| {
                                Message::Log(LogMsg::Ended {
                                    pane,
                                    ended: Delivered::new(ended),
                                })
                            },
                        )
                    }
                    Err(text) => {
                        tracing::warn!(error = %text, "a pane log did not start");
                        self.log_notice = Some(notice(window, NoticeKind::Info, text));
                        Task::none()
                    }
                }
            }
            LogMsg::Ended { pane, ended } => {
                let Some(ended) = ended.take() else {
                    return Task::none();
                };
                // Only the log this report is about loses its entry: ids are dealt once, so
                // this one names this writer's log and no other — a pane that stopped a log
                // and started a newer one, even to the same file, keeps its newer entry.
                if self
                    .output_logs
                    .get(&pane)
                    .is_some_and(|(_, log)| *log == ended.id)
                {
                    self.output_logs.remove(&pane);
                }
                let Some(error) = ended.error else {
                    tracing::info!(path = %ended.path.display(), "a pane log is written");
                    return Task::none();
                };
                tracing::warn!(path = %ended.path.display(), error = %error, "a pane log stopped");
                let Some(window) = self.log_notice_window(pane) else {
                    return Task::none();
                };
                self.log_notice = Some(notice(
                    window,
                    NoticeKind::Error,
                    format!("Logging stopped: {error}"),
                ));
                Task::none()
            }
            LogMsg::Dismiss => {
                self.log_notice = None;
                Task::none()
            }
        }
    }

    /// Which window should report a pane's log ending: the one holding the pane, or (a pane
    /// closed while its writer was still flushing) the focused terminal window; `None`: no
    /// terminal window left to show it in.
    fn log_notice_window(&self, pane: PaneId) -> Option<window::Id> {
        self.windows
            .iter()
            .find_map(|(wid, w)| w.locate(pane).is_some().then_some(*wid))
            .or_else(|| self.focused_window())
    }

    /// End the logs of window `id`'s panes that have one, called before the window is
    /// dropped (see the `WindowClosed` handling): closing a pane ends its log anyway, but
    /// only this stop — under the lock, while the terminals are certainly alive — writes
    /// the screen rows now instead of waiting for a session task to release its terminal.
    /// The writers' `Ended` messages still remove the panes from `output_logs`.
    pub(crate) fn stop_window_logs(&mut self, id: window::Id) {
        let Some(window) = self.windows.get(&id) else {
            return;
        };
        for pane in window.tabs.iter().flat_map(|t| &t.panes) {
            // A start whose `Started` is still on its way is installed on the terminal but
            // not yet in `output_logs`; stopping a pane that does not log costs nothing.
            if let Some(term) = pane.terminal() {
                term.lock().stop_log();
            }
        }
    }

    /// End every running log and wait at most [`LOG_FLUSH_WAIT`] for the writers to close
    /// their files, so a quit never cuts off a final flush. Call this before every
    /// `iced::exit()` (the perf run's is the exception: it quits a measurement with no logs
    /// open). Panes whose terminals a session task still holds are covered by the wait:
    /// their logs end as the terminal drops.
    pub(crate) fn finish_logs(&mut self) {
        for pane in self
            .windows
            .values()
            .flat_map(|w| &w.tabs)
            .flat_map(|t| &t.panes)
        {
            if let Some(term) = pane.terminal() {
                term.lock().stop_log();
            }
        }
        if !wait_all_logs(LOG_FLUSH_WAIT) {
            tracing::warn!("quitting while a pane log was still writing");
        }
    }
}

/// The notice under the tab bar: what stopped or refused logging, with the `X` that clears
/// it. The same shape as an export notice; a log notice never offers a reveal, because the
/// file is still open while the log runs.
pub fn notice_view<'a>(
    t: &'static Tokens,
    base: Color,
    notice: &'a ExportNotice,
) -> Element<'a, Message> {
    let line = row![
        text(notice.text.as_str())
            .font(UI_FONT)
            .size(12.5)
            .color(t.text)
            .width(Length::Fill)
    ]
    .spacing(8)
    .align_y(Alignment::Center)
    .push(
        button(icon(ICON_X, 12.0, t.text_muted))
            .on_press(Message::Log(LogMsg::Dismiss))
            .padding(4)
            .style(move |_, status| crate::ui::ghost(t, status)),
    );
    let tint = match notice.kind {
        NoticeKind::Done => t.accent_soft,
        NoticeKind::Info => t.hover,
        NoticeKind::Error => t.danger_soft,
    };
    let banner = container(line)
        .padding(Padding::from([5.0, 12.0]))
        .width(Length::Fill)
        .style(move |_| container::Style {
            background: Some(tint.into()),
            ..container::Style::default()
        });
    // The tint sits on the chrome's background, so it reads the same at any opacity.
    container(banner)
        .width(Length::Fill)
        .style(move |_| container::Style {
            background: Some(base.into()),
            ..container::Style::default()
        })
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use crate::app::DEFAULT_GRID;
    use crate::keys::Action;
    use crate::layout::Side;
    use crate::palette::PaletteItem;
    use crate::restore_tests::{paths_with, profile};
    use crate::settings_window::SettingsMsg;
    use crate::tabs::{Pane, Tab, WindowState};
    use fbterm_config::Profile;
    use parking_lot::Mutex;
    use std::time::Instant;

    /// A pane with a placeholder terminal of 100 lines of scrollback (as the export
    /// tests use), titled `title`.
    fn pane_with_title(p: &Profile, title: &str) -> Pane {
        let mut pane = Pane::new(p.id, title, None);
        pane.placeholder = Some(Arc::new(Mutex::new(fbterm_term::Terminal::new(
            DEFAULT_GRID,
            100,
        ))));
        pane
    }

    /// An app with one window whose one tab holds `panes`, laid out rightward in order,
    /// the last one focused; background work runs at once, like the archive tests.
    fn app_with(p: &Profile, mut panes: Vec<Pane>) -> (App, window::Id, Vec<PaneId>) {
        let (mut app, _) = App::build(paths_with(std::slice::from_ref(p)), true);
        app.state_saving_enabled = false;
        app.blocking_inline = true;
        let wid = window::Id::unique();
        let ids: Vec<PaneId> = panes.iter().map(|pane| pane.id).collect();
        let mut tab = Tab::single(panes.remove(0));
        for pane in panes {
            let (prev, at) = (tab.focused, pane.id);
            tab.layout.split(prev, Side::Right, at);
            tab.panes.push(pane);
            tab.focus(at);
        }
        let mut w = WindowState::new();
        w.push(tab);
        app.windows.clear();
        app.windows.insert(wid, w);
        (app, wid, ids)
    }

    /// A folder of its own for one test's log files (process id and test name), removed
    /// at the end.
    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("fbterm-log-{}-{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Wait (ten ms between looks, at most five seconds) until the log file at `path`
    /// contains `needle`. The backfill runs on the writer thread: a test that changes the
    /// history or stops the log right after starting one must first let the backfill past,
    /// or it races which rows the run reached.
    fn wait_for_log_text(path: &Path, needle: &str) {
        let start = Instant::now();
        loop {
            if std::fs::read_to_string(path).is_ok_and(|text| text.contains(needle)) {
                return;
            }
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "BACKFILL WAIT: {needle} never reached {}: the backfill had not written \
                 it in five seconds",
                path.display(),
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Answer `Chosen` as the dialog's task would (tests never run the app's tasks): with
    /// the pane's own terminal, so the blocking-pool start runs at once and the `Started`
    /// message records the log, as it does in the app.
    fn choose(app: &mut App, wid: window::Id, pane: PaneId, path: PathBuf) {
        let terminal = app.pane_mut(pane).unwrap().1.terminal().cloned().unwrap();
        let _ = app.update(Message::Log(LogMsg::Chosen {
            window: wid,
            pane,
            terminal: Delivered::new(terminal),
            path: Some(path),
        }));
    }

    #[test]
    fn ended_removes_the_pane_and_reports_an_error() {
        let p = profile("a");
        let (mut app, wid, ids) = app_with(&p, vec![pane_with_title(&p, "a")]);
        let a = ids[0];
        app.output_logs
            .insert(a, (PathBuf::from("/tmp/logged.txt"), 1));
        let ended = LogEnded {
            id: 1,
            path: PathBuf::from("/tmp/logged.txt"),
            error: Some("disk full".into()),
        };
        let _ = app.update(Message::Log(LogMsg::Ended {
            pane: a,
            ended: Delivered::new(ended),
        }));
        assert!(
            !app.pane_logging(a),
            "ENDED: the pane stayed in output_logs"
        );
        let notice = app
            .log_notice
            .clone()
            .expect("ENDED: no notice after a failed log");
        assert_eq!(
            notice.text, "Logging stopped: disk full",
            "the notice carries the writer's error"
        );
        assert_eq!(
            notice.kind,
            NoticeKind::Error,
            "a log stopped by an error is an error"
        );
        assert_eq!(notice.window, wid, "the notice shows in the pane's window");
    }

    #[test]
    fn toggling_a_logging_pane_stops_it() {
        let _guard = fbterm_term::LOG_TEST_LOCK.lock();
        let p = profile("a");
        let (mut app, wid, ids) = app_with(&p, vec![pane_with_title(&p, "a")]);
        let a = ids[0];
        let dir = dir("toggle-stops");
        let path = dir.join("out.txt");
        let terminal = app.pane_mut(a).unwrap().1.terminal().cloned().unwrap();
        terminal.lock().feed(b"one\r\ntwo\r\n");
        let handle = start_log(&terminal, &path, ExportFormat::Plain).unwrap();
        // What the Started message does (its wait task is the dialog's chain, which tests
        // never run).
        app.output_logs.insert(a, (path.clone(), handle.id));
        let _ = app.update(Message::Shortcut(wid, Action::LogOutput));
        assert!(
            terminal.lock().log_path().is_none(),
            "TOGGLE: the logging pane kept logging"
        );
        let ended = handle.wait();
        assert_eq!(ended.error, None, "the stopped log closed cleanly");
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            text, "one\ntwo\n",
            "the stopped log holds what was on screen"
        );
        assert!(
            app.pane_logging(a),
            "stop alone keeps the entry; Ended removes it"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One Save dialog at a time per pane: while a pane's dialog is open another press
    /// answers nothing for it, so the pane never queues two files.
    #[test]
    fn a_second_toggle_while_the_dialog_is_open_does_nothing() {
        let p = profile("a");
        let (mut app, wid, ids) = app_with(&p, vec![pane_with_title(&p, "a")]);
        let a = ids[0];
        // The first press hands over the dialog task; in a test that dialog stays open,
        // which is the state the guard lives for.
        let opened = app.toggle_log(Some(wid), Some(a));
        assert!(
            opened.units() > 0,
            "DIALOG: the first press opened no dialog"
        );
        let again = app.toggle_log(Some(wid), Some(a));
        assert_eq!(
            again.units(),
            0,
            "GUARD: a press while the dialog ran did work"
        );
        assert!(
            app.log_dialogs.contains(&a),
            "the pane still holds its one dialog"
        );
    }

    #[test]
    fn two_panes_of_one_tab_log_to_two_files() {
        let _guard = fbterm_term::LOG_TEST_LOCK.lock();
        let p = profile("a");
        let (mut app, wid, ids) = app_with(
            &p,
            vec![pane_with_title(&p, "first"), pane_with_title(&p, "second")],
        );
        let (a, b) = (ids[0], ids[1]);
        let dir = dir("two-files");
        choose(&mut app, wid, a, dir.join("first.txt"));
        choose(&mut app, wid, b, dir.join("second.txt"));
        assert!(
            app.output_logs
                .get(&a)
                .is_some_and(|(p, _)| *p == dir.join("first.txt")),
            "TWO: the first pane lost its log"
        );
        assert!(
            app.output_logs
                .get(&b)
                .is_some_and(|(p, _)| *p == dir.join("second.txt")),
            "TWO: the second pane lost its log"
        );
        assert!(
            dir.join("first.txt").is_file() && dir.join("second.txt").is_file(),
            "both files were opened"
        );
        app.finish_logs();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_moved_pane_keeps_its_log() {
        let _guard = fbterm_term::LOG_TEST_LOCK.lock();
        let p = profile("a");
        let (mut app, wid, ids) = app_with(
            &p,
            vec![pane_with_title(&p, "first"), pane_with_title(&p, "second")],
        );
        let b = ids[1];
        let dir = dir("moved-keeps");
        choose(&mut app, wid, b, dir.join("moved.txt"));
        let _ = app.tile_to_tab(wid, b, 1);
        assert!(app.pane_logging(b), "MOVED: the moved pane dropped its log");
        let w = &app.windows[&wid];
        assert_eq!(w.tabs.len(), 2, "the pane got its own tab");
        assert_eq!(w.tabs[1].panes[0].id, b, "it is the moved pane, same id");
        app.finish_logs();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One file holds one running log: a second pane that picks the file a first pane is
    /// writing to is refused before anything opens, so the running log's file is never
    /// truncated from under it.
    #[test]
    fn a_second_pane_cannot_log_to_the_same_file() {
        let _guard = fbterm_term::LOG_TEST_LOCK.lock();
        let p = profile("a");
        let (mut app, wid, ids) = app_with(
            &p,
            vec![pane_with_title(&p, "first"), pane_with_title(&p, "second")],
        );
        let (a, b) = (ids[0], ids[1]);
        let dir = dir("same-file");
        let shared = dir.join("shared.txt");
        choose(&mut app, wid, a, shared.clone());
        // The second pane answers its dialog with the very same file.
        choose(&mut app, wid, b, shared.clone());
        assert!(
            !app.pane_logging(b),
            "SAMEFILE: a second pane started logging to the running log's file"
        );
        assert!(
            app.pane_logging(a),
            "SAMEFILE: the running log lost its record to the refused choice"
        );
        let terminal = app.pane_mut(b).unwrap().1.terminal().cloned().unwrap();
        assert!(
            terminal.lock().log_path().is_none(),
            "SAMEFILE: the refused pane installed a sink on its terminal"
        );
        let notice = app
            .log_notice
            .clone()
            .expect("SAMEFILE: the refused choice left no notice");
        assert_eq!(
            notice.text, "Another pane is already logging to shared.txt.",
            "the notice names the file that is busy"
        );
        assert_eq!(
            notice.kind,
            NoticeKind::Info,
            "a refusal is an info, not an error"
        );
        assert_eq!(notice.window, wid, "the notice shows in the pane's window");
        // The refused choice never touched the file: the running log is the only writer,
        // and its own stop is what writes the file.
        app.finish_logs();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A pane closed while logging ends its log: the last reference to its terminal is the
    /// pane's own, so `drop`ping the pane stops the log (see `fbterm_term::Terminal::drop`),
    /// the writer flushes the screen it was holding and closes the file, and the writer's
    /// end report — keyed to the log's id — removes the pane from the app's records.
    #[test]
    fn closing_a_logging_pane_ends_its_log() {
        let _guard = fbterm_term::LOG_TEST_LOCK.lock();
        let p = profile("a");
        let (mut app, wid, ids) = app_with(
            &p,
            vec![pane_with_title(&p, "first"), pane_with_title(&p, "second")],
        );
        let a = ids[0];
        let dir = dir("pane-close-ends");
        let path = dir.join("out.txt");
        // Feed through a borrow that ends right here: the pane must hold the last strong
        // reference for the close to be what ends the log, exactly as in the app.
        app.pane_mut(a)
            .unwrap()
            .1
            .terminal()
            .unwrap()
            .lock()
            .feed(b"one\r\ntwo\r\ntail");
        choose(&mut app, wid, a, path.clone());
        let (logged, id) = app
            .output_logs
            .get(&a)
            .cloned()
            .expect("PANEEND: the pane never got its log");
        let _ = app.close_pane(wid, a);
        assert!(
            fbterm_term::wait_all_logs(LOG_FLUSH_WAIT),
            "PANEEND: the closed pane's log writer kept running"
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            text, "one\ntwo\ntail\n",
            "PANEEND: closing the pane left its screen unflushed: {text:?}"
        );
        // The writer's report (the handle's wait maps it in the app) names this log by id
        // and removes the closed pane's entry.
        let _ = app.update(Message::Log(LogMsg::Ended {
            pane: a,
            ended: Delivered::new(LogEnded {
                id,
                path: logged,
                error: None,
            }),
        }));
        assert!(
            !app.pane_logging(a),
            "PANEEND: the closed pane stayed in output_logs"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scrollback_zero_refuses_and_stops() {
        let _guard = fbterm_term::LOG_TEST_LOCK.lock();
        let p = profile("a");
        let (mut app, wid, ids) = app_with(
            &p,
            vec![pane_with_title(&p, "first"), pane_with_title(&p, "second")],
        );
        let a = ids[0];
        let term_a = app.pane_mut(a).unwrap().1.terminal().cloned().unwrap();
        {
            // Enough lines that some sit in history: the Settings tab asks about a
            // lowering that would cut them, and a running log has lines to lose.
            let mut t = term_a.lock();
            for n in 0..150 {
                let line = format!("line {n}\r\n");
                t.feed(line.as_bytes());
            }
        }
        let dir = dir("scrollback-zero");
        choose(&mut app, wid, a, dir.join("keep.txt"));
        // The Settings lowering below stops the running log; wait until the backfill has
        // written the history line the assertions read, so the test never races the writer
        // for rows it can lose either way (see [`wait_for_log_text`]).
        wait_for_log_text(&dir.join("keep.txt"), "line 100\n");
        // A 0 setting refuses a new log.
        let saved = app.settings.scrollback_lines;
        assert_ne!(saved, 0, "the test needs a scrollback above 0 to lower");
        app.settings.scrollback_lines = 0;
        let _ = app.update(Message::Shortcut(wid, Action::LogOutput));
        let notice = app
            .log_notice
            .clone()
            .expect("ZERO: 0 scrollback did not refuse a new log");
        assert_eq!(
            notice.text, "Logging needs scrollback; set Scrollback lines above 0.",
            "the refusal is what fbterm-term's start_log itself says"
        );
        assert!(
            !app.pane_logging(app.windows[&wid].active_tab().unwrap().focused),
            "the refused pane is not logging"
        );
        app.log_notice = None; // as if dismissed
        // The refusal above moved the app's copy only, never through the Settings tab. The
        // tab opens on the saved value again, and lowering it to 0 there is a real change.
        app.settings.scrollback_lines = saved;
        let _ = app.update(Message::Settings(SettingsMsg::Open));
        let _ = app.update(Message::Settings(SettingsMsg::ScrollbackText("0".into())));
        let _ = app.update(Message::Settings(SettingsMsg::ScrollbackSubmit));
        let _ = app.update(Message::Settings(SettingsMsg::ScrollbackApply));
        assert_eq!(
            app.settings.scrollback_lines, 0,
            "the apply took the new value"
        );
        assert!(
            term_a.lock().log_path().is_none(),
            "the Settings change ended the running log"
        );
        let notice = app
            .log_notice
            .clone()
            .expect("ZERO: 0 left no notice for the stopped log");
        assert_eq!(
            notice.text, "Logging needs scrollback; set Scrollback lines above 0.",
            "the stopped notice names the same reason"
        );
        // The writer has its report in; the folder goes with the log.
        fbterm_term::wait_all_logs(LOG_FLUSH_WAIT);
        let text = std::fs::read_to_string(dir.join("keep.txt")).unwrap();
        // 100 lines of scrollback behind a 24-row screen keeps the youngest 124 of the 150
        // fed lines, so "line 100" sat in history when the log started and the backfill
        // wrote it; "line 149" was on screen when the lowering stopped the log.
        assert!(text.contains("line 100\n"), "the log kept what history had");
        assert!(
            text.contains("line 149\n"),
            "the stop flush wrote the screen rows"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_palette_row_follows_the_focused_pane() {
        let p = profile("a");
        let (mut app, wid, ids) = app_with(&p, vec![pane_with_title(&p, "a")]);
        let a = ids[0];
        let _ = app.open_palette(wid, String::new());
        let row = |app: &App| {
            app.palettes[&wid]
                .ranked_items()
                .into_iter()
                .find_map(|item| match item {
                    PaletteItem::Action {
                        action: Action::LogOutput,
                        label,
                    } => Some(label.clone()),
                    _ => None,
                })
                .unwrap_or_default()
        };
        assert_eq!(
            row(&app),
            "Log output to file…",
            "PALETTE: the row names the dialog"
        );
        app.output_logs
            .insert(a, (PathBuf::from("/tmp/logged.txt"), 1));
        app.refresh_palettes();
        assert_eq!(
            row(&app),
            "Stop logging output",
            "PALETTE: a logging pane gets the stop"
        );
    }

    /// The tab icon's tip: one line per logging pane, in the tab's own pane order, naming the
    /// file alone rather than the folder it sits in. A tab whose panes log nothing gets no tip.
    #[test]
    fn the_log_tooltip_lists_each_logging_pane_in_order() {
        let p = profile("a");
        let (mut app, wid, ids) = app_with(
            &p,
            vec![
                pane_with_title(&p, "first"),
                pane_with_title(&p, "second"),
                pane_with_title(&p, "third"),
            ],
        );
        let dir = dir("tooltip-order");
        // The first and the third pane log (the middle one does not), each in a folder of its
        // own: the tip names the files, never the folders.
        app.output_logs
            .insert(ids[0], (dir.join("a").join("out.txt"), 1));
        app.output_logs.insert(ids[2], (dir.join("b.ansi"), 2));
        let panes = &app.windows[&wid].tabs[0].panes;
        assert_eq!(
            tab_log_lines(panes, &app.output_logs),
            Some("Logging to out.txt\nLogging to b.ansi".to_string()),
            "TOOLTIP ORDER: the tip must name each logging pane's file, in the tab's pane order"
        );
        // Nothing of this tab logs: no tip at all, not an empty one.
        assert!(
            tab_log_lines(panes, &HashMap::new()).is_none(),
            "TOOLTIP EMPTY: a tab with no logging pane was given a tip"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finish_logs_flushes_the_screen() {
        let _guard = fbterm_term::LOG_TEST_LOCK.lock();
        let p = profile("a");
        let (mut app, _, ids) = app_with(&p, vec![pane_with_title(&p, "a")]);
        let a = ids[0];
        let dir = dir("finish-flush");
        let path = dir.join("out.txt");
        let terminal = app.pane_mut(a).unwrap().1.terminal().cloned().unwrap();
        {
            let mut t = terminal.lock();
            for n in 0..30 {
                let line = format!("old {n}\r\n");
                t.feed(line.as_bytes());
            }
            // The last line on screen, with no newline: no history line, and the file
            // gets it only from the stop flush.
            t.feed(b"tail");
        }
        let handle = start_log(&terminal, &path, ExportFormat::Plain).unwrap();
        app.output_logs.insert(a, (path.clone(), handle.id));
        app.finish_logs(); // what every quit path does before the process ends
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.ends_with("old 29\ntail\n"),
            "FINISH: the screen at stop time never reached the file"
        );
        assert!(text.starts_with("old 0\n"), "the history was written first");
        let ended = handle.wait(); // finish_logs already waited: the writer has reported
        assert_eq!(ended.error, None, "the writer closed the file cleanly");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn closing_a_window_flushes_its_logs() {
        let _guard = fbterm_term::LOG_TEST_LOCK.lock();
        let p = profile("a");
        let (mut app, wid, ids) = app_with(&p, vec![pane_with_title(&p, "a")]);
        let a = ids[0];
        let dir = dir("window-close-flush");
        let path = dir.join("out.txt");
        let terminal = app.pane_mut(a).unwrap().1.terminal().cloned().unwrap();
        {
            let mut t = terminal.lock();
            for n in 0..30 {
                let line = format!("old {n}\r\n");
                t.feed(line.as_bytes());
            }
            t.feed(b"tail");
        }
        choose(&mut app, wid, a, path.clone());
        assert!(app.pane_logging(a), "the window's pane was logging");
        // A test-held terminal stands in for a session task still holding it: only the
        // close handling's own stop can flush the screen now; a dropped-pane stop would
        // wait for a release this test never performs.
        let _ = app.update(Message::WindowClosed(wid));
        assert!(!app.windows.contains_key(&wid), "the window is gone");
        fbterm_term::wait_all_logs(LOG_FLUSH_WAIT);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.ends_with("old 29\ntail\n"),
            "CLOSE: the closed window left its screen unflushed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The stop on window close may not ask whether the app already recorded the log: a
    /// start whose `Started` is still on its way is installed on the terminal but unknown
    /// here, and only the close handling's stop can flush the screen before the window's
    /// panes are dropped.
    #[test]
    fn closing_a_window_stops_a_log_not_yet_reported() {
        let _guard = fbterm_term::LOG_TEST_LOCK.lock();
        let p = profile("a");
        let (mut app, wid, ids) = app_with(&p, vec![pane_with_title(&p, "a")]);
        let a = ids[0];
        let dir = dir("window-stop-unreported");
        let path = dir.join("out.txt");
        let terminal = app.pane_mut(a).unwrap().1.terminal().cloned().unwrap();
        {
            let mut t = terminal.lock();
            for n in 0..30 {
                let line = format!("old {n}\r\n");
                t.feed(line.as_bytes());
            }
            t.feed(b"tail");
        }
        // The log is installed on the terminal; its `Started` message has not come back, so
        // the app does not know this pane logs.
        let handle = fbterm_term::start_log(&terminal, &path, ExportFormat::Plain).unwrap();
        assert!(!app.pane_logging(a), "the app does not know of this log");
        let _ = app.update(Message::WindowClosed(wid));
        fbterm_term::wait_all_logs(LOG_FLUSH_WAIT);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.ends_with("old 29\ntail\n"),
            "WINDOWSTOP: the closed window left the log it had not reported unflushed"
        );
        drop(handle);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_old_end_does_not_remove_a_newer_log() {
        let p = profile("a");
        let (mut app, _, ids) = app_with(&p, vec![pane_with_title(&p, "a")]);
        let a = ids[0];
        // The pane logged to one file, stopped, and chose the very same file again: ids
        // are dealt once, so an older log's end — same file, different log — may not
        // remove the entry the newer log stands on.
        let path = PathBuf::from("/tmp/re.log");
        app.output_logs.insert(a, (path.clone(), 5));
        let _ = app.update(Message::Log(LogMsg::Ended {
            pane: a,
            ended: Delivered::new(LogEnded {
                id: 3,
                path: path.clone(),
                error: None,
            }),
        }));
        assert_eq!(
            app.output_logs.get(&a),
            Some(&(path.clone(), 5)),
            "OLDEND: a running log lost its entry to an older log's end"
        );
        // The newer log's own end removes it, whatever its file says.
        let _ = app.update(Message::Log(LogMsg::Ended {
            pane: a,
            ended: Delivered::new(LogEnded {
                id: 5,
                path,
                error: Some("gone".into()),
            }),
        }));
        assert!(
            !app.pane_logging(a),
            "NEWEND: the log's own end did not remove the pane"
        );
    }

    #[test]
    fn a_pane_closed_before_choosing_starts_no_log() {
        let p = profile("a");
        let (mut app, wid, ids) = app_with(&p, vec![pane_with_title(&p, "a")]);
        let a = ids[0];
        let terminal = app.pane_mut(a).unwrap().1.terminal().cloned().unwrap();
        let dir = dir("closed-before-choosing");
        let path = dir.join("gone.txt");
        // The window closed while the Save dialog was open: the answer arrives with the
        // pane already gone.
        app.windows.remove(&wid);
        let _ = app.update(Message::Log(LogMsg::Chosen {
            window: wid,
            pane: a,
            terminal: Delivered::new(terminal),
            path: Some(path.clone()),
        }));
        assert!(!path.exists(), "CHOSEN: a closed pane got a log file");
        assert!(
            !app.pane_logging(a),
            "the closed pane is not recorded as logging"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pane_without_a_session_has_nothing_to_log() {
        let p = profile("a");
        let pane = Pane::new(p.id, "no shell", None);
        let (mut app, wid, ids) = app_with(&p, vec![pane]);
        let _ = app.update(Message::Shortcut(wid, Action::LogOutput));
        let notice = app
            .log_notice
            .clone()
            .expect("SESSION: the pane without a terminal got no notice");
        assert_eq!(
            notice.text, "This pane has nothing to log yet.",
            "the notice says what the pane lacks"
        );
        assert_eq!(notice.window, wid, "the notice shows in the window");
        assert!(
            !app.pane_logging(ids[0]),
            "nothing started for the terminal-less pane"
        );
    }

    #[test]
    fn a_stopped_log_is_removed_when_it_ends() {
        let _guard = fbterm_term::LOG_TEST_LOCK.lock();
        let p = profile("a");
        let (mut app, wid, ids) = app_with(&p, vec![pane_with_title(&p, "a")]);
        let a = ids[0];
        let dir = dir("stopped-ends");
        let path = dir.join("out.txt");
        let terminal = app.pane_mut(a).unwrap().1.terminal().cloned().unwrap();
        terminal.lock().feed(b"done\r\n");
        choose(&mut app, wid, a, path.clone());
        let (_, id) = app
            .output_logs
            .get(&a)
            .cloned()
            .expect("ENDREM: no log was recorded");
        let _ = app.update(Message::Shortcut(wid, Action::LogOutput)); // the user's stop
        fbterm_term::wait_all_logs(LOG_FLUSH_WAIT);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "done\n", "the stopped log holds what the pane held");
        // The writer has reported; in the app its report arrives as this message (the
        // handle's wait task maps it), carrying this log's id.
        let logged = path.clone();
        let _ = app.update(Message::Log(LogMsg::Ended {
            pane: a,
            ended: Delivered::new(LogEnded {
                id,
                path: logged,
                error: None,
            }),
        }));
        assert!(
            !app.pane_logging(a),
            "ENDREM: the finished log stayed in output_logs"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
