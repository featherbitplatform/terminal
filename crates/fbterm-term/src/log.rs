//! A per-pane output log: while a pane logs, its whole history is written to a file the user
//! chose, and every line that later enters scrollback is appended to it, plain text or with
//! colors (the same row formatting as [`crate::export`]).
//!
//! [`start_log`] opens the file, computes the seam (the stable line where the backfill ends and
//! live lines begin, moved back so it never falls inside a soft-wrapped line) and installs the
//! sink on the terminal. The hook that formats rows as they enter history sends them as batches
//! over a channel to the log's writer thread, named `fbterm-log-writer`; that thread writes the
//! history below the seam first, locking the terminal once per [`crate::export::CHUNK_ROWS`]
//! rows exactly like an export run, so batches queued behind it keep the file in order. A feed
//! never blocks on the log and no disk I/O happens under the terminal lock or on the feeder or
//! UI thread. [`wait_all_logs`] waits for every running log's final flush.

use crate::export;
use crate::{ExportFormat, SharedTerminal, TermMode, Terminal};
use feathercritty::grid::{Dimensions, RowReader};
use feathercritty::index::Line;
use parking_lot::{Condvar, Mutex};
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Weak};
use std::thread;
use std::time::{Duration, Instant};

/// How many writer threads are still running. [`wait_all_logs`] parks on the condvar until
/// this reaches zero.
static RUNNING: Mutex<usize> = Mutex::new(0);
static RUNNERS: Condvar = Condvar::new();

/// The next log's id: one per [`start_log`] that gets a writer, never reused. A pane's record
/// of its running log and the writer's [`LogEnded`] carry the same id, so an older log's late
/// report cannot end a newer one that chose the same file (see [`LogHandle::id`]).
static NEXT_LOG_ID: AtomicU64 = AtomicU64::new(1);

/// The lock every test that runs a log writer takes, in this crate and in the app.
/// [`wait_all_logs`] answers for *every* writer in the process, so two log tests running side
/// by side cannot each wait for only their own: one test's live writer makes another's wait
/// report false, and makes the wait that expects a live writer report true for the wrong
/// reason. Production code never touches this; it is public, and not `#[cfg(test)]`, only so
/// the app's tests reach this very lock through the crate they link.
#[doc(hidden)]
pub static LOG_TEST_LOCK: Mutex<()> = Mutex::new(());

/// Why a log could not be started.
#[derive(Debug)]
pub enum LogError {
    /// The name asks for gzip compression: a live log must stay readable while it runs, and
    /// a crash would leave a compressed file that reads as nothing.
    Compressed,
    /// With scrollback at 0 the normal screen keeps no history, so only what is on screen at
    /// stop time could ever be written.
    NoScrollback,
    /// This pane already has a log running.
    AlreadyLogging,
    /// The file could not be opened.
    Io(io::Error),
}

impl std::fmt::Display for LogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Compressed => f.write_str("Logs are written as .txt or .ansi."),
            Self::NoScrollback => {
                f.write_str("Logging needs scrollback; set Scrollback lines above 0.")
            }
            Self::AlreadyLogging => f.write_str("This pane is already logging."),
            Self::Io(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for LogError {}

impl From<io::Error> for LogError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// What a finished log reports.
#[derive(Debug)]
pub struct LogEnded {
    /// This log's id, the one [`LogHandle::id`] carries: who a pane should let end its
    /// current log and who is an old log's late report (two logs of one pane can name one
    /// file, and a path alone cannot tell their ends apart).
    pub id: u64,
    /// The file that was written.
    pub path: PathBuf,
    /// Why the writer stopped: `None` when the file got everything.
    pub error: Option<String>,
}

/// A running log. Dropping the handle does not stop the log; [`Self::wait`] blocks until the
/// writer thread has flushed and closed the file.
#[derive(Debug)]
pub struct LogHandle {
    /// This log's process-unique id: the started log's [`LogEnded`] carries the same one, so
    /// a record of the running log can tell its own end from an older log's late report.
    pub id: u64,
    path: PathBuf,
    done: Receiver<LogEnded>,
}

impl LogHandle {
    /// Wait for this log's writer to end and report what it wrote.
    pub fn wait(self) -> LogEnded {
        let Self { id, path, done } = self;
        done.recv().unwrap_or(LogEnded {
            id,
            path,
            error: Some("the log writer stopped without reporting its end".into()),
        })
    }
}

/// Wait up to `timeout` for every log writer still running to end; `true` when they all ended
/// in time. Quitting calls this so no final flush is lost ([`LogHandle::wait`] covers one log;
/// this covers all of them at once).
pub fn wait_all_logs(timeout: Duration) -> bool {
    let mut running = RUNNING.lock();
    let start = Instant::now();
    while *running > 0 {
        let Some(left) = timeout.checked_sub(start.elapsed()) else {
            return false;
        };
        if RUNNERS.wait_for(&mut running, left).timed_out() {
            return *running == 0;
        }
    }
    true
}

/// What a pane hands its writer thread: formatted text, and the word to close the file.
pub(crate) enum Batch {
    Text(String),
    Finish,
}

/// The running log's home on the terminal: what the live hook reaches under the terminal lock
/// and the channel to the writer thread.
pub(crate) struct Sink {
    pub(crate) path: PathBuf,
    pub(crate) tx: Sender<Batch>,
    /// The next stable line to log: rows below it are already in the file (or marked gone).
    pub(crate) watermark: i64,
    /// The row formatter shared by every batch after the seam, so a wrapped line continues and
    /// (with colors) the SGR style continues across batches.
    pub(crate) lines: export::LineWriter,
}

/// Start writing `terminal`'s output to `path`: the file is created or truncated (the save
/// dialog already confirmed replacing), the history below the seam is written to it, and every
/// row that later enters scrollback is appended, plain text or with colors as `format` says.
/// Gzip names are refused (a live log must stay readable), and so are a pane that already
/// logs or keeps no scrollback to log from: both checks run before the file is touched (and
/// again under the install lock), so a refused start never truncates a running log's file.
pub fn start_log(
    terminal: &SharedTerminal,
    path: &Path,
    format: ExportFormat,
) -> Result<LogHandle, LogError> {
    if format.gzip() {
        return Err(LogError::Compressed);
    }
    // Refuse a busy or history-less pane before opening: this very path may be the running
    // log's own file, and a refused call must not truncate it. The pane can change between
    // this lock and the install lock, so the checks run again there; in that window the file
    // is already open, and replacing it is what the save dialog confirmed.
    {
        let t = terminal.lock();
        if t.log.is_some() {
            return Err(LogError::AlreadyLogging);
        }
        if t.scrollback_limit() == 0 {
            return Err(LogError::NoScrollback);
        }
    }
    // Create or truncate outside the lock: the pane keeps running while the file opens,
    // and opening is the one step that can fail on the caller.
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .map_err(LogError::Io)?;
    let weak = Arc::downgrade(terminal);
    // Batches must never block a feed and a live log never drops one, so the queue is the
    // unbounded flavor: on this toolchain `channel` is unbounded (std's old `channel(size)`
    // and `unbounded_channel` are gone).
    let (tx, rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let start = {
        let mut t = terminal.lock();
        if t.log.is_some() {
            // The window the pre-check left open: a log started on this pane since. It keeps
            // running; this call is refused, and its already-opened (empty) file stays put.
            return Err(LogError::AlreadyLogging);
        }
        if t.scrollback_limit() == 0 {
            return Err(LogError::NoScrollback);
        }
        let seam = seam_line(&t);
        // Where this lock leaves the backfill, seam together with the oldest line below it
        // and the width the seam was cut for: a resize in the gap before the writer thread
        // reaches its own first lock must match against all three there (see [`backfill`]).
        let g = export::normal_grid(&t);
        let start = BackfillStart {
            seam,
            oldest: g.scrolled_lines() - g.history_size() as i64,
            cols: g.columns(),
        };
        t.log = Some(Sink {
            path: path.to_path_buf(),
            tx,
            watermark: seam,
            lines: export::LineWriter::new(format.colors()),
        });
        start
    };
    let colors = format.colors();
    let log_path = path.to_path_buf();
    // Count the writer before spawning it: wait_all_logs must never read zero just because the
    // thread has not started running yet. The id is dealt with the spawn: this log and only
    // this log answers with it, from here to its `LogEnded`.
    *RUNNING.lock() += 1;
    let id = NEXT_LOG_ID.fetch_add(1, Ordering::Relaxed);
    let spawned = thread::Builder::new()
        .name("fbterm-log-writer".into())
        .spawn(move || {
            run_writer(
                weak,
                rx,
                file,
                colors,
                start,
                Report {
                    id,
                    path: log_path,
                    done: done_tx,
                },
            )
        });
    if let Err(e) = spawned {
        let mut running = RUNNING.lock();
        *running -= 1;
        drop(running);
        RUNNERS.notify_all();
        terminal.lock().log = None;
        return Err(LogError::Io(e));
    }
    Ok(LogHandle {
        id,
        path: path.to_path_buf(),
        done: done_rx,
    })
}

/// The seam: the stable line where the backfill ends and live rows begin. It is the grid's
/// `scrolled_lines()` moved back while the row above it wraps, so the seam starts a logical
/// line: the backfill then never leaves a line half-written, and no row reaches the file twice.
/// The oldest history line is the floor; it may itself start mid-line (its head left with the
/// rows before it, as in an export).
fn seam_line(t: &Terminal) -> i64 {
    let g = export::normal_grid(t);
    let scrolled = g.scrolled_lines();
    let oldest = scrolled - g.history_size() as i64;
    let mut seam = scrolled;
    while seam > oldest {
        let line = seam - 1 - scrolled;
        if !g.wraps(Line(line as i32)) {
            break;
        }
        seam -= 1;
    }
    seam
}

/// The writer's end report: which log it is about (the id [`start_log`] dealt, the same one
/// [`LogHandle::id`] carries), the file it wrote, and the channel its [`LogEnded`] goes to.
struct Report {
    id: u64,
    path: PathBuf,
    done: Sender<LogEnded>,
}

/// The `fbterm-log-writer` thread: the history below the seam, then every batch as it arrives,
/// flushed each time so `tail -f` follows, until `Finish`, the channel closing or a write error
/// (after which the pane carries on and later sends simply fail). The terminal is held weakly:
/// when the pane closes, its sink ends the log as the terminal drops and the queued batches are
/// still written.
fn run_writer(
    term: Weak<Mutex<Terminal>>,
    rx: Receiver<Batch>,
    file: File,
    colors: bool,
    start: BackfillStart,
    report: Report,
) {
    let Report { id, path, done } = report;
    let mut out = BufWriter::new(file);
    let mut error: Option<String> = None;
    backfill(
        &term,
        &mut out,
        colors,
        &start,
        export::CHUNK_ROWS,
        &mut BackfillHooks {
            before: &mut || {},
            between: &mut || {},
        },
        &mut error,
    );
    while error.is_none() {
        match rx.recv() {
            Ok(Batch::Text(text)) => {
                if let Err(e) = write_flush(&mut out, &text) {
                    error = Some(e.to_string());
                }
            }
            Ok(Batch::Finish) => break,
            // The pane dropped its sink without saying Finish: nothing more is coming.
            Err(_) => break,
        }
    }
    // Let go of the receiver first: once this writer reports its end, a send reaching this
    // log must fail immediately (that failure is what drops the sink), and queued batches
    // are gone either way.
    drop(rx);
    // Flush the remainder and close the file before reporting: after wait() the caller reads
    // or removes this path.
    drop(out);
    let mut running = RUNNING.lock();
    *running -= 1;
    drop(running);
    RUNNERS.notify_all();
    let _ = done.send(LogEnded { id, path, error });
}

/// The grid as [`start_log`]'s lock left it for the backfill: the seam, the oldest stable
/// line below it, and the width the seam was computed at — all recorded in that one lock.
/// A resize that runs in the gap between that lock and the backfill's own first lock
/// changes what the run finds against all three at once; every difference is the run's to
/// account for (see [`backfill`]).
struct BackfillStart {
    seam: i64,
    oldest: i64,
    cols: usize,
}

/// The points where [`backfill`] calls its driver back with the terminal lock released.
/// [`start_log`]'s writer has nothing to do at either; the tests plant their work in the
/// windows a production run leaves open: a resize or a history cut before the first lock,
/// a terminal dropped before the first lock or between chunks.
struct BackfillHooks<'a> {
    before: &'a mut dyn FnMut(),
    between: &'a mut dyn FnMut(),
}

/// Stable lines `[oldest history line, seam)` written to `out`: `chunk` rows at a time, the
/// terminal locked and released exactly like an export run, with `hooks.before` called once
/// before the first lock and `hooks.between` after every chunk (both with the lock
/// released) — [`start_log`]'s writer uses [`export::CHUNK_ROWS`], nothing before and
/// nothing between; the resize tests drive tiny chunks and resize or drop the terminal in
/// the hooks, as `export`'s does. `start` is where [`start_log`]'s lock left the run: when
/// the width differs at this run's first lock a resize ran in that gap and reflowed the
/// very rows below the seam unseen, so the run ends exactly like a resize between chunks —
/// counting too the rows the reflow dropped off the oldest end, which `write_stable_rows`
/// will never find here and a bare `seam - next` would not cover. Formats through a
/// `LineWriter` of this thread's own: the seam
/// is a line boundary, so the batches that follow need no state from this writer, and the
/// thread never touches the terminal lock while a batch could arrive. A resize mid-backfill
/// reflowed the rows, so the rest of the history gets the not-logged marker and the live rows
/// carry on (the design accepts the lines lost around a resize); rows the history already
/// dropped — before this run's first lock, since the first lock counts what stands above the
/// recorded start, or during the chunks, since `write_stable_rows` reports what its reads
/// miss — and rows a pane that closed mid-run never let the run reach, enter the marker too.
fn backfill(
    term: &Weak<Mutex<Terminal>>,
    out: &mut BufWriter<File>,
    colors: bool,
    start: &BackfillStart,
    chunk: i64,
    hooks: &mut BackfillHooks,
    error: &mut Option<String>,
) {
    (hooks.before)();
    // The pane closed before this run got the terminal: the whole below-seam range it was
    // meant to write — `[oldest, seam)` as recorded — is gone with the pane, and the file
    // ends with the marker naming it, ahead of whatever the stop's batches carry. Silent
    // here would read as "nothing to log" in a file that only holds live batches.
    let Some(arc) = term.upgrade() else {
        let missing = start.seam - start.oldest;
        if missing > 0
            && let Err(e) = write_flush(out, &not_logged(missing))
        {
            *error = Some(e.to_string());
        }
        return;
    };
    // One lock fixes what the run addresses: the width every row is formatted for, and the
    // oldest stable line still in the history.
    let (cols, mut next) = {
        let t = arc.lock();
        let g = export::normal_grid(&t);
        let scrolled = g.scrolled_lines();
        (g.columns(), scrolled - g.history_size() as i64)
    };
    drop(arc);
    let seam = start.seam;
    let mut lines = export::LineWriter::new(colors);
    let mut reader = RowReader::new();
    let mut buf = String::new();
    let mut resized = cols != start.cols;
    // A resize between `start_log`'s seam lock and this lock reflowed the below-seam rows at
    // a width the seam never counted: at this run's first lock the difference is treated
    // exactly like the between-chunks resize below — the run ends here, and its whole
    // below-seam range enters the marker. And so do the rows that are simply gone: lowering
    // `scrollback_lines`, or a full scrollback evicting under streaming output, moves the
    // history's oldest line up in that gap, and every row between the recorded start and
    // this lock's `next` stands below all the rows the run can still read — resized or not,
    // `write_stable_rows` will never find them from here. The recorded start says how many
    // the run was meant to address, so every line `next` stood above it enters the marker
    // now, capped at that range and placed ahead of the run's first rows because these are
    // the file's oldest omissions; counting them once, before the resize check, keeps the
    // resize path below from counting them a second time.
    let cut = (next - start.oldest).max(0).min(seam - start.oldest);
    if cut > 0 {
        buf.push_str(&not_logged(cut));
    }
    let mut skipped = 0i64;
    let mut pane_gone = false;
    while !resized && next < seam && error.is_none() {
        let stop = (next + chunk.max(1)).min(seam);
        // The pane closed between chunks: the terminal, and with it these history rows, is
        // gone for good. The stop already queued its batches; this run ends and names the
        // rows it never reached.
        let Some(arc) = term.upgrade() else {
            pane_gone = true;
            break;
        };
        {
            let t = arc.lock();
            let g = export::normal_grid(&t);
            if g.columns() != cols {
                resized = true;
                break;
            }
            skipped +=
                export::write_stable_rows(g, &mut lines, &mut reader, cols, next, stop, &mut buf);
        }
        next = stop;
        if let Err(e) = write_flush(out, &buf) {
            *error = Some(e.to_string());
        }
        buf.clear();
        if next < seam && error.is_none() {
            (hooks.between)();
        }
    }
    // End the run at a line boundary: the seam is a cut, not an end (live lines always
    // follow it), so the empty lines held back go out now and no style is left hanging open
    // across the cut; finish then closes a wrapped row, if a resize stopped the run mid-line.
    lines.seal(&mut buf);
    lines.finish(&mut buf);
    let missing = skipped + if resized || pane_gone { seam - next } else { 0 };
    if missing > 0 {
        buf.push_str(&not_logged(missing));
    }
    if !buf.is_empty()
        && error.is_none()
        && let Err(e) = write_flush(out, &buf)
    {
        *error = Some(e.to_string());
    }
    // The run read every history block: let go of what the read cache kept of them, once,
    // exactly like [`export::export_chunked`] does after its reads.
    if let Some(arc) = term.upgrade() {
        arc.lock().drop_history_cache();
    }
}

/// The marker line naming rows the log will never hold (a resize during the backfill, history
/// trimmed by the user lowering `scrollback_lines`); it never appears in normal use.
fn not_logged(lines: i64) -> String {
    format!("[fbterm: {lines} lines not logged]\n")
}

/// One batch to disk and flushed. A log file that `tail -f` cannot follow is not logging.
fn write_flush(out: &mut BufWriter<File>, text: &str) -> io::Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    out.write_all(text.as_bytes())?;
    out.flush()
}

/// Format the rows that newly entered history (stable lines from the sink's watermark to the
/// normal grid's current `scrolled_lines()`) into one batch and advance the watermark; rows
/// the history dropped below it are reported as not logged. On the alternate screen the normal
/// grid's history does not move, so there is nothing to send. A failed send (the writer is
/// gone) drops the sink, so nothing more is queued.
///
/// The parse path (see [`Terminal::feed`] and [`Terminal::sized`]) calls this after every
/// slice, so a burst larger than the scrollback is logged whole; [`stop`] and
/// [`resize_cut`] call it on their way out.
pub(crate) fn log_new_rows(t: &mut Terminal) {
    let alt = t.mode().contains(TermMode::ALT_SCREEN);
    let Some(sink) = t.log.as_mut() else { return };
    let g = if alt {
        t.term.inactive_grid()
    } else {
        t.term.grid()
    };
    let from = sink.watermark;
    let to = g.scrolled_lines();
    let mut buf = String::new();
    let mut skipped = 0;
    if to > from {
        let mut reader = RowReader::new();
        skipped = export::write_stable_rows(
            g,
            &mut sink.lines,
            &mut reader,
            g.columns(),
            from,
            to,
            &mut buf,
        );
        sink.watermark = to;
    }
    if skipped > 0 {
        buf.insert_str(0, &not_logged(skipped));
    }
    let failed = !buf.is_empty() && sink.tx.send(Batch::Text(buf)).is_err();
    if failed {
        t.log = None;
    }
}

/// End this pane's log: write the rows that newly entered history, then the normal screen's rows
/// from the watermark down to the cursor's row and on down through every row that line is still
/// wrapped onto. The cursor's row is where the screen ends, not where the cursor's line ends: a
/// row that soft-wraps carries the rest of its line onto the rows below, so the flush follows the
/// wrap flags down, staying inside the screen (its rows are all the grid holds). Rows above the
/// cursor are history the hook already wrote (or that the backfill wrote), and below the cursor's
/// line there is nothing yet. This is the normal screen even while the alternate screen is up (the
/// grid behind it, with the cursor where the alternate screen found it), exactly as an export
/// reads it. The blank a wrapped line ends with, and the blank lines held back waiting for
/// content, stay out: a file ending in them would claim the screen held blank rows it does not
/// show as content, and with colors the reset an open line owes is written at its end. Tell the
/// writer to flush and close, drop the sink, and report whether this pane was logging at all.
pub(crate) fn stop(t: &mut Terminal) -> bool {
    log_new_rows(t);
    let Some(mut sink) = t.log.take() else {
        return false;
    };
    let mut buf = String::new();
    {
        let g = export::normal_grid(t);
        let scrolled = g.scrolled_lines();
        let bottom = scrolled + g.screen_lines() as i64;
        let mut end = scrolled + i64::from(g.cursor.point.line.0) + 1;
        while end < bottom && g.wraps(Line((end - scrolled - 1) as i32)) {
            end += 1;
        }
        if end > sink.watermark {
            let mut reader = RowReader::new();
            let skipped = export::write_stable_rows(
                g,
                &mut sink.lines,
                &mut reader,
                g.columns(),
                sink.watermark,
                end,
                &mut buf,
            );
            if skipped > 0 {
                buf.insert_str(0, &not_logged(skipped));
            }
        }
    }
    // Close a line the flush left half-written: `finish` writes the open line with its trailing
    // blanks trimmed, its closing reset, and its newline, and drops the blank lines it was
    // holding back. Nothing is open when the flush stopped at an unwrapped row, which is every
    // row a wrapped line ends on, so this is only the last row a screenful of wraps ends on.
    sink.lines.finish(&mut buf);
    let _ = sink.tx.send(Batch::Text(buf));
    let _ = sink.tx.send(Batch::Finish);
    true
}

/// A resize reflowed the grid, and the live batch was mid-line at the reflow: the line it was
/// building will not continue as it started. Seal it as the file's end at the old width (the
/// colors close in order, and the held-back blanks go out so none is lost at the cut), end a
/// wrapped row it left open, send the batch, and move the watermark to the new seam — every
/// reflowed row at or above the cursor was written once and will be written whole again from
/// the new width, as the file's two halves meet at the seam exactly once. A long wrapped line
/// that breaks into more rows at the new width is written whole on both sides of the seam, so
/// the file can show such a line twice across a width change — the design accepts it. So too
/// can a resize that grows rows while shrinking columns repeat rows the height change pulls
/// back down from history: once the seam re-anchors at the larger viewport, those rows fall
/// above it again and are written a second time from the new width.
pub(crate) fn resize_cut(t: &mut Terminal) {
    let seam = seam_line(t);
    let Some(sink) = t.log.as_mut() else { return };
    let mut buf = String::new();
    sink.lines.seal(&mut buf);
    sink.lines.finish(&mut buf);
    sink.watermark = seam;
    if !buf.is_empty() && sink.tx.send(Batch::Text(buf)).is_err() {
        t.log = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GridSize;
    use crate::cold_tests;

    /// A shared terminal fed `bytes` at `cols` by `rows` with `scrollback` lines of scrollback
    /// (like `export`'s helper; the scrollback is a choice here because a log cares about it).
    fn term(cols: u16, rows: u16, scrollback: usize, bytes: &[u8]) -> SharedTerminal {
        let mut t = Terminal::new(
            GridSize {
                cols,
                rows,
                cell_width: 8.0,
                cell_height: 16.0,
                scale: 1.0,
            },
            scrollback,
        );
        t.feed(bytes);
        Arc::new(Mutex::new(t))
    }

    /// A log file in the system temp folder, named with the process id and the test's own name
    /// so no other run can clash with it.
    fn tmp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("fbterm-log-{}-{name}", std::process::id()))
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
    }

    #[test]
    fn backfill_writes_history_then_live_lines_in_order() {
        let _guard = LOG_TEST_LOCK.lock();
        let t = term(20, 3, 1000, b"a1\r\na2\r\na3\r\na4\r\na5");
        let path = tmp("order.txt");
        let h = start_log(&t, &path, ExportFormat::Plain).unwrap();
        // The trailing newlines scroll every live line into history before the stop, so this
        // test never depends on which screen rows the stop flush happened to add (the blank
        // rows it flushes are dropped as trailing blanks).
        t.lock().feed(b"\r\nb1\r\nb2\r\nb3\r\nb4\r\n\r\n\r\n");
        assert!(t.lock().stop_log(), "the ordered pane was not logging");
        let ended = h.wait();
        assert_eq!(
            ended.error, None,
            "the log stopped early with: {:?}",
            ended.error
        );
        let got = read(&path);
        assert_eq!(
            got, "a1\na2\na3\na4\na5\nb1\nb2\nb3\nb4\n",
            "log file content: {got}"
        );
        std::fs::remove_file(&path).unwrap();
    }

    /// An export run lets go of the history read cache when done (`export`'s test of the same
    /// name); a log backfill reads the same blocks and must do the same.
    #[test]
    fn the_backfill_drops_the_history_read_cache() {
        let _guard = LOG_TEST_LOCK.lock();
        let t = term(20, 3, 1000, b"c1\r\nc2\r\nc3\r\nc4");
        let path = tmp("cache.txt");
        let before = t.lock().cache_drops;
        let h = start_log(&t, &path, ExportFormat::Plain).unwrap();
        assert!(t.lock().stop_log(), "the cache pane was not logging");
        let ended = h.wait();
        assert_eq!(
            ended.error, None,
            "the cache test log stopped early with: {:?}",
            ended.error
        );
        assert_eq!(
            t.lock().cache_drops,
            before + 1,
            "expected the backfill to drop the history read cache once"
        );
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn gzip_names_are_refused() {
        let _guard = LOG_TEST_LOCK.lock();
        let t = term(20, 3, 1000, b"");
        let path = tmp("x.txt.gz");
        let err = start_log(&t, &path, ExportFormat::PlainGz);
        assert!(
            matches!(err, Err(LogError::Compressed)),
            "expected Compressed for a gzip name, got: {err:?}"
        );
        assert!(!path.exists(), "a refused log left a file behind");
    }

    #[test]
    fn zero_scrollback_is_refused() {
        let _guard = LOG_TEST_LOCK.lock();
        let t = term(20, 3, 0, b"");
        let path = tmp("z.txt");
        // The save dialog created the file before this call; the refusal happens before the
        // open, so it leaves the file, and the pane, untouched.
        std::fs::write(&path, "dialog\n").unwrap();
        let err = start_log(&t, &path, ExportFormat::Plain);
        assert!(
            matches!(err, Err(LogError::NoScrollback)),
            "expected NoScrollback for scrollback 0, got: {err:?}"
        );
        let got = read(&path);
        assert_eq!(
            got, "dialog\n",
            "a refused start changed the confirmed file: {got}"
        );
        assert!(
            t.lock().log_path().is_none(),
            "a refused log left a sink behind"
        );
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_second_log_on_the_same_terminal_is_refused() {
        let _guard = LOG_TEST_LOCK.lock();
        let t = term(20, 3, 1000, b"one\r\ntwo");
        let first = tmp("first.txt");
        let second = tmp("second.txt");
        let h = start_log(&t, &first, ExportFormat::Plain).unwrap();
        let err = start_log(&t, &second, ExportFormat::Plain);
        assert!(
            matches!(err, Err(LogError::AlreadyLogging)),
            "expected AlreadyLogging on the same terminal, got: {err:?}"
        );
        t.lock().stop_log();
        let ended = h.wait();
        assert_eq!(
            ended.error, None,
            "the first log stopped early with: {:?}",
            ended.error
        );
        let got = read(&first);
        // Nothing scrolled into history while this log ran; the stop flush writes the
        // screen rows down to the cursor, which is all the file holds.
        assert_eq!(got, "one\ntwo\n", "the first log file holds: {got}");
        // The refused call checked the pane before opening, so it never created its file.
        assert!(
            !second.exists(),
            "a refused start created the second file anyway"
        );
        std::fs::remove_file(&first).unwrap();
    }

    #[test]
    fn a_refused_start_does_not_touch_the_running_logs_file() {
        let _guard = LOG_TEST_LOCK.lock();
        // A second start on the pane that already logs to the same path must be refused
        // before the file is opened. The running log has written nothing this far (nothing
        // was fed since it started), so only the refused call's open could lose "keep me".
        let t = term(20, 3, 1000, b"one\r\ntwo");
        let path = tmp("keep.txt");
        let h = start_log(&t, &path, ExportFormat::Plain).unwrap();
        std::fs::write(&path, "keep me\n").unwrap();
        let err = start_log(&t, &path, ExportFormat::Plain);
        assert!(
            matches!(err, Err(LogError::AlreadyLogging)),
            "expected AlreadyLogging on the logging pane's own path, got: {err:?}"
        );
        let got = read(&path);
        assert_eq!(
            got, "keep me\n",
            "a refused start left the running log's file holding: {got}"
        );
        t.lock().stop_log();
        let ended = h.wait();
        assert_eq!(
            ended.error, None,
            "the running log stopped early with: {:?}",
            ended.error
        );
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn seam_starts_a_logical_line() {
        let _guard = LOG_TEST_LOCK.lock();
        // 10 columns: one 25-character line soft-wraps onto three rows. A newline first scrolls
        // its first row into history, so the wrapped line straddles the history/screen boundary
        // when the log starts: the seam must move back to where the line starts, so the file
        // holds that line once, unbroken.
        let t = term(10, 3, 1000, b"ABCDEFGHIJKLMNOPQRSTUVWXY");
        let path = tmp("seam.txt");
        t.lock().feed(b"\r\n");
        let h = start_log(&t, &path, ExportFormat::Plain).unwrap();
        // Scroll the rest of the wrapped line into history; the stop's screen flush closes
        // the open line if any of it were still on screen.
        t.lock().feed(b"\r\n\r\n");
        assert!(t.lock().stop_log(), "the seam pane was not logging");
        let ended = h.wait();
        assert_eq!(
            ended.error, None,
            "the seam log stopped early with: {:?}",
            ended.error
        );
        let got = read(&path);
        assert_eq!(
            got, "ABCDEFGHIJKLMNOPQRSTUVWXY\n",
            "the seam log holds: {got}"
        );
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn blank_lines_before_the_seam_are_logged() {
        let _guard = LOG_TEST_LOCK.lock();
        // "a", two blank lines, then "b": the three history rows all sit below the seam
        // (the blank rows scrolled in before "b" became the live row). The backfill trims
        // them as trailing blanks of its own run, but the seam is a cut mid-log: the blanks
        // sit between "a" and the live lines, so they must reach the file.
        let t = term(20, 3, 1000, b"a\r\n\r\n\r\n\r\n\r\nb");
        let path = tmp("blanks.txt");
        let h = start_log(&t, &path, ExportFormat::Plain).unwrap();
        assert!(t.lock().stop_log(), "the blanks pane was not logging");
        let ended = h.wait();
        assert_eq!(
            ended.error, None,
            "the blank log stopped early with: {:?}",
            ended.error
        );
        let got = read(&path);
        // The backfill writes history ("a" and its two scrolled blank rows) at the seam; the
        // stop flush adds the screen's blank rows and "b" - every blank row the pane held,
        // once each, and the blank screen rows under the cursor none at all (trailing).
        assert_eq!(got, "a\n\n\n\n\nb\n", "the blank seam log holds: {got:?}");
        std::fs::remove_file(&path).unwrap();
    }

    /// The chunk loop's resize detection can end the backfill with a wrapped line left open.
    /// The run is driven like `export`'s resize test (one-row chunks, the resize in the
    /// between-chunks hook), so the cut lands mid-line deterministically: the open line's
    /// colors must close before the not-logged marker, and nothing may leave an SGR open.
    #[test]
    fn the_resized_backfill_closes_the_open_line_colors() {
        let _guard = LOG_TEST_LOCK.lock();
        // 10 columns: a red line wraps ("ab" is its plain continuation), and the newlines
        // scroll both rows into history: the seam sits behind them, the first chunk formats
        // the red row and leaves the line open, and the hook then reflows the grid to 12.
        let t = term(10, 3, 1000, b"\x1b[31m0123456789\x1b[0mab\r\n\r\n\r\n");
        let path = tmp("resized.txt");
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        let mut out = BufWriter::new(file);
        let weak = Arc::downgrade(&t);
        let seam = seam_line(&t.lock());
        assert_eq!(seam, 2, "the two history rows sit below the seam");
        let mut error = None;
        backfill(
            &weak,
            &mut out,
            true,
            &BackfillStart {
                seam,
                oldest: 0,
                cols: 10,
            },
            1,
            &mut BackfillHooks {
                before: &mut || {},
                between: &mut || {
                    if let Some(arc) = weak.upgrade() {
                        arc.lock().resize(crate::cold_tests::size(12, 3));
                    }
                },
            },
            &mut error,
        );
        drop(out);
        assert_eq!(
            error, None,
            "the resized backfill stopped early with: {error:?}"
        );
        let got = read(&path);
        assert!(
            got.ends_with("\x1b[0m\n[fbterm: 1 lines not logged]\n"),
            "resized backfill file: {got:?}"
        );
        assert_eq!(
            got.matches("\x1b[").count(),
            2,
            "resized backfill escape count: {got:?}"
        );
        std::fs::remove_file(&path).unwrap();
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_write_error_ends_the_log_with_its_message() {
        let _guard = LOG_TEST_LOCK.lock();
        // A device that answers every write with an error: Linux has /dev/full (no space
        // left); macOS refuses writes to /dev/urandom. Windows has no portable way to make an
        // already-open log file start failing mid-run, so the writer error path is tested on
        // Unix only (there a plain deleted directory would not fail either: POSIX lets writes
        // through to the unlinked file).
        #[cfg(target_os = "macos")]
        let full = Path::new("/dev/urandom");
        #[cfg(not(target_os = "macos"))]
        let full = Path::new("/dev/full");
        let t = term(20, 3, 1000, b"first\r\nsecond\r\nthird\r\nfourth");
        let h = start_log(&t, full, ExportFormat::Plain).unwrap();
        // The writer is ending on its own (the backfill write failed) with no stop helper
        // involved, and once its end is reported its receiver is dropped: a bounded wait
        // first, so a future change that swallowed the error fails here instead of hanging.
        assert!(
            wait_all_logs(Duration::from_secs(5)),
            "expected the errored writer to report its end without a stop helper"
        );
        // Feed rows into history while the sink is still installed: the live hook's send to
        // the gone writer must fail, and that failure - not any stop helper - must drop the
        // sink.
        t.lock().feed(b"late\r\nmore\r\n");
        assert!(
            t.lock().log_path().is_none(),
            "expected the live hook to drop the sink once the writer is gone"
        );
        let ended = h.wait();
        assert!(
            ended.error.is_some(),
            "expected a writer error from a full device, got: {:?}",
            ended.error
        );
        // The pane carries on: feeds and another stop never touch a log that is gone.
        t.lock().feed(b"more output\r\n");
        assert!(!t.lock().stop_log(), "the errored log stopped twice");
    }

    #[test]
    fn wait_all_logs_returns_once_writers_end() {
        let _guard = LOG_TEST_LOCK.lock();
        let t = term(20, 3, 1000, b"w1\r\nw2\r\nw3\r\nw4");
        let path = tmp("wait.txt");
        let h = start_log(&t, &path, ExportFormat::Plain).unwrap();
        // This log's writer is parked on its channel, so it cannot have ended yet whatever
        // other tests' writers are doing: a short wait must say the log is still running.
        assert!(
            !wait_all_logs(Duration::from_millis(100)),
            "expected wait_all_logs to report the running writer"
        );
        assert!(t.lock().stop_log(), "the wait pane was not logging");
        assert!(
            wait_all_logs(Duration::from_secs(2)),
            "expected wait_all_logs to return once every writer ended"
        );
        let ended = h.wait();
        assert_eq!(
            ended.error, None,
            "the waited log stopped early with: {:?}",
            ended.error
        );
        let got = read(&path);
        // The backfill wrote the one history row; the stop flush wrote the three screen
        // rows, in order.
        assert_eq!(got, "w1\nw2\nw3\nw4\n", "the waited log holds: {got}");
        std::fs::remove_file(&path).unwrap();
    }

    /// The live hook parses in slices a screen of scrollback wide and writes after every one,
    /// so a burst far larger than the scrollback is drained while the hook still sees every
    /// row: nothing is evicted unseen and no completeness marker is ever needed. A one-row
    /// pane is the shape that proves the bound does that work: with 50 lines of scrollback its
    /// slices are 50 bytes = 16 lines, and every hook's rows are present in history. Make each
    /// slice four times wider and 66 lines enter between hooks - 16 more than the scrollback
    /// keeps - and the oldest scroll away unseen: the file loses "1"s and gains not-logged
    /// markers. The `CSI 40 S` burst rides along for the other half of the story: at one row
    /// tall even a 40-line scroll rotates just the one row, and those blank rows are logged as
    /// blanks the stop drops as trailing.
    #[test]
    fn a_burst_larger_than_scrollback_loses_nothing() {
        let _guard = LOG_TEST_LOCK.lock();
        // 20 columns, 1 row, 50 lines of scrollback: 750 bytes of "1" lines make 15 slices of
        // 16 lines each, 250 bytes of `ESC[40S` make 5 more of 10 scrolls each.
        let t = term(20, 1, 50, b"");
        let path = tmp("burst.txt");
        let h = start_log(&t, &path, ExportFormat::Plain).unwrap();
        let mut burst = String::new();
        for _ in 0..250 {
            burst.push_str("1\r\n");
        }
        for _ in 0..50 {
            burst.push_str("\x1b[40S");
        }
        t.lock().feed(burst.as_bytes());
        assert!(t.lock().stop_log(), "the burst pane was not logging");
        let ended = h.wait();
        assert_eq!(
            ended.error, None,
            "the burst log stopped early with: {:?}",
            ended.error
        );
        let got = read(&path);
        let lines: Vec<&str> = got.lines().collect();
        let ones = lines.iter().filter(|line| **line == "1").count();
        assert_eq!(
            ones, 250,
            "the burst's 250 typed lines must all reach the file: got {ones}"
        );
        assert_eq!(
            lines.len(),
            250,
            "a burst through 50 lines of scrollback must log every line and nothing else: \
             got {} lines",
            lines.len()
        );
        assert!(
            !got.contains("[fbterm:"),
            "no row entered history unseen, so no marker belongs in the log: {got:?}"
        );
        std::fs::remove_file(&path).unwrap();
    }

    /// A line wider than the terminal is one logical line in the buffer, yet its rows arrive in
    /// separate feeds when a remote screen streams them and cross batch boundaries as they
    /// scroll into history. The hook follows the buffer's wrap flags, so the split wrap is
    /// stitched back into the one line it is.
    #[test]
    fn a_wrapped_line_split_across_feeds_is_one_line() {
        let _guard = LOG_TEST_LOCK.lock();
        // 20 columns, 3 rows, 2 scrollback lines: the 24-character line wraps onto a second
        // row; the first newline ends that row and the second scrolls the wrap's head into
        // history (one hook pass), and the third scrolls its tail in too (the next hook pass),
        // so the two rows of the one line leave the terminal in two different batches.
        let t = term(20, 3, 2, b"");
        let path = tmp("wrap.txt");
        let h = start_log(&t, &path, ExportFormat::Plain).unwrap();
        t.lock().feed(b"abcdefghijklmnop");
        t.lock().feed(b"qrstuvwx");
        t.lock().feed(b"\r\n");
        t.lock().feed(b"\r\n");
        t.lock().feed(b"\r\n");
        assert!(t.lock().stop_log(), "the wrap pane was not logging");
        let ended = h.wait();
        assert_eq!(
            ended.error, None,
            "the wrap log stopped early with: {:?}",
            ended.error
        );
        let got = read(&path);
        assert_eq!(
            got, "abcdefghijklmnopqrstuvwx\n",
            "the split wrap log holds: {got:?}"
        );
        std::fs::remove_file(&path).unwrap();
    }

    /// Colour state lives in the writer between batches, not in a row: one line longer than
    /// the screen leaves its head in one hook batch and its tail in the next, and the tail
    /// must carry on red - no reset where the two batches meet, none until the line truly
    /// ends. A batch that built its own formatter would have closed the red at the cut.
    #[test]
    fn ansi_colors_continue_across_batches() {
        let _guard = LOG_TEST_LOCK.lock();
        // 20 columns, 3 rows, 2 of scrollback: 26 red characters with no reset soft-wrap onto
        // a second row. The first newline moves onto the bottom row, the second scrolls the
        // head out (that batch holds the open line and sends nothing), the third scrolls the
        // tail out and ends the line: the two rows of the one red line leave the pane in two
        // different batches.
        let t = term(20, 3, 2, b"");
        let path = tmp("ansi.txt");
        let h = start_log(&t, &path, ExportFormat::Ansi).unwrap();
        t.lock().feed(b"\x1b[31maaaaaaaaaaaaaaaaaaaaaaaaaa");
        t.lock().feed(b"\r\n");
        t.lock().feed(b"\r\n");
        t.lock().feed(b"\r\n");
        assert!(t.lock().stop_log(), "the ansi pane was not logging");
        let ended = h.wait();
        assert_eq!(
            ended.error, None,
            "the ansi log stopped early with: {:?}",
            ended.error
        );
        let got = read(&path);
        let want = format!("\x1b[0;31m{}\x1b[0m\n", "a".repeat(26));
        assert_eq!(
            got, want,
            "the wrapped line must stay red across the batch cut: {got:?}"
        );
        assert_eq!(
            got.matches("\x1b[0m").count(),
            1,
            "the line must close its style exactly once, at its very end: {got:?}"
        );
        std::fs::remove_file(&path).unwrap();
    }

    /// Rows written while the pane has no size are held out of the emulator until the first
    /// [`Terminal::sized`]. Releasing them goes through the same sliced parse and the same hook
    /// as live output: the whole held release is logged, oldest line first.
    #[test]
    fn a_held_release_is_logged_in_full() {
        let _guard = LOG_TEST_LOCK.lock();
        let mut t = Terminal::new(
            GridSize {
                cols: 20,
                rows: 5,
                cell_width: 8.0,
                cell_height: 16.0,
                scale: 1.0,
            },
            50,
        );
        t.hold_until_sized();
        let t = Arc::new(Mutex::new(t));
        // The log starts before the held bytes: its backfill has no history to catch up on
        // (nothing has parsed yet), so every logged line here comes from the release.
        let path = tmp("held.txt");
        let h = start_log(&t, &path, ExportFormat::Plain).unwrap();
        let total = 20_000;
        let mut burst = String::with_capacity(total * 9);
        for n in 1..=total {
            burst.push('L');
            burst.push_str(&n.to_string());
            burst.push_str("\r\n");
        }
        t.lock().feed(burst.as_bytes());
        assert!(
            t.lock().holding(),
            "the pane released its hold before sized"
        );
        assert!(t.lock().sized(), "the held bytes were never parsed");
        assert!(t.lock().stop_log(), "the held pane was not logging");
        let ended = h.wait();
        assert_eq!(
            ended.error, None,
            "the held log stopped early with: {:?}",
            ended.error
        );
        let got = read(&path);
        let lines: Vec<&str> = got.lines().collect();
        assert_eq!(
            lines.len(),
            total,
            "held release of 20000 lines must log every line: got {} lines",
            lines.len()
        );
        assert_eq!(
            lines[0], "L1",
            "the held rows are the oldest and must be logged first"
        );
        assert_eq!(lines[total - 1], format!("L{total}"));
        assert!(
            !got.contains("[fbterm:"),
            "the held release lost nothing, so no marker belongs: {got}"
        );
        std::fs::remove_file(&path).unwrap();
    }

    /// Resizing reflows the buffer, and the live batch may be mid-line at the reflow: the line
    /// it was building will never continue as it started. The hook seals it at the old width,
    /// moves the watermark to the new seam, and logging carries on at the new width — the
    /// file reads as one session that changed width, not as two logs.
    #[test]
    fn resize_carries_on_after_the_new_width() {
        let _guard = LOG_TEST_LOCK.lock();
        // 12 columns, 3 rows: "aaaaaaaaaaaa bb" wraps onto a second row, so the hook is mid-way
        // through that line (its head scrolled into history) when the pane widens to 20 and
        // "after" is typed. The cut ends the old-width head; from the new seam the reflowed
        // line is written whole at the new width, and "ddd" and "after" follow in order.
        let t = term(12, 3, 200, b"");
        let path = tmp("resize.txt");
        let h = start_log(&t, &path, ExportFormat::Plain).unwrap();
        t.lock().feed(b"aaaaaaaaaaaa bb\r\nddd\r\n");
        t.lock().resize(cold_tests::size(20, 3));
        t.lock().feed(b"after\r\n");
        assert!(t.lock().stop_log(), "the resized pane was not logging");
        let ended = h.wait();
        assert_eq!(
            ended.error, None,
            "the resized log stopped early with: {:?}",
            ended.error
        );
        let got = read(&path);
        assert_eq!(
            got, "aaaaaaaaaaaa\naaaaaaaaaaaa bb\nddd\nafter\n",
            "after the resize the log must carry on: {got:?}"
        );
        std::fs::remove_file(&path).unwrap();
    }

    /// What is typed into the alternate screen — editors, pagers — is not part of the pane's
    /// shell history, and it never enters the log: only rows of the normal screen do.
    #[test]
    fn alternate_screen_output_is_not_logged() {
        let _guard = LOG_TEST_LOCK.lock();
        // Four normal rows, so one stands in history (logged at once) while three stay on
        // screen (logged by the stop flush once the pane leaves the alternate screen again).
        // The alternate program fills five alternate rows: were the hook to log from the wrong
        // grid, its scrolled rows would arrive in batches even while the pane is on 1049h.
        let t = term(20, 3, 1000, b"keep\r\nback\r\nthird\r\nfourth");
        let path = tmp("alt.txt");
        let h = start_log(&t, &path, ExportFormat::Plain).unwrap();
        t.lock()
            .feed(b"\x1b[?1049heditor\r\nnoise\r\npager\r\noutput\r\n");
        t.lock().feed(b"\x1b[?1049l");
        assert!(t.lock().stop_log(), "the alt pane was not logging");
        let ended = h.wait();
        assert_eq!(
            ended.error, None,
            "the alt log stopped early with: {:?}",
            ended.error
        );
        let got = read(&path);
        assert_eq!(
            got, "keep\nback\nthird\nfourth\n",
            "the alt log holds: {got:?}"
        );
        assert!(
            !got.contains("editor") && !got.contains("noise"),
            "alternate screen text must never reach the log: {got:?}"
        );
        std::fs::remove_file(&path).unwrap();
    }

    /// When the log stops, everything on the screen down to and including the cursor's line
    /// joins the file: what a viewer can see is what the log holds. Below the cursor there is
    /// nothing yet, and above it the rows are already history or were sent while live.
    #[test]
    fn stop_writes_the_screen_down_to_the_cursor() {
        let _guard = LOG_TEST_LOCK.lock();
        let t = term(20, 5, 50, b"in history\r\n");
        let path = tmp("flush.txt");
        let h = start_log(&t, &path, ExportFormat::Plain).unwrap();
        // "right here" has no newline: the cursor sits on it, and it is the last row the stop
        // must write. Below the cursor there is nothing, and the blank row between the first
        // two lines is on screen too, so it belongs in the file.
        t.lock().feed(b"below the cursor\r\nright here");
        assert!(t.lock().stop_log(), "the flushing pane was not logging");
        let ended = h.wait();
        assert_eq!(
            ended.error, None,
            "the flushing log stopped early with: {:?}",
            ended.error
        );
        let got = read(&path);
        assert_eq!(
            got, "in history\nbelow the cursor\nright here\n",
            "the screen flush wrote: {got:?}"
        );
        std::fs::remove_file(&path).unwrap();
    }

    /// The stop's flush ends at the cursor's row because that is where the screen ends, not
    /// because that is where the cursor's line ends: a cursor row that soft-wraps carries the
    /// rest of its line onto the rows under it, and the batch the stop formatted was left with
    /// that line open. The stop follows the wrap down and closes the line, so the file holds it
    /// whole.
    #[test]
    fn stop_keeps_the_wrapped_line_under_the_cursor() {
        let _guard = LOG_TEST_LOCK.lock();
        // 10 columns: "$ 0123456789abc" is 15 characters, so its head fills the cursor's row and
        // "89abc" lands on the row under it; `ESC[A` then puts the cursor back on the head row,
        // where the log stops.
        let t = term(10, 3, 1000, b"first\r\n");
        let path = tmp("wrapped-cursor.txt");
        let h = start_log(&t, &path, ExportFormat::Plain).unwrap();
        t.lock().feed(b"$ 0123456789abc\x1b[A");
        assert!(t.lock().stop_log(), "the wrapped-line pane was not logging");
        let ended = h.wait();
        assert_eq!(
            ended.error, None,
            "the wrapped-line log stopped early with: {:?}",
            ended.error
        );
        let got = read(&path);
        assert_eq!(
            got, "first\n$ 0123456789abc\n",
            "WRAPFLUSH: the line under the cursor's row must reach the file whole: {got:?}"
        );
        std::fs::remove_file(&path).unwrap();
    }

    /// The alternate screen changes nothing about that flush: the very same wrapped line on the
    /// normal screen, with a program holding the alternate screen up when the log stops, is
    /// followed down to its last row, and the program's own rows stay out of the file.
    #[test]
    fn the_alternate_screen_stop_follows_the_wrapped_cursor_line() {
        let _guard = LOG_TEST_LOCK.lock();
        // 10 columns and the same wrapped line as the test above; `ESC[?1049h` then takes the
        // screen and never comes back down, so the stop runs with the alternate grid shown.
        let t = term(10, 3, 1000, b"first\r\n");
        let path = tmp("wrapped-cursor-alt.txt");
        let h = start_log(&t, &path, ExportFormat::Plain).unwrap();
        t.lock().feed(b"$ 0123456789abc\x1b[A");
        t.lock().feed(b"\x1b[?1049hEDITOR\r\n");
        assert!(
            t.lock().stop_log(),
            "the alt wrapped-line pane was not logging"
        );
        let ended = h.wait();
        assert_eq!(
            ended.error, None,
            "the alt wrapped-line log stopped early with: {:?}",
            ended.error
        );
        let got = read(&path);
        assert_eq!(
            got, "first\n$ 0123456789abc\n",
            "ALTWRAPFLUSH: the stop behind the alternate screen must follow the same wrap: \
             {got:?}"
        );
        assert!(
            !got.contains("EDITOR"),
            "alternate screen text must never reach the log: {got:?}"
        );
        std::fs::remove_file(&path).unwrap();
    }

    /// A pane closed while its log is still live must not leave a half-written file behind:
    /// dropping the terminal stops the log, which writes the screen and tells the writer to
    /// close. The file ends in the complete state [`LogHandle::wait`] reports.
    #[test]
    fn dropping_the_terminal_finishes_the_log() {
        let _guard = LOG_TEST_LOCK.lock();
        let t = term(20, 5, 50, b"");
        let path = tmp("dropped.txt");
        let h = start_log(&t, &path, ExportFormat::Plain).unwrap();
        t.lock().feed(b"last\r\n");
        drop(t);
        let ended = h.wait();
        assert_eq!(
            ended.error, None,
            "the dropped terminal's log stopped early with: {:?}",
            ended.error
        );
        let got = read(&path);
        assert_eq!(got, "last\n", "the dropped terminal's log holds: {got:?}");
        std::fs::remove_file(&path).unwrap();
    }

    /// The backfill task holds the terminal weakly and runs on the log writer thread. If the
    /// pane closes while it runs, the last strong reference can be the one its between-chunks
    /// hook drops — so the terminal, and with it the log's stop, runs on that very thread,
    /// sending batches into the channel this thread has not started reading yet. Sends must
    /// not block, the queued finish must still close the file, and the weak references back
    /// into the terminal must neither resurrect it nor dangle.
    #[test]
    fn dropping_the_terminal_on_the_writer_thread_still_finishes_the_log() {
        let _guard = LOG_TEST_LOCK.lock();
        // 3 rows: h1 and h2 stand in history below the seam, h3, h4 and "cur" are screen rows.
        // The hook releases the terminal after the pair's first chunk: h1 is written, h2 gets
        // named in a marker, and the screen rows arrive as batches queued from this thread.
        let t = term(20, 3, 50, b"h1\r\nh2\r\nh3\r\nh4\r\ncur");
        let weak = Arc::downgrade(&t);
        let seam = seam_line(&t.lock());
        assert_eq!(seam, 2, "the two history rows sit below the seam");
        let path = tmp("drop-on-writer.txt");
        let mut out = BufWriter::new(std::fs::File::create(&path).unwrap());
        let (tx, rx) = mpsc::channel();
        t.lock().log = Some(Sink {
            path: path.clone(),
            tx,
            watermark: seam,
            lines: export::LineWriter::new(false),
        });
        // The pane's last strong reference lives in the hook below: the terminal drops inside
        // it, on the writer thread, between backfill chunks.
        let mut strong = Some(t);
        let worker_weak = weak.clone();
        let mut error: Option<String> = None;
        let worker = thread::Builder::new()
            .name("fbterm-log-writer".into())
            .spawn(move || {
                let mut hook = || drop(strong.take());
                backfill(
                    &worker_weak,
                    &mut out,
                    false,
                    &BackfillStart {
                        seam,
                        oldest: 0,
                        cols: 20,
                    },
                    1,
                    &mut BackfillHooks {
                        before: &mut || {},
                        between: &mut hook,
                    },
                    &mut error,
                );
                while let Ok(batch) = rx.recv() {
                    match batch {
                        Batch::Text(text) => {
                            if let Err(e) = write_flush(&mut out, &text) {
                                error = Some(e.to_string());
                                break;
                            }
                        }
                        Batch::Finish => break,
                    }
                }
                drop(out);
                error.unwrap_or_default()
            })
            .expect("spawning the test's log writer thread failed");
        let message = worker.join().expect("the backfill thread panicked");
        assert_eq!(message, "", "the writer-thread run failed: {message}");
        let got = read(&path);
        // The drop lands between chunks: h2 never gets its chunk, so the run names it. The
        // stop's batches — queued from this very thread before its own receiver loop starts —
        // arrive after it: the screen rows follow, in order, and Finish closes the file.
        assert_eq!(
            got, "h1\n[fbterm: 1 lines not logged]\nh3\nh4\ncur\n",
            "a log dropped on the log writer thread must still finish its log: {got:?}"
        );
        assert!(
            weak.upgrade().is_none(),
            "the backfill must not leave a terminal alive behind a dangling writer"
        );
        std::fs::remove_file(&path).unwrap();
    }

    /// Without a log the parser must advance in one call like it always has — the slice loop
    /// is only for when a sink exists, and a feed adds exactly one generation whether or not
    /// that sink split its bytes into slices. The counter says how many advances each path
    /// really ran: one per feed with no log, and exactly the slices the bound defines with one.
    #[test]
    fn feed_without_a_log_parses_in_one_slice() {
        let _guard = LOG_TEST_LOCK.lock();
        let mut t = Terminal::new(
            GridSize {
                cols: 20,
                rows: 5,
                cell_width: 8.0,
                cell_height: 16.0,
                scale: 1.0,
            },
            1000,
        );
        for _ in 0..4 {
            t.feed(&[b'x'; 1024]);
        }
        assert_eq!(
            t.advances, 4,
            "a feed with no log must parse in one advance: got {} advances",
            t.advances
        );
        assert_eq!(
            t.generation(),
            4,
            "a feed with no log must parse in one advance: got generation {}",
            t.generation()
        );
        let t = Arc::new(Mutex::new(t));
        let path = tmp("quiet.txt");
        let h = start_log(&t, &path, ExportFormat::Plain).unwrap();
        for _ in 0..4 {
            t.lock().feed(&[b'x'; 1024]);
        }
        assert!(t.lock().stop_log(), "the quiet pane was not logging");
        assert_eq!(
            t.lock().generation(),
            8,
            "a feed with a log must also add exactly one generation per feed"
        );
        // 1024 bytes at a 200-byte bound (1000 scrollback over 5 rows) slice into six advances
        // per feed: 24 logged plus the four unlogged ones above.
        assert_eq!(
            t.lock().advances,
            28,
            "the logged path must run exactly the slices the bound defines: got {} advances",
            t.lock().advances
        );
        let ended = h.wait();
        assert_eq!(
            ended.error, None,
            "the quiet log stopped early with: {:?}",
            ended.error
        );
        let got = read(&path);
        // The 8192 x's never got a newline: the emulator holds them as 410 rows, the first 409
        // all soft-wrap rows of the one logical line they make, so the hook stitches them back
        // whole — the file is that line, once, with no row counted twice across the seam, the
        // sliced feeds, and the stop flush.
        assert_eq!(
            got,
            "x".repeat(8192) + "\n",
            "the sliced feeds must stitch the never-terminated line back whole"
        );
        std::fs::remove_file(&path).unwrap();
    }

    /// Stopping while the alternate screen is up still writes the normal screen's rows: the
    /// viewer closing the pane looks at the shell, and an export of the same pane writes these
    /// very rows. The cursor bounding the flush is the normal grid's own, sitting where the
    /// alternate screen found it — the grid behind the shown one, not the shown one itself.
    #[test]
    fn stop_with_the_alternate_screen_up_writes_the_normal_screen() {
        let _guard = LOG_TEST_LOCK.lock();
        // An editor takes the screen while the log runs and never comes back down: the pane
        // closes with the alternate grid shown, its EDITOR text nowhere in the shell's file.
        let t = term(20, 5, 200, b"ls output\r\n$ ");
        let path = tmp("alt-stop.txt");
        let h = start_log(&t, &path, ExportFormat::Plain).unwrap();
        t.lock().feed(b"\x1b[?1049hEDITOR\r\n");
        assert!(t.lock().stop_log(), "the alt-up pane was not logging");
        let ended = h.wait();
        assert_eq!(
            ended.error, None,
            "the alt-up log stopped early with: {:?}",
            ended.error
        );
        let got = read(&path);
        assert_eq!(
            got, "ls output\n$\n",
            "the alt-up stop flush wrote: {got:?}"
        );
        assert!(
            !got.contains("EDITOR"),
            "alternate screen text must never reach the log: {got:?}"
        );
        std::fs::remove_file(&path).unwrap();
    }

    /// A resize that changes rows and columns at once reflows at the new width while the
    /// height change is still pushing rows into history — the very rows a logging pane has
    /// not written yet. With a log installed the resize splits in two: rows first at the old
    /// width, logged as they arrive, then the width change with its cut. None may vanish
    /// between the halves without even a marker.
    #[test]
    fn resize_of_rows_and_columns_together_loses_nothing() {
        let _guard = LOG_TEST_LOCK.lock();
        // 20x6 with five rows and a prompt on the bottom line; the pane goes to 18x3 and then
        // an "after" is typed at the prompt. One resize at 18 columns silently dropped r1..r3 —
        // that file used to read "r4\nr5\n$ after\n", three rows gone without a marker.
        let t = term(20, 6, 200, b"r1\r\nr2\r\nr3\r\nr4\r\nr5\r\n$ ");
        let path = tmp("both-dims.txt");
        let h = start_log(&t, &path, ExportFormat::Plain).unwrap();
        t.lock().resize(cold_tests::size(18, 3));
        t.lock().feed(b"after\r\n");
        assert!(t.lock().stop_log(), "the two-way pane was not logging");
        let ended = h.wait();
        assert_eq!(
            ended.error, None,
            "the two-way resize log stopped early with: {:?}",
            ended.error
        );
        let got = read(&path);
        assert_eq!(
            got, "r1\nr2\nr3\nr4\nr5\n$ after\n",
            "after the two-way resize the log must hold every row: {got:?}"
        );
        std::fs::remove_file(&path).unwrap();
    }

    /// `clear` sends `ESC[H ESC[2J ESC[3J`: ED 2 scrolls the shown rows into history and
    /// ED 3 purges exactly that history. Were both parsed in one slice the purge would run
    /// before the hook, and the rows would go unseen; the sliced parse ends at the purge's
    /// edge so the hook writes them first, and the purge — which leaves `scrolled_lines`
    /// alone, so the watermark still counts the rows that come after — loses nothing.
    #[test]
    fn clear_screen_and_history_keeps_what_was_on_screen() {
        let _guard = LOG_TEST_LOCK.lock();
        // 100 scrollback over 5 rows makes this pane's slice 20 bytes: the whole 11-byte
        // clear fits in one window, which is exactly where the one-advance bug lived.
        let t = term(20, 5, 100, b"");
        let path = tmp("clear.txt");
        let h = start_log(&t, &path, ExportFormat::Plain).unwrap();
        t.lock().feed(b"one\r\ntwo\r\n$ ");
        t.lock().feed(b"\x1b[H\x1b[2J\x1b[3J");
        t.lock().feed(b"after\r\n");
        assert!(t.lock().stop_log(), "the cleared pane was not logging");
        let ended = h.wait();
        assert_eq!(
            ended.error, None,
            "the clear log stopped early with: {:?}",
            ended.error
        );
        let got = read(&path);
        assert_eq!(
            got, "one\ntwo\n$\nafter\n",
            "the clear must keep the rows it scrolled out: {got:?}"
        );
        assert!(
            !got.contains("[fbterm:"),
            "the clear lost nothing, so no marker belongs in the log: {got:?}"
        );
        std::fs::remove_file(&path).unwrap();
    }

    /// A reset (`ESC c`) purges the scrollback exactly as `ESC[3J` does, so a slice that scrolled
    /// rows into history and then reached the reset lost them unseen, under a marker line. The
    /// slice ends just short of the reset, as it ends just short of the purge; the reset leaves
    /// the grid's `scrolled_lines` where it stood, so the rows that come after it are logged as
    /// usual and nothing needs a marker.
    #[test]
    fn a_reset_keeps_rows_scrolled_before_it() {
        let _guard = LOG_TEST_LOCK.lock();
        // 100 lines of scrollback over 3 rows makes this pane's slice 33 bytes, so the whole
        // 21-byte feed is one slice: four lines scroll "a1" and "a2" into history, the reset
        // wipes the history and the screen, and "b1" follows it.
        let t = term(20, 3, 100, b"");
        let path = tmp("reset.txt");
        let h = start_log(&t, &path, ExportFormat::Plain).unwrap();
        t.lock().feed(b"a1\r\na2\r\na3\r\na4\r\n\x1bcb1\r\n");
        assert!(t.lock().stop_log(), "the reset pane was not logging");
        let ended = h.wait();
        assert_eq!(
            ended.error, None,
            "the reset log stopped early with: {:?}",
            ended.error
        );
        let got = read(&path);
        assert_eq!(
            got, "a1\na2\nb1\n",
            "RISHOOK: the rows a reset purged must have been logged before it: {got:?}"
        );
        assert!(
            !got.contains("[fbterm:"),
            "RISHOOKMARK: the reset lost no row unseen, so no marker belongs: {got:?}"
        );
        std::fs::remove_file(&path).unwrap();
    }

    /// `start_log` records the seam in its install lock; the writer thread reaches the grid a
    /// moment later. A resize that runs in that gap reflows exactly the rows below the seam —
    /// merging wrapped ones and lifting the history's oldest line — before anyone has logged
    /// them, and until the backfill locked, nothing could tell the difference: the run read a
    /// grid consistent with itself and the below-seam row left the file silently, marker
    /// included not. The seam's lock now records where it left the run (seam, oldest line,
    /// width) and the first lock treats every difference like the resize between chunks it
    /// is: the marker names the rows, whatever their count.
    #[test]
    fn a_resize_before_the_backfill_starts_is_not_silent() {
        let _guard = LOG_TEST_LOCK.lock();
        // 10 columns, 6 rows: "r3abcdefghijklm" wraps onto a second row, and after the last
        // newline r1 stands in the history below the seam. The new before-first-lock hook
        // resizes the pane to 30x3 — columns and rows at once — before the run has locked
        // anything, exactly where the production race puts it, with a sink installed so the
        // resize logs the live rows the way a running pane would.
        let t = term(
            10,
            6,
            1000,
            b"r1\r\nr2\r\nr3abcdefghijklm\r\nr4\r\nr5\r\n$ ",
        );
        let path = tmp("pre-backfill.txt");
        let weak = Arc::downgrade(&t);
        let seam = seam_line(&t.lock());
        assert_eq!(seam, 1, "r1 stands in the history below the seam");
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        let mut out = BufWriter::new(file);
        let (tx, _rx) = mpsc::channel();
        t.lock().log = Some(Sink {
            path: path.clone(),
            tx,
            watermark: seam,
            lines: export::LineWriter::new(false),
        });
        let mut error = None;
        backfill(
            &weak,
            &mut out,
            false,
            &BackfillStart {
                seam,
                oldest: 0,
                cols: 10,
            },
            1,
            &mut BackfillHooks {
                before: &mut || {
                    if let Some(arc) = weak.upgrade() {
                        arc.lock().resize(crate::cold_tests::size(30, 3));
                    }
                },
                between: &mut || {},
            },
            &mut error,
        );
        drop(out);
        assert_eq!(
            error, None,
            "the pre-backfill resize run stopped early with: {error:?}"
        );
        let got = read(&path);
        assert!(
            got.contains("r1") || got.contains("[fbterm:"),
            "a resize before the backfill's first lock must log r1 or mark it lost, and this \
             run left neither in the file: {got:?}"
        );
        assert_eq!(
            got, "[fbterm: 1 lines not logged]\n",
            "the reflowed row below the seam must enter the file as exactly one named row: \
             {got:?}"
        );
        std::fs::remove_file(&path).unwrap();
    }

    /// `start_log` records where the history's oldest line stands when it takes the seam;
    /// lowering `scrollback_lines` (or a full scrollback evicting under streaming output)
    /// in the gap before the backfill's first lock pulls that line up from under the seam.
    /// The rows it took are below the row the run first reads, so `write_stable_rows` can
    /// never find them: without a count of the recorded start they leave the file silent.
    #[test]
    fn a_history_cut_before_the_backfill_starts_is_marked() {
        let _guard = LOG_TEST_LOCK.lock();
        // 10 columns, 3 rows: the five fed lines scroll "h1", "h2" and "h3" into history.
        let t = term(10, 3, 1000, b"h1\r\nh2\r\nh3\r\nh4\r\nh5\r\n");
        let path = tmp("pre-cut.txt");
        let weak = Arc::downgrade(&t);
        let seam = seam_line(&t.lock());
        assert_eq!(seam, 3, "the three fed history lines sit below the seam");
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        let mut out = BufWriter::new(file);
        let mut error = None;
        backfill(
            &weak,
            &mut out,
            false,
            &BackfillStart {
                seam,
                oldest: 0,
                cols: 10,
            },
            1,
            &mut BackfillHooks {
                before: &mut || {
                    if let Some(arc) = weak.upgrade() {
                        // Keep one history line: "h1" and "h2" leave in this gap, exactly
                        // where lowering the setting (or a full scrollback) puts the race.
                        arc.lock().set_scrollback(1);
                    }
                },
                between: &mut || {},
            },
            &mut error,
        );
        drop(out);
        assert_eq!(error, None, "the pre-cut run stopped early with: {error:?}");
        let got = read(&path);
        assert_eq!(
            got, "[fbterm: 2 lines not logged]\nh3\n",
            "CUTCOUNT: the rows the cut took before the backfill locked must be named \
             exactly, ahead of the rows still there: {got:?}"
        );
        std::fs::remove_file(&path).unwrap();
    }

    /// The pane closed before the run ever locked the terminal: every row below the seam
    /// the run was meant to write is gone with the pane. That is the whole recorded range
    /// from the oldest line to the seam, so the file must say so — a run that never read
    /// anything ends silent today, and a reader cannot tell "nothing to log" from "lost
    /// everything" in a file with nothing but the live batches in it.
    #[test]
    fn a_pane_closed_before_the_backfill_starts_is_marked() {
        let _guard = LOG_TEST_LOCK.lock();
        let t = term(10, 3, 1000, b"c1\r\nc2\r\nc3\r\nc4\r\nc5\r\n");
        let path = tmp("pre-drop.txt");
        let weak = Arc::downgrade(&t);
        let seam = seam_line(&t.lock());
        assert_eq!(seam, 3, "the three fed history lines sit below the seam");
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        let mut out = BufWriter::new(file);
        let mut error = None;
        // The pane's last strong reference rides in the hook: dropping it before the
        // first lock is the close landing in exactly this gap.
        let mut strong = Some(t);
        backfill(
            &weak,
            &mut out,
            false,
            &BackfillStart {
                seam,
                oldest: 0,
                cols: 10,
            },
            1,
            &mut BackfillHooks {
                before: &mut move || drop(strong.take()),
                between: &mut || {},
            },
            &mut error,
        );
        drop(out);
        assert_eq!(
            error, None,
            "the pre-drop run stopped early with: {error:?}"
        );
        let got = read(&path);
        assert_eq!(
            got, "[fbterm: 3 lines not logged]\n",
            "GAPGONE: the closed pane's whole below-seam range must enter the file as \
             named rows: {got:?}"
        );
        std::fs::remove_file(&path).unwrap();
    }
}
