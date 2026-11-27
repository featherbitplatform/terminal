# Pane output log Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A per-pane "Log output to file…" toggle: the user picks a file, the pane's history is written into it, then every line that enters history is appended until logging stops.

**Architecture:** The terminal (`fbterm-term`) owns an optional log sink. `Terminal::feed` parses in bounded slices while a sink is installed and, after each slice, formats the rows that newly entered history (export's `LineWriter`) and sends the text to a per-log writer thread, which first writes the history backfill. The app (`fbterm`) adds the action, dialog, per-pane state, notices, tab menu item and tab icon.

**Tech Stack:** Rust, feathercritty grid (`scrolled_lines`, `RowReader`), std threads and `std::sync::mpsc`, iced, rfd.

**Spec:** `docs/superpowers/specs/2026-11-27-tab-output-log-design.md`

## Global Constraints

- Formats: `.txt` (plain) and `.ansi` (colors) only, chosen by the file name through `ExportFormat::from_path`; gzip names are refused.
- No loss while `scrollback_lines` > 0; with 0, starting is refused and running logs stop.
- Nothing a program sends can start, stop or redirect a log.
- No disk I/O on the feeder or UI thread; no periodic timer or redraw loop.
- Feed with no sink installed parses exactly as today (one `advance` call).
- Not restored at relaunch; quit waits at most `LOG_FLUSH_WAIT` = 2 s for logs to finish.
- Product copy: no em-dashes, no emoji. Never name another terminal application anywhere.
- Conventional Commits, no `Co-Authored-By` or session links. Gates: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`.

## Review Focus

- A burst of short lines far larger than `scrollback_lines` (`seq 1 200000` with scrollback 1000): every line in the file, in order, no marker. Test in Task 2.
- Output arriving while the backfill is still being written: history then live lines, no line twice, none missing. Test in Task 1.
- A wrapped line split across two feeds, and colored text across batches (`.ansi`): one line, SGR continuous. Tests in Tasks 1 and 2.
- The pane closes, or the app quits, mid-stream: the last screenful down to the cursor is in the file and the file is flushed. Tests in Tasks 2 and 3.
- The disk fills or the file is removed while logging: the log stops, the pane keeps running, the user sees `Logging stopped: <error>`. Test in Task 1 (writer side) and Task 3 (notice).

---

### Task 1: Log sink, writer thread and backfill (`fbterm-term`)

**Files:**
- Create: `crates/fbterm-term/src/log.rs`
- Modify: `crates/fbterm-term/src/export.rs` (make `LineWriter`, `normal_grid` `pub(crate)`; add `LineWriter::seal`; let `export_rows` take an end line)
- Modify: `crates/fbterm-term/src/terminal.rs` (field `log: Option<crate::log::Sink>`, accessor `scrollback_limit`)
- Modify: `crates/fbterm-term/src/lib.rs` (`mod log; pub use log::{LogEnded, LogError, LogHandle, start_log, wait_all_logs};`)

**Interfaces:**
- Produces:
  - `pub fn start_log(terminal: &SharedTerminal, path: &Path, format: ExportFormat) -> Result<LogHandle, LogError>`
  - `pub enum LogError { Compressed, NoScrollback, AlreadyLogging, Io(std::io::Error) }` with `Display`: `Logs are written as .txt or .ansi.`, `Logging needs scrollback; set Scrollback lines above 0.`, `This pane is already logging.`, the io error text.
  - `pub struct LogHandle` with `pub fn wait(self) -> LogEnded` (blocks until the writer ends).
  - `pub struct LogEnded { pub path: PathBuf, pub error: Option<String> }`
  - `pub fn wait_all_logs(timeout: Duration) -> bool` (true when every writer ended in time).
  - `impl Terminal { pub fn log_path(&self) -> Option<&Path>; pub fn scrollback_limit(&self) -> usize }`
  - `pub(crate) struct Sink` (path, `mpsc::Sender<Batch>`, `watermark: i64`, live `LineWriter`, `colors`), `pub(crate) enum Batch { Text(String), Finish }`
  - `LineWriter::seal(&mut self, out: &mut String)`: writes held empty lines and, with colors, a reset `\x1b[0m` if a style is open; the open line is not ended (no newline).

Behavior of `start_log`: refuse `Compressed` when `format.gzip()`; open the file with create + truncate (before locking); under the lock refuse `AlreadyLogging` / `NoScrollback` (`scrollback_limit() == 0`); compute the seam `W` = `scrolled_lines()` moved back while the row above wraps (so `W` starts a logical line); install the sink with `watermark = W`; spawn thread `fbterm-log-writer` holding a `Weak` of the terminal. The writer writes stable lines `[oldest history line, W)` with `export_rows`-style chunking (lock per `CHUNK_ROWS`; a `Resized` mid-backfill writes `[fbterm: N lines not logged]` for the rest and goes on), ends the backfill with `finish` (the seam is a line boundary), then writes each `Batch::Text` as it arrives, flushing the `BufWriter` after each, until `Finish` or the channel closes. A write error ends the thread with `error: Some(text)` and drops the receiver. A global running-writer counter (`Mutex<usize>` + `Condvar`) backs `wait_all_logs`.

- [ ] **Step 1: Write the failing tests** in `log.rs` `mod tests` (helper `term(cols, rows, scrollback, bytes)` like export's; temp files under `std::env::temp_dir()` named with `std::process::id()` and the test name)

```rust
#[test]
fn backfill_writes_history_then_live_lines_in_order() {
    let t = term(20, 3, 1000, b"a1\r\na2\r\na3\r\na4\r\na5");
    let h = start_log(&t, &tmp("order.txt"), ExportFormat::Plain).unwrap();
    t.lock().feed(b"\r\nb1\r\nb2\r\nb3\r\nb4");
    t.lock().stop_log(); // Task 2 adds stop_log; until then drop the sink by hand in the test helper
    assert_eq!(h.wait().error, None);
    assert_eq!(read(&tmp("order.txt")), "a1\na2\na3\na4\na5\nb1\nb2\nb3\nb4\n");
}

#[test]
fn gzip_names_are_refused() {
    let t = term(20, 3, 1000, b"");
    assert!(matches!(start_log(&t, &tmp("x.txt.gz"), ExportFormat::PlainGz), Err(LogError::Compressed)));
}

#[test]
fn zero_scrollback_is_refused() {
    let t = term(20, 3, 0, b"");
    assert!(matches!(start_log(&t, &tmp("z.txt"), ExportFormat::Plain), Err(LogError::NoScrollback)));
}

#[test]
fn a_second_log_on_the_same_terminal_is_refused() { /* start twice: AlreadyLogging */ }

#[test]
fn seam_starts_a_logical_line() {
    // 10 columns, a 25-character wrapped line straddling the history/screen boundary.
    // After start_log + stop_log the file holds that line once, unbroken.
}

#[test]
fn a_write_error_ends_the_log_with_its_message() {
    // Path inside a directory removed after start (or /dev/full on Linux, cfg(target_os = "linux")):
    // wait() returns error Some(_); later feeds do not panic and the sink is gone (log_path() == None).
}

#[test]
fn wait_all_logs_returns_once_writers_end() {
    // start a log, stop it, assert wait_all_logs(Duration::from_secs(2)).
}
```

- [ ] **Step 2: Run them to verify they fail**

Run: `cargo test -p fbterm-term log::tests`
Expected: compile errors (`start_log` not found).

- [ ] **Step 3: Implement** the interfaces above. Reuse `export_rows` for the backfill by giving it an `end: i64` parameter (`export` passes `scrolled + screen_lines` as today).

- [ ] **Step 4: Run the tests and the export tests**

Run: `cargo test -p fbterm-term log::tests export::tests`
Expected: PASS (the first test passes once Task 2's `stop_log` exists; in this task it uses a test-only `take_sink_and_finish` helper that Task 2 replaces).

- [ ] **Step 5: Commit**

```bash
git add crates/fbterm-term
git commit -m "feat(term): output log sink with history backfill"
```

### Task 2: Live hook, sliced feed, resize, stop and drop (`fbterm-term`)

**Files:**
- Modify: `crates/fbterm-term/src/terminal.rs` (`feed`, `sized`, `resize`, `Drop for Terminal`)
- Modify: `crates/fbterm-term/src/log.rs` (hook, stop)

**Interfaces:**
- Consumes: `Sink`, `Batch`, `LineWriter` from Task 1.
- Produces: `impl Terminal { pub fn stop_log(&mut self) -> bool }` (true when a log was running).

Behavior:
- `feed` and the release in `sized()`: with no sink, unchanged. With a sink, `advance` in slices of `slice_len = max(1, scrollback_limit() / max(1, screen_lines))` bytes (a scroll sequence moves at most a screen of rows, so a slice can never push out more than the history holds), calling `log_new_rows()` after each slice.
- `log_new_rows()`: rows with stable line in `[watermark, scrolled_lines())` that are still in history are formatted with the sink's `LineWriter` and sent as one `Batch::Text`; rows already gone become `[fbterm: N lines not logged]`; `watermark = scrolled_lines()`. Only the normal grid; on the alternate screen the normal grid's history does not move, so nothing is sent. A failed `send` (writer gone) drops the sink.
- `resize`: if the column count changed and a sink is installed, `seal` the live writer into a batch and set `watermark = scrolled_lines()` after the resize.
- `stop_log`: run `log_new_rows()`, then format the normal grid's screen rows from `watermark` through the cursor's row (the cursor row only if it holds text; on the alternate screen read the inactive grid's screen, as export does), `finish`, send `Text` then `Finish`, drop the sink.
- `Drop for Terminal`: `self.stop_log();`.
- `set_scrollback(0)` with a sink: `stop_log()` (the app shows the notice, Task 3).

- [ ] **Step 1: Write the failing tests** (in `log.rs` tests)

```rust
#[test]
fn a_burst_larger_than_scrollback_loses_nothing() {
    let t = term(20, 5, 50, b"");
    let h = start_log(&t, &tmp("burst.txt"), ExportFormat::Plain).unwrap();
    let burst: String = (1..=20_000).map(|i| format!("{i}\r\n")).collect();
    t.lock().feed(burst.as_bytes()); // one call, 4000x the scrollback
    t.lock().stop_log();
    h.wait();
    let text = read(&tmp("burst.txt"));
    let want: String = (1..=20_000).map(|i| format!("{i}\n")).collect();
    assert_eq!(text, want);
    assert!(!text.contains("not logged"));
}

#[test]
fn a_wrapped_line_split_across_feeds_is_one_line() {
    // 10 columns: feed "abcdefghijklmn", then "opqrst\r\n" + 10 newlines; file holds "abcdefghijklmnopqrst\n".
}

#[test]
fn ansi_colors_continue_across_batches() {
    // .ansi: "\x1b[31mred" feed, newline + scroll in a second feed; file starts with "\x1b[31mred" and
    // has exactly one reset after it before the newline.
}

#[test]
fn a_held_release_is_logged_in_full() {
    // hold_until_sized(), feed 20_000 numbered lines with scrollback 50, start_log, sized(): every line in the file.
}

#[test]
fn resize_carries_on_after_the_new_width() {
    // log, feed lines, resize to other cols, feed "after\r\n" + scroll; file ends with "after\n".
}

#[test]
fn alternate_screen_output_is_not_logged() {
    // "\x1b[?1049h" + text + "\x1b[?1049l"; the text never appears in the file.
}

#[test]
fn stop_writes_the_screen_down_to_the_cursor() {
    // 5 rows, feed "x1\r\nx2\r\n$ " (nothing scrolled): file is "x1\nx2\n$\n" after stop_log.
}

#[test]
fn dropping_the_terminal_finishes_the_log() {
    // start, feed "last\r\n", drop the SharedTerminal: wait() returns and the file ends with "last\n".
}

#[test]
fn feed_without_a_log_parses_in_one_slice() {
    // the existing behavior: generation goes up by exactly 1 per feed call with no sink.
}
```

- [ ] **Step 2: Run them to verify they fail**

Run: `cargo test -p fbterm-term log::tests`
Expected: FAIL (`stop_log` missing, burst test loses lines).

- [ ] **Step 3: Implement** the behavior above; remove Task 1's test-only helper.

- [ ] **Step 4: Run the crate's tests**

Run: `cargo test -p fbterm-term`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/fbterm-term
git commit -m "feat(term): log rows as they enter history, losing none"
```

### Task 3: App action, dialog, per-pane state, notices, quit (`fbterm`, `fbterm-config`)

**Files:**
- Create: `crates/fbterm/src/output_log.rs`
- Modify: `crates/fbterm-config/src/keys.rs` (`Action::LogOutput`, id `log_output`, title `Log output to file…`, no default chord, in the same lists as `ExportTab`)
- Modify: `crates/fbterm/src/actions.rs` (dispatch next to `Action::ExportTab`), `crates/fbterm/src/palette.rs` (row; title `Stop logging output` while the focused pane logs)
- Modify: `crates/fbterm/src/app.rs` (`Message::Log(LogMsg)`, fields, quit paths), `crates/fbterm/src/window.rs:192` (render `log_notice` beside `export_notice`), `crates/fbterm/src/settings_window/mod.rs` (scrollback to 0)
- Modify: `crates/fbterm/src/dialogs.rs:276`, `crates/fbterm/src/windows.rs:406` (quit paths)

**Interfaces:**
- Consumes: `start_log`, `LogHandle::wait`, `LogEnded`, `LogError`, `Terminal::stop_log`, `Terminal::log_path`, `wait_all_logs` (Tasks 1, 2).
- Produces:
  - `App::output_logs: HashMap<PaneId, PathBuf>` (the panes logging now; the source for menus and the icon)
  - `App::log_notice: Option<crate::export::ExportNotice>`
  - `pub enum LogMsg { Chosen { window: window::Id, pane: PaneId, terminal: Delivered<SharedTerminal>, path: Option<PathBuf> }, Ended { pane: PaneId, ended: LogEnded } }`
  - `App::toggle_log(&mut self, wid: Option<window::Id>, pane: Option<PaneId>) -> Task<Message>` (None pane = the active tab's focused pane)
  - `App::pane_logging(&self, pane: PaneId) -> bool`
  - `App::finish_logs(&mut self)` (stop every pane's log, then `wait_all_logs(LOG_FLUSH_WAIT)`), `const LOG_FLUSH_WAIT: Duration = Duration::from_secs(2)`

Behavior: `toggle_log` on a logging pane calls `stop_log` under the lock. Otherwise: page tabs and panes without a session (`Pane::session` is `None`) answer `This pane has nothing to log yet.`; a 0 scrollback setting answers the `NoScrollback` text; else open a save dialog built like `export::dialog` (sheet, default name `export::default_file_name`, filter `.txt` / `.ansi`, title `Log output to file`). `Chosen` runs `start_log` on the blocking pool; on success insert into `output_logs` and return `Task::perform(spawn_blocking(handle.wait))` mapped to `LogMsg::Ended`; on error set `log_notice` (Info) with the error text. `Ended` removes the pane and, with an error, sets `log_notice` (Error) `Logging stopped: <error>`. Closing panes needs no code: the terminal's drop finishes the log and `Ended` arrives. Every `iced::exit()` except `perf.rs` calls `finish_logs()` first. Setting scrollback to 0 stops every log and sets the `NoScrollback` notice.

- [ ] **Step 1: Write the failing tests** (`output_log.rs` `mod tests`, using the app test helpers the export tests use, `export.rs:410-440`)

```rust
#[test]
fn ended_removes_the_pane_and_reports_an_error() {
    // insert pane into output_logs, update(Message::Log(LogMsg::Ended { pane, ended: LogEnded { path, error: Some("disk full".into()) } }))
    // assert !app.pane_logging(pane) and app.log_notice.text == "Logging stopped: disk full"
}

#[test]
fn toggling_a_logging_pane_stops_it() { /* start a real log on a test pane's terminal, toggle: log_path() is None */ }

#[test]
fn two_panes_of_one_tab_log_to_two_files() { /* both in output_logs with their own paths */ }

#[test]
fn a_moved_pane_keeps_its_log() { /* TileToTab on a logging pane: pane_logging(pane) stays true */ }

#[test]
fn scrollback_zero_refuses_and_stops() { /* setting 0: toggle sets the NoScrollback notice; running logs stopped */ }

#[test]
fn the_palette_row_follows_the_focused_pane() { /* "Log output to file…" vs "Stop logging output" */ }

#[test]
fn finish_logs_flushes_the_screen() { /* log a pane, feed "tail" w/o newline, finish_logs: file ends with "tail\n" */ }
```

- [ ] **Step 2: Run them to verify they fail**

Run: `cargo test -p fbterm output_log`
Expected: compile errors.

- [ ] **Step 3: Implement** the interfaces and behavior above; add `log_output` to every list `ExportTab` is in (`keys.rs`, `actions.rs:377`) so Settings > Keyboard shows it.

- [ ] **Step 4: Run the tests**

Run: `cargo test -p fbterm-config && cargo test -p fbterm`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/fbterm crates/fbterm-config
git commit -m "feat: log a pane's output to a file"
```

### Task 4: Tab menu item and tab icon (`fbterm`)

**Files:**
- Modify: `crates/fbterm/src/context_menu.rs` (`MenuItem::LogOutput`, `MenuItem::StopLog`; titles `Log output to file…`, `Stop logging output`; `for_tab` gets `log: Option<bool>`: None = no item (page tab), Some(logging))
- Modify: `crates/fbterm/src/tab_menu.rs` (pass the focused pane's state; chord shown on the active tab like `RenameTab`; dispatch to `toggle_log(Some(wid), Some(focused pane))`)
- Modify: `crates/fbterm/src/ui.rs` (`ICON_LOG` constant), `dev/subset-icons.sh` (add `file-text` to `ICONS`, rerun; if the script cannot run offline, use the existing `ICON_FILE` and say so in the PR)
- Modify: `crates/fbterm/src/window.rs` (top-bar tab), `crates/fbterm/src/tab_sidebar.rs` (row)

**Interfaces:**
- Consumes: `App::output_logs`, `App::pane_logging`, `App::toggle_log` (Task 3).

Behavior: the item sits after `Copy password`, before `Close tab`. A tab with any pane in `output_logs` shows `ICON_LOG` at 12 px in `text_muted` before its title (top bar and sidebar), hidden at `TAB_TIGHT_WIDTH`; its tooltip lists the file names (`Logging to <file name>`, one line per pane), using the sidebar's `tip` and the bar's existing tooltip mechanism. Account for the icon's width in `label_width` / `strip_layout` so titles clip correctly.

- [ ] **Step 1: Write the failing tests**

```rust
// tab_menu.rs tests
#[test]
fn the_tab_menu_offers_logging_for_terminal_tabs_only() {
    // terminal tab: items contain (MenuItem::LogOutput, true) before CloseTab; page tab: neither item
}
#[test]
fn the_tab_menu_offers_stop_while_the_focused_pane_logs() { /* (MenuItem::StopLog, true) */ }
// tab_sidebar.rs tests
#[test]
fn a_logging_tab_leaves_room_for_its_icon() { /* label_width with the icon < without */ }
```

- [ ] **Step 2: Run them to verify they fail**

Run: `cargo test -p fbterm tab_menu tab_sidebar`
Expected: FAIL.

- [ ] **Step 3: Implement** as above.

- [ ] **Step 4: Run the tests and look at it**

Run: `cargo test -p fbterm`, then a screenshot: `FBTERM_CONFIG_DIR=$(mktemp -d) FBTERM_SECRETS=memory FBTERM_SCREENSHOT=/tmp/fbterm-log.png cargo run -p fbterm` is not enough on its own (no log running); add a debug-only aid `FBTERM_DEMO_LOG=<path>` that starts logging the first tab's focused pane to that path at startup, document it in `CLAUDE.md` Debug aids, and capture with tabs on top and with `FBTERM_TAB_BAR=left`.
Expected: icon visible before the title in both layouts, title clipped cleanly.

- [ ] **Step 5: Commit**

```bash
git add crates/fbterm dev/subset-icons.sh CLAUDE.md
git commit -m "feat: tab menu item and tab icon for output logs"
```

### Task 5: Docs

**Files:**
- Modify: the website page that documents `Export tab to file` (find with `grep -rl "Export tab" website/docs`): add a "Log output to file" section (per pane, file choice, history then new lines, `.txt`/`.ansi`, not restored, full-screen programs not logged, scrollback must be above 0)
- Modify: `CLAUDE.md` Gotchas: one bullet on the log hook (sliced feed only with a sink, stable-line watermark, writer thread, drop finishes the log, quit waits `LOG_FLUSH_WAIT`)
- Modify: spec status line to `Implemented on develop`

- [ ] **Step 1: Build the docs site**

Run: `cd website && npm run build`
Expected: success, no broken links.

- [ ] **Step 2: Full gate**

Run: `cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace`
Expected: all pass.

- [ ] **Step 3: Commit**

```bash
git add website CLAUDE.md docs
git commit -m "docs: pane output log"
```
