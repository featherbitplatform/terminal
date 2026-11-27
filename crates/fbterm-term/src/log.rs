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
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Weak};
use std::thread;
use std::time::{Duration, Instant};

/// How many writer threads are still running. [`wait_all_logs`] parks on the condvar until
/// this reaches zero.
static RUNNING: Mutex<usize> = Mutex::new(0);
static RUNNERS: Condvar = Condvar::new();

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
    /// The file that was written.
    pub path: PathBuf,
    /// Why the writer stopped: `None` when the file got everything.
    pub error: Option<String>,
}

/// A running log. Dropping the handle does not stop the log; [`Self::wait`] blocks until the
/// writer thread has flushed and closed the file.
#[derive(Debug)]
pub struct LogHandle {
    path: PathBuf,
    done: Receiver<LogEnded>,
}

impl LogHandle {
    /// Wait for this log's writer to end and report what it wrote.
    pub fn wait(self) -> LogEnded {
        let Self { path, done } = self;
        done.recv().unwrap_or(LogEnded {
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
#[allow(dead_code)] // plan Task 2's live hook and stop path start building both batch kinds
pub(crate) enum Batch {
    Text(String),
    Finish,
}

/// The running log's home on the terminal: what the live hook reaches under the terminal lock
/// and the channel to the writer thread.
#[allow(dead_code)] // plan Task 2's live hook formats through these fields
pub(crate) struct Sink {
    pub(crate) path: PathBuf,
    pub(crate) tx: Sender<Batch>,
    /// The next stable line to log: rows below it are already in the file (or marked gone).
    pub(crate) watermark: i64,
    /// The row formatter shared by every batch after the seam, so a wrapped line continues and
    /// (with colors) the SGR style continues across batches.
    pub(crate) lines: export::LineWriter,
    pub(crate) colors: bool,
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
    let seam = {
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
        t.log = Some(Sink {
            path: path.to_path_buf(),
            tx,
            watermark: seam,
            lines: export::LineWriter::new(format.colors()),
            colors: format.colors(),
        });
        seam
    };
    let colors = format.colors();
    let log_path = path.to_path_buf();
    // Count the writer before spawning it: wait_all_logs must never read zero just because the
    // thread has not started running yet.
    *RUNNING.lock() += 1;
    let spawned = thread::Builder::new()
        .name("fbterm-log-writer".into())
        .spawn(move || run_writer(weak, rx, file, log_path, colors, seam, done_tx));
    if let Err(e) = spawned {
        let mut running = RUNNING.lock();
        *running -= 1;
        drop(running);
        RUNNERS.notify_all();
        terminal.lock().log = None;
        return Err(LogError::Io(e));
    }
    Ok(LogHandle {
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

/// The `fbterm-log-writer` thread: the history below the seam, then every batch as it arrives,
/// flushed each time so `tail -f` follows, until `Finish`, the channel closing or a write error
/// (after which the pane carries on and later sends simply fail). The terminal is held weakly:
/// when the pane closes, its sink ends the log as the terminal drops and the queued batches are
/// still written.
fn run_writer(
    term: Weak<Mutex<Terminal>>,
    rx: Receiver<Batch>,
    file: File,
    path: PathBuf,
    colors: bool,
    seam: i64,
    done: Sender<LogEnded>,
) {
    let mut out = BufWriter::new(file);
    let mut error: Option<String> = None;
    backfill(
        &term,
        &mut out,
        colors,
        seam,
        export::CHUNK_ROWS,
        &mut || {},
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
    let _ = done.send(LogEnded { path, error });
}

/// Stable lines `[oldest history line, seam)` written to `out`: `chunk` rows at a time, the
/// terminal locked and released exactly like an export run, with `between` called between
/// chunks (with the lock released) — [`start_log`]'s writer uses [`export::CHUNK_ROWS`] and
/// nothing between; the resize test drives tiny chunks and resizes in the hook, as `export`'s
/// does. Formats through a `LineWriter` of this thread's own: the seam is a line boundary, so
/// the batches that follow need no state from this writer, and the thread never touches the
/// terminal lock while a batch could arrive. A resize mid-backfill reflowed the rows, so the
/// rest of the history gets the not-logged marker and the live rows carry on (the design
/// accepts the lines lost around a resize); rows the history already dropped enter the marker
/// too.
fn backfill(
    term: &Weak<Mutex<Terminal>>,
    out: &mut BufWriter<File>,
    colors: bool,
    seam: i64,
    chunk: i64,
    between: &mut dyn FnMut(),
    error: &mut Option<String>,
) {
    let Some(arc) = term.upgrade() else { return };
    // One lock fixes what the run addresses: the width every row is formatted for, and the
    // oldest stable line still in the history.
    let (cols, mut next) = {
        let t = arc.lock();
        let g = export::normal_grid(&t);
        let scrolled = g.scrolled_lines();
        (g.columns(), scrolled - g.history_size() as i64)
    };
    drop(arc);
    let mut lines = export::LineWriter::new(colors);
    let mut reader = RowReader::new();
    let mut buf = String::new();
    let mut skipped = 0i64;
    let mut resized = false;
    while next < seam && error.is_none() {
        let stop = (next + chunk.max(1)).min(seam);
        let Some(arc) = term.upgrade() else { break };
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
            between();
        }
    }
    // End the run at a line boundary: the seam is a cut, not an end (live lines always
    // follow it), so the empty lines held back go out now and no style is left hanging open
    // across the cut; finish then closes a wrapped row, if a resize stopped the run mid-line.
    lines.seal(&mut buf);
    lines.finish(&mut buf);
    let missing = skipped + if resized { seam - next } else { 0 };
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
/// Plan Task 2 calls this from `feed` after every parse slice; for now only the test-only stop
/// helper on `Terminal` ends a log with it.
#[allow(dead_code)]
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GridSize;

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
        let t = term(20, 3, 1000, b"a1\r\na2\r\na3\r\na4\r\na5");
        let path = tmp("order.txt");
        let h = start_log(&t, &path, ExportFormat::Plain).unwrap();
        // The trailing newlines scroll every live line into history: this task's stop helper
        // writes what has entered history (the screen flush is plan Task 2), and a test ending
        // a log needs every line to have entered history.
        t.lock().feed(b"\r\nb1\r\nb2\r\nb3\r\nb4\r\n\r\n\r\n");
        t.lock().finish_log_for_test();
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
        let t = term(20, 3, 1000, b"c1\r\nc2\r\nc3\r\nc4");
        let path = tmp("cache.txt");
        let before = t.lock().cache_drops;
        let h = start_log(&t, &path, ExportFormat::Plain).unwrap();
        t.lock().finish_log_for_test();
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
        let t = term(20, 3, 1000, b"one\r\ntwo");
        let first = tmp("first.txt");
        let second = tmp("second.txt");
        let h = start_log(&t, &first, ExportFormat::Plain).unwrap();
        let err = start_log(&t, &second, ExportFormat::Plain);
        assert!(
            matches!(err, Err(LogError::AlreadyLogging)),
            "expected AlreadyLogging on the same terminal, got: {err:?}"
        );
        t.lock().finish_log_for_test();
        let ended = h.wait();
        assert_eq!(
            ended.error, None,
            "the first log stopped early with: {:?}",
            ended.error
        );
        let got = read(&first);
        // Nothing scrolled into history between starting and stopping this log.
        assert_eq!(got, "", "the first log file holds: {got}");
        // The refused call checked the pane before opening, so it never created its file.
        assert!(
            !second.exists(),
            "a refused start created the second file anyway"
        );
        std::fs::remove_file(&first).unwrap();
    }

    #[test]
    fn a_refused_start_does_not_touch_the_running_logs_file() {
        // A second start on the pane that already logs to the same path must be refused
        // before the file is opened. The running log has written nothing this far (no live
        // hook until plan Task 2), so only the refused call's open could lose "keep me".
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
        t.lock().finish_log_for_test();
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
        // 10 columns: one 25-character line soft-wraps onto three rows. A newline first scrolls
        // its first row into history, so the wrapped line straddles the history/screen boundary
        // when the log starts: the seam must move back to where the line starts, so the file
        // holds that line once, unbroken.
        let t = term(10, 3, 1000, b"ABCDEFGHIJKLMNOPQRSTUVWXY");
        let path = tmp("seam.txt");
        t.lock().feed(b"\r\n");
        let h = start_log(&t, &path, ExportFormat::Plain).unwrap();
        // Scroll the rest of the line into history so the stop helper can write the whole line
        // (the screen flush again belongs to plan Task 2).
        t.lock().feed(b"\r\n\r\n");
        t.lock().finish_log_for_test();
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
        // "a", two blank lines, then "b": the three history rows all sit below the seam
        // (the blank rows scrolled in before "b" became the live row). The backfill trims
        // them as trailing blanks of its own run, but the seam is a cut mid-log: the blanks
        // sit between "a" and the live lines, so they must reach the file.
        let t = term(20, 3, 1000, b"a\r\n\r\n\r\n\r\n\r\nb");
        let path = tmp("blanks.txt");
        let h = start_log(&t, &path, ExportFormat::Plain).unwrap();
        t.lock().finish_log_for_test();
        let ended = h.wait();
        assert_eq!(
            ended.error, None,
            "the blank log stopped early with: {:?}",
            ended.error
        );
        let got = read(&path);
        assert_eq!(got, "a\n\n\n", "the blank seam log holds: {got}");
        std::fs::remove_file(&path).unwrap();
    }

    /// The chunk loop's resize detection can end the backfill with a wrapped line left open.
    /// The run is driven like `export`'s resize test (one-row chunks, the resize in the
    /// between-chunks hook), so the cut lands mid-line deterministically: the open line's
    /// colors must close before the not-logged marker, and nothing may leave an SGR open.
    #[test]
    fn the_resized_backfill_closes_the_open_line_colors() {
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
            seam,
            1,
            &mut || {
                if let Some(arc) = weak.upgrade() {
                    arc.lock().resize(crate::cold_tests::size(12, 3));
                }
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
        // Feed a row into history while the sink is still installed: the writer is ending
        // on its own (the backfill write failed), with no stop helper involved, and after
        // its end is reported a send reaching this log must fail.
        t.lock().feed(b"late\r\n");
        assert!(
            wait_all_logs(Duration::from_secs(5)),
            "expected the errored writer to report its end without a stop helper"
        );
        // The sink must go because a send to the gone writer failed, not because a stop
        // helper takes it: run the live hook directly, before any stop helper runs.
        log_new_rows(&mut t.lock());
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
        t.lock().finish_log_for_test();
    }

    #[test]
    fn wait_all_logs_returns_once_writers_end() {
        let t = term(20, 3, 1000, b"w1\r\nw2\r\nw3\r\nw4");
        let path = tmp("wait.txt");
        let h = start_log(&t, &path, ExportFormat::Plain).unwrap();
        // This log's writer is parked on its channel, so it cannot have ended yet whatever
        // other tests' writers are doing: a short wait must say the log is still running.
        assert!(
            !wait_all_logs(Duration::from_millis(100)),
            "expected wait_all_logs to report the running writer"
        );
        t.lock().finish_log_for_test();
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
        assert_eq!(got, "w1\n", "the waited log holds: {got}");
        std::fs::remove_file(&path).unwrap();
    }
}
