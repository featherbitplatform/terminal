# Tab output log: design

Date: 2026-11-27. Status: implemented on feature/tab-output-log.

## Intent

A user working in a tab whose output outgrows the scrollback (long builds, streaming logs) wants
to keep all of it. They turn on logging for that tab, pick a file, and from then on the file holds
the tab's whole history followed by everything the tab prints until logging stops. Suggested by a
colleague as "redirect a tab's stdout to a file"; the owner narrowed it to a per-tab choice with an
explicitly chosen file (2026-11-27).

## Goals

- A per-tab on/off: turning it on asks for a file, writes the existing history into it, then keeps
  appending new output as plain or colored text lines.
- The file reads like one long `Export tab to file`: same row formatting, same formats.
- Never slows the session: no disk I/O on the feeder or UI thread.
- Works for local and SSH tabs, and in background tabs (which never redraw).

## Non-goals

- No global setting, no default folder, no automatic log naming, no logging of every tab.
- No capture of full-screen programs (alternate screen: editors, pagers, TUIs). They never write
  to history, so they leave nothing in the log while running, just as in scrollback.
- No raw byte stream / replayable recording.
- Not restored at relaunch: quitting the app stops every log; the restored tab is not logging.

## Anti-goals

- A remote or local program must never start, stop or redirect a log (only a user action does).
- The file must never hold text that later changed on screen (progress bars, redrawn prompts).
- No periodic timer or redraw loop.

## Approaches considered

1. **Write a line when it scrolls into history (chosen by the owner).** After each parse, the
   terminal compares the grid's history counter (`Grid::scrolled_lines()`) with the last line it
   logged and hands the newly historic rows, formatted, to a writer thread. History rows never
   change, so the file is exact. Cost: the last screenful lags until it scrolls; stopping flushes it.
2. Write a line once the cursor has passed it. Almost live, but lines still on screen get redrawn
   (`\r` progress, prompt edits), so the file would hold stale or repeated versions. Rejected.
3. Drive it from the app on `Dirty`/redraw. Background tabs never redraw by design, so a busy
   hidden tab could push lines out of the scrollback before they are logged: the exact loss the
   feature exists to prevent. Rejected.

Format choice (owner, 2026-11-27): text lines like the export (option A), not the raw byte stream.

## Design

### Where it hooks

- `fbterm-term` gets a `log` module beside `export.rs`. `Terminal` holds an optional
  `OutputLog` (the sink). `Terminal::feed` is the single place every byte is parsed (the feeder,
  a held pane's release, `sized()`), so the hook goes right after `parser.advance` there, under
  the terminal lock the caller already holds.
- The hook is cheap when off (one `Option` check). When on, it reads `scrolled_lines()`; if it moved
  past the sink's watermark, it formats rows `[watermark, scrolled_lines)` (stable lines, as export
  and search address them) with export's `LineWriter`, which joins soft-wrapped rows and keeps
  SGR state across rows for `.ansi`, sends the bytes over a channel to the writer thread and moves
  the watermark. Formatting under the lock is bounded by one parse chunk's worth of rows.
- **No loss while `scrollback_lines` > 0 (owner, 2026-11-27, option b).** One `feed` can scroll
  thousands of rows (local shells read 64 KiB at a time; a held pane's release parses up to
  `HOLD_CAP`, 4 MiB, at once), more than the history may hold. So while a sink is installed,
  `feed` (and the hold release) parses in slices and runs the hook after each slice; a slice is
  small enough that it can never scroll more rows than the history holds (for example
  `scrollback_lines` bytes, since every new row needs at least one byte; the exact bound is the
  builder's). Splitting is safe: the parser is a byte-stream state machine. With no sink, `feed`
  is unchanged.
- With `scrollback_lines` = 0 nothing ever enters history, so starting a log is refused with a
  notice saying logging needs scrollback. Lowering `scrollback_lines` to 0 while logs run stops
  them with the same notice.
- The marker line `[fbterm: N lines not logged]` stays only as a safety net for rows lost anyway
  (a resize during the backfill, history trimmed by the user lowering `scrollback_lines`); it
  should not appear in normal use.
- Rejected (option c): feathercritty handing each row to an observer as it enters history. Exact
  even at scrollback 0, but a fork change for a case solved more cheaply above.
- Only the normal grid is logged. With the alternate screen up the normal grid's history does not
  grow, so nothing is written until the program exits.

### Per pane (owner, 2026-11-27)

A log belongs to one pane (its `Terminal`), not to the tab. Several panes of one tab may each log
to their own file. Actions act on the focused pane; the tab menu on a tab acts on that tab's
focused pane, and its label (`Log output to file…` / `Stop logging output`) follows that pane's
state. A pane moved to another tab or window, or merged, keeps its log (it lives on the
`Terminal`), and the tab icon follows it. The app keeps log state per pane.

### Starting

1. User action (see UI) on the focused pane, as export does (`export_tab` takes the focused
   pane).
2. A save dialog, a sheet on macOS, built like export's `dialog`. Offered formats: `.txt` and
   `.ansi`; the name decides, as in `ExportFormat`. Gzip formats are not offered for live logs
   (a gzip stream is unreadable until finished; a crash would leave a broken file). Default name:
   export's `default_file_name` (tab title and local time), with a `.txt` extension.
3. The file is created or truncated (the dialog already confirmed replacing).
4. Under the terminal lock: install the sink with watermark = current `scrolled_lines()`. From now
   on the hook logs every line that enters history.
5. The writer thread first writes the backfill: stable lines from the oldest history line up to the
   watermark, in `CHUNK_ROWS` chunks with the lock taken per chunk, exactly like
   `export_rows` (reuse it, parameterised by the end line). Live batches queue in the channel
   behind it, so the file stays in order. History rows evicted during the backfill are gone, as in
   export.

### While logging

- Writer thread: one per log (`fbterm-log-writer`), `BufWriter`, flushed after each batch so
  `tail -f` follows. A write error stops the log, closes the file and reports through the app
  (banner/notice like export's: `Logging stopped: <error>`).
- Resize: a column change reflows history, so stable lines shift. The hook then resets the
  watermark to the new `scrolled_lines()` and carries on. A few lines around the resize may be
  missing or repeated; accepted.
- Reconnect keeps the same `SharedTerminal` (`spawn_local_into`/`open_shell_into`), so the log
  continues across it.
- Clearing history (`CSI 3 J`, `RIS`) does not touch what was already logged.

### Stopping

Stops on: the user's toggle, closing the pane/tab/window, quitting. On stop the screen rows from
the watermark down to the cursor's line (inclusive when it holds text) are written once, so the
last screenful is in the file; then the writer flushes, closes and the thread ends. Quitting must
wait for that flush (bounded; it is a small write).

### UI

- An action `log_output` ("Log output to file…", no default chord) in `fbterm-config/src/keys.rs`,
  so it is in the palette and the Keyboard settings. While the focused pane is logging, the same
  action and its palette row read "Stop logging output".
- The tab menu (`tab_menu.rs`/`context_menu.rs`) gets the same item, both states.
- A tab with any logging pane shows a small Lucide icon (e.g. `file-text` or `circle-dot`, added
  through `dev/subset-icons.sh`) in the top-bar tab and the sidebar row; its tooltip lists the
  files being written. Exact glyph and placement are the builder's call within design-system v2.
- Product copy: no em-dashes, no emoji.

### Docs and tests

- Docs page section next to the export docs on the website; CHANGELOG line in the release.
- Unit tests in `fbterm-term`: history backfill then live lines in order; soft-wrapped line split
  across feeds becomes one line; `.ansi` keeps colors across batches; lines evicted before logging
  never happen while scrollback > 0 (a 4 MiB burst of one-byte lines with a small scrollback logs every line); resize resets the watermark; alternate screen writes nothing; stop flushes
  the screen up to the cursor; feed with no sink is unchanged.
- App tests: action toggles state per pane; two panes of one tab log to two files; a moved pane keeps its log; closing a logging pane stops its log; scrollback 0 refuses; a program cannot
  reach the toggle (no escape sequence path).

### Calls made while writing this (check them)

- A resize during the backfill (`export_rows` returns `Resized`) skips the rest of the backfill
  with the marker line instead of failing the log.
- Stopping while the alternate screen is up flushes the normal grid's screen, as export reads it.
- The backfill and the live writer share one `LineWriter`, so wrapping and SGR state continue
  across the seam.
- Quit waits for every log's final flush, bounded (a couple of seconds), then quits anyway.

## Left to the builder

- Exact default file suffix, icon glyph, notice wording (within the copy rules).
- Channel type and backpressure policy (bounded with drop-to-marker vs unbounded); it must never
  block `feed`.
- Whether the backfill reuses `export_rows` directly or via a small shared helper.
