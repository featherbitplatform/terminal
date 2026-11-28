//! Wrapper around the `feathercritty` emulator grid.

use std::path::Path;
use std::sync::Arc;

use fbterm_config::Rgb;
use feathercritty::event::WindowSize;
use feathercritty::event::{Event, EventListener};
use feathercritty::grid::{Dimensions, Scroll};
use feathercritty::term::{Config, HistoryDone, HistoryJob, Term};
use feathercritty::vte::ansi::{Processor, Rgb as VteRgb};
use parking_lot::Mutex;

use crate::Selection;
use feathercritty::index::Side;
use feathercritty::selection::{Selection as EmuSelection, SelectionType};

pub use feathercritty::event::{ImageData, ImageKey};
pub use feathercritty::term::TermMode;

/// Terminal size in cells plus the pixel size of one cell.
///
/// `cell_width` and `cell_height` are LOGICAL pixels, exactly as the widget measures and draws
/// them; `scale` is the window's physical scale (physical pixels per logical one, 1.0 when the
/// window has not reported one). Programs - PTYs, SSH, the emulator's own reports - see physical
/// pixels, which [`Self::physical_cell`] and [`Self::physical_area`] give.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridSize {
    pub cols: u16,
    pub rows: u16,
    pub cell_width: f32,
    pub cell_height: f32,
    /// Physical pixels per logical pixel of the window this grid was measured in.
    pub scale: f32,
}

impl GridSize {
    /// One text cell in physical pixels: each axis is the logical cell rounded to a whole pixel at
    /// `scale`, and at least 1 (what the emulator places images by and reports for a cell).
    pub fn physical_cell(&self) -> (u32, u32) {
        (
            whole(self.cell_width * self.scale).max(1),
            whole(self.cell_height * self.scale).max(1),
        )
    }

    /// The text area in physical pixels: the [`Self::physical_cell`] by the cell counts, so a
    /// program that divides this by `cols` or `rows` - as it must for `TIOCGWINSZ` and `CSI 14 t` -
    /// gets exactly the cell size images are placed with. An empty axis is 0. Saturates instead of
    /// overflowing.
    pub fn physical_area(&self) -> (u32, u32) {
        let (cell_w, cell_h) = self.physical_cell();
        (
            u32::from(self.cols).saturating_mul(cell_w),
            u32::from(self.rows).saturating_mul(cell_h),
        )
    }
}

/// Logical pixels at a window's scale, as whole physical pixels: rounded, and saturating to
/// `u32::MAX` rather than overflowing (`NaN` becomes 0).
fn whole(logical: f32) -> u32 {
    logical.round().max(0.0) as u32
}

/// Events the terminal raises towards the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TermEvent {
    Title(String),
    Bell,
    /// Replies (device attributes, status reports, ...) that must be written back to the session.
    PtyWrite(Vec<u8>),
    Exit,
    /// A picture a program sent: the emulator parsed it, the host decodes (if needed) and draws
    /// it. `key` names it from then on, and an `Encoded` payload is answered once the host
    /// reports its decode result to the emulator.
    ImageReceived {
        key: ImageKey,
        data: ImageData,
    },
    /// Nothing references this picture any more, so the host frees its copy. Raised exactly once
    /// per key, when its last placement, placeholder or stored reference is gone.
    ImageReleased(ImageKey),
}

struct Shared {
    events: Vec<TermEvent>,
    size: GridSize,
    foreground: Rgb,
    background: Rgb,
    cursor: Rgb,
    ansi: [Rgb; 16],
}

impl Shared {
    fn color(&self, index: usize) -> Rgb {
        match index {
            0..=15 => self.ansi[index],
            16..=231 => {
                let i = (index - 16) as u8;
                let lv = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
                Rgb {
                    r: lv(i / 36),
                    g: lv(i / 6 % 6),
                    b: lv(i % 6),
                }
            }
            232..=255 => {
                let v = 8 + (index - 232) as u8 * 10;
                Rgb { r: v, g: v, b: v }
            }
            257 => self.background,
            258 => self.cursor,
            _ => self.foreground,
        }
    }
}

const fn rgb(r: u8, g: u8, b: u8) -> Rgb {
    Rgb { r, g, b }
}

const XTERM_ANSI: [Rgb; 16] = [
    rgb(0, 0, 0),
    rgb(205, 0, 0),
    rgb(0, 205, 0),
    rgb(205, 205, 0),
    rgb(0, 0, 238),
    rgb(205, 0, 205),
    rgb(0, 205, 205),
    rgb(229, 229, 229),
    rgb(127, 127, 127),
    rgb(255, 0, 0),
    rgb(0, 255, 0),
    rgb(255, 255, 0),
    rgb(92, 92, 255),
    rgb(255, 0, 255),
    rgb(0, 255, 255),
    rgb(255, 255, 255),
];

/// Collects emulator events into a shared queue and answers emulator queries.
#[derive(Clone)]
pub struct EventProxy {
    shared: Arc<Mutex<Shared>>,
}

impl EventListener for EventProxy {
    fn send_event(&self, event: Event) {
        let mut sh = self.shared.lock();
        let mapped = match event {
            Event::Title(t) => TermEvent::Title(t),
            Event::Bell => TermEvent::Bell,
            Event::PtyWrite(s) => TermEvent::PtyWrite(s.into_bytes()),
            // Programs never write the clipboard: OSC 52 stores are dropped.
            Event::ClipboardStore(..) => return,
            Event::Exit | Event::ChildExit(_) => TermEvent::Exit,
            Event::TextAreaSizeRequest(fmt) => {
                let s = sh.size;
                let (w, h) = s.physical_cell();
                TermEvent::PtyWrite(
                    fmt(WindowSize {
                        num_lines: s.rows,
                        num_cols: s.cols,
                        cell_width: w.min(u16::MAX as u32) as u16,
                        cell_height: h.min(u16::MAX as u32) as u16,
                    })
                    .into_bytes(),
                )
            }
            Event::ColorRequest(index, fmt) => {
                let c = sh.color(index);
                TermEvent::PtyWrite(
                    fmt(VteRgb {
                        r: c.r,
                        g: c.g,
                        b: c.b,
                    })
                    .into_bytes(),
                )
            }
            // Never read the clipboard on behalf of the program: reply with an empty payload.
            Event::ClipboardLoad(_, fmt) => TermEvent::PtyWrite(fmt("").into_bytes()),
            // Pictures are the host's to decode and draw; releases tell it when to let go.
            Event::ImageReceived { key, data } => TermEvent::ImageReceived { key, data },
            Event::ImageReleased(key) => TermEvent::ImageReleased(key),
            _ => return,
        };
        sh.events.push(mapped);
    }
}

struct Dims {
    cols: usize,
    rows: usize,
}

impl Dimensions for Dims {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

fn dims(size: GridSize) -> Dims {
    Dims {
        cols: usize::from(size.cols.max(1)),
        rows: usize::from(size.rows.max(1)),
    }
}

/// Where a log slice next empties the scrollback, and how many bytes that takes: `ESC[3J`
/// (`clear`'s third byte-pair, the purge) or `ESC c` (a reset, which purges the same history on
/// top of everything else), or `None` when the slice holds neither. A purge split across the
/// slice's start is already being parsed - the parser is a byte-stream state machine, so
/// continuing it mid-sequence is safe, and the hook ran before its bytes advanced - and one split
/// across the slice's end is found whole by the next slice.
fn history_clear_at(window: &[u8]) -> Option<(usize, usize)> {
    (0..window.len()).find_map(|p| {
        if window[p..].starts_with(b"\x1b[3J") {
            Some((p, 4))
        } else if window[p..].starts_with(b"\x1bc") {
            Some((p, 2))
        } else {
            None
        }
    })
}

/// Ids handed to [`crate::images`] for decoded-image accounting, one per terminal ever made.
static NEXT_IMAGE_OWNER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// The most a terminal holds while its output waits for the pane's first real grid (see
/// [`Terminal::hold_until_sized`]). Past it the hold releases and the bytes are parsed at the size
/// the terminal has, so a pane that never lays out - a window shown on a display that reports no
/// scale, a tab nobody looks at - cannot grow memory without bound.
const HOLD_CAP: usize = 4 * 1024 * 1024;

/// An emulated terminal: grid, parser and pending events.
pub struct Terminal {
    pub(crate) term: Term<EventProxy>,
    config: Config,
    parser: Processor,
    shared: Arc<Mutex<Shared>>,
    /// This terminal's id in the app-wide image store ([`Terminal::image_owner`]).
    image_owner: u64,
    /// The `inline_images` setting: whether pictures programs send are shown at all. The emulator
    /// starts with image support on, like the default here.
    images_enabled: bool,
    /// The `scrollback_images` setting: whether a picture stays when its rows have all scrolled
    /// off the screen. Off, like the default, it becomes a placeholder line and is released.
    scrollback_images: bool,
    /// Output waits in `pending` until the pane's view reports a grid measured for real (see
    /// [`Terminal::hold_until_sized`]).
    holding: bool,
    /// Bytes fed while `holding`, in order; parsed by the first [`Terminal::resize`] or
    /// [`Terminal::sized`] after its new size and cell pixels are applied.
    pending: Vec<u8>,
    /// This pane's running output log: `None` when it is not logging (see [`crate::log`]).
    pub(crate) log: Option<crate::log::Sink>,
    /// A held selection pins the view: what a feed sends into history moves the rows in view by
    /// scrolling them back instead of off the top (see [`Terminal::set_hold_view`]).
    hold_view: bool,
    pub(crate) generation: u64,
    /// Calls of [`Terminal::drop_history_cache`] (tests: the read cache itself is not visible
    /// outside feathercritty).
    #[cfg(test)]
    pub(crate) cache_drops: usize,
    /// Times the parser advanced over this terminal, counting both arms of
    /// [`Self::advance_and_log`] (test: proves a feed with no log parses in one advance).
    #[cfg(test)]
    pub(crate) advances: usize,
}

pub type SharedTerminal = Arc<Mutex<Terminal>>;

impl Terminal {
    pub fn new(size: GridSize, scrollback: usize) -> Self {
        let shared = Arc::new(Mutex::new(Shared {
            events: Vec::new(),
            size,
            foreground: rgb(229, 229, 229),
            background: rgb(0, 0, 0),
            cursor: rgb(229, 229, 229),
            ansi: XTERM_ANSI,
        }));
        let proxy = EventProxy {
            shared: shared.clone(),
        };
        let config = Config {
            scrolling_history: scrollback,
            osc52: feathercritty::term::Osc52::OnlyPaste,
            ..Config::default()
        };
        let mut term = Term::new(config.clone(), &dims(size), proxy);
        // The emulator places images and answers `CSI 14 t` / `CSI 16 t` from the cell's physical
        // size, so it gets it before any program can ask (see [`Self::set_cell_pixel_size`]).
        let (cell_w, cell_h) = size.physical_cell();
        term.set_cell_pixel_size(cell_w, cell_h);
        Self {
            term,
            config,
            parser: Processor::new(),
            shared,
            image_owner: NEXT_IMAGE_OWNER.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            images_enabled: true,
            scrollback_images: false,
            holding: false,
            pending: Vec::new(),
            log: None,
            hold_view: false,
            generation: 0,
            #[cfg(test)]
            cache_drops: 0,
            #[cfg(test)]
            advances: 0,
        }
    }

    /// Feed bytes received from the session into the emulator.
    ///
    /// While a hold from [`Terminal::hold_until_sized`] is up the bytes only queue; see it.
    pub fn feed(&mut self, bytes: &[u8]) {
        if self.holding {
            self.pending.extend_from_slice(bytes);
            if self.pending.len() >= HOLD_CAP {
                tracing::warn!(
                    bytes = self.pending.len(),
                    "output held for this pane's first layout passed the cap; parsing it at the grid it has",
                );
                self.sized();
            }
            return;
        }
        // With the view pinned under a held selection (see [`Terminal::set_hold_view`]), lines this
        // feed pushes into history must not move the rows in view. At the bottom of the scrollback
        // scrolling leaves the display offset alone, so raising it after the parse by exactly what
        // went into history holds the view still; the emulator bounds the raise by the scrollback
        // limit, the alternate screen - which has no scrollback to hold still against - is never
        // pinned, and a feed that ends on the other screen than it started on raises nothing: its
        // `scrolled_lines` before and after then belong to two different grids, so their
        // difference measures nothing. A feed that dips into the alternate screen and comes back
        // reads the same grid twice, so its raise stands. The log's slicing in
        // [`Self::advance_and_log`] leaves the sum alone: the raise is taken once, after all slices.
        let alt_before = self.term.mode().contains(TermMode::ALT_SCREEN);
        let pinned = self.hold_view && !alt_before && self.term.grid().display_offset() == 0;
        let scrolled = pinned.then(|| self.term.grid().scrolled_lines());
        self.advance_and_log(bytes);
        if let Some(before) = scrolled {
            let delta = self.term.grid().scrolled_lines() - before;
            let same_screen = alt_before == self.term.mode().contains(TermMode::ALT_SCREEN);
            if delta > 0 && same_screen {
                self.scroll(delta.min(i64::from(i32::MAX)) as i32);
            }
        }
    }

    /// Add one to the advance counter the tests read (a no-op outside test builds, where the
    /// compiler removes the call entirely). [`Self::advance_and_log`] calls it at each of its
    /// two `parser.advance` sites.
    #[cfg(test)]
    fn count_advance(&mut self) {
        self.advances += 1;
    }

    #[cfg(not(test))]
    #[inline(always)]
    fn count_advance(&mut self) {}

    /// Advance the parser over `bytes`, logging the rows each slice moves into history.
    ///
    /// With a log installed the bytes are parsed in slices a screen of scrollback wide, running
    /// the log hook after every slice: one `advance` over a burst bigger than the scrollback
    /// would evict the oldest rows while they were still unseen by the hook, and a live log may
    /// not lose them. A slice is at most one scrollback-worth of new rows, so the newest
    /// `scrollback_lines` rows are always in history when the hook runs and none enters
    /// history unseen. A slice also ends just before each `ESC[3J` it contains, so the hook
    /// sees the rows an `ESC[2J` scrolled in before the purge wipes them. Without a log the
    /// single-advance fast path stays, and either way one feed is exactly one generation bump.
    fn advance_and_log(&mut self, bytes: &[u8]) {
        if self.log.is_none() {
            self.count_advance();
            self.parser.advance(&mut self.term, bytes);
        } else {
            // The bound is in rows of scrollback: a slice moves at most one scrollback-worth of
            // new rows. Its floor of one row is as small as a bound can get, and a pane with
            // less scrollback than screen height has passed it already: a single byte there can
            // scroll a whole screen - more rows than the scrollback keeps - and the evicted
            // oldest enter the file under a not-logged marker. No byte bound helps a scrollback
            // shorter than a screen. The same marking covers a synchronized update (`CSI ? 2026
            // h` through `l`): the parser defers the block's actions and applies them together,
            // so a burst or a clear packed into one block can move more than one slice's worth
            // of rows before any hook runs — those rows enter history unseen of the hook and the
            // marker names them, exactly as an oversized scroll does.
            let slice_len = (self.scrollback_limit() / self.term.grid().screen_lines()).max(1);
            let mut rest = bytes;
            while !rest.is_empty() {
                let window = &rest[..rest.len().min(slice_len)];
                // A purge must not wipe rows the hook has not written yet: end the slice just
                // short of it so they are logged first. `ESC[3J` (`clear`'s third byte-pair) and
                // `ESC c` (a reset) both empty the scrollback, and each leaves `scrolled_lines`
                // where it stands (only a scroll moves that counter, `Grid::reset` keeps it), so
                // the watermark still counts the rows that come after the purge. A reset wipes
                // the shown rows too; those never entered history, so they stay out of the log,
                // marker-free, as the design accepts.
                let take = match history_clear_at(window) {
                    // The purge opens this slice: advance it alone, hook after.
                    Some((0, len)) => len,
                    // End the slice just short of the purge; the next one opens on it.
                    Some((p, _)) => p,
                    None => window.len(),
                };
                self.count_advance();
                self.parser.advance(&mut self.term, &window[..take]);
                crate::log::log_new_rows(self);
                rest = &rest[take..];
            }
        }
        self.generation += 1;
    }

    /// Hold output until this terminal's cell size is known for real.
    ///
    /// A window that has not laid out yet does not know its cell pixels or even its window scale,
    /// and the emulator fixes a picture's cell span the moment it parses it: output parsed then is
    /// placed against the wrong pixels for good - on a 2x display a 160 px image covers twice its
    /// cells - and `CSI 14 t` / `CSI 16 t` answer wrong, so programs size themselves wrong too.
    /// While held, [`Terminal::feed`] only queues bytes; the first [`Terminal::resize`] or
    /// [`Terminal::sized`] - what a pane's view does at its first layout measured at the scale its
    /// window reported - parses them, in order, against the new size, and their replies are then
    /// answered from it. Past [`HOLD_CAP`] the hold releases on its own so a pane that never lays
    /// out cannot grow memory without bound.
    ///
    /// [`Terminal::new`] does not hold: a host that sizes its terminal itself (tests, export, a
    /// headless run) parses at once.
    pub fn hold_until_sized(&mut self) {
        self.holding = true;
    }

    /// Whether output is still waiting for the pane's first real grid.
    pub fn holding(&self) -> bool {
        self.holding
    }

    /// How many bytes [`Terminal::feed`] has taken and not yet parsed, waiting for the grid this
    /// pane's view will report (see [`Terminal::holding`]). A host can use it to tell held output
    /// from no output at all; tests use it to wait for a program's first write to arrive.
    #[doc(hidden)]
    pub fn held_bytes(&self) -> usize {
        self.pending.len()
    }

    /// The pane's real cell size is now in this terminal (its view laid out at the scale its window
    /// reported): parse what [`Terminal::feed`] held, in order, and stop holding. Returns whether
    /// bytes were parsed, so a caller can tell output that landed from nothing happening.
    ///
    /// [`Terminal::resize`] calls this after applying the new size and cell pixels; call it directly
    /// when the terminal already had this grid (a session started at the size its pane turned out
    /// to need) and so did not resize.
    pub fn sized(&mut self) -> bool {
        if !self.holding {
            return false;
        }
        self.holding = false;
        let bytes = std::mem::take(&mut self.pending);
        if bytes.is_empty() {
            return false;
        }
        // One call, in the order it arrived: the parser is a byte-stream state machine, so this
        // parses exactly as the individual feeds would have — and logging, if any, slices it
        // the same way the live feeds would have.
        self.advance_and_log(&bytes);
        true
    }

    /// This terminal's id in the app-wide image store ([`crate::images::store`]). The store
    /// accounts decoded pixels per owner so one tab cannot crowd the others out, and frees a
    /// tab's whole budget when this terminal drops.
    pub fn image_owner(&self) -> u64 {
        self.image_owner
    }

    /// Report the result of decoding an image the store took from [`crate::images::store`]'s
    /// queue: `Ok` lets the emulator answer the program's transmission `OK`, the errors answer
    /// `EBADPNG` and `ENOMEM`. The store calls this from its worker, then calls the owner's
    /// [`crate::images::OwnerHooks::deliver`] hook, which takes the events this raised out of the
    /// queue together with whatever output had queued ahead of them.
    pub fn image_decoded(
        &mut self,
        key: feathercritty::event::ImageKey,
        result: Result<(), feathercritty::event::ImageDecodeError>,
    ) {
        self.term.image_decoded(key, result);
        self.generation += 1;
    }

    /// Run the graphics protocols' stall watchdog (see `Term::tick`): drops a stalled chunked
    /// kitty transmission and delivers image events parked by a resize. Call after feeding bytes
    /// so replies arrive even while the terminal is otherwise idle.
    pub fn tick(&mut self, now: std::time::Instant) {
        self.term.tick(now);
        self.generation += 1;
    }

    /// Turn the oldest scrollback image into a placeholder line and release it outright, so a
    /// session over its share of the image store can reclaim memory until enough went (`None`
    /// when scrollback holds no image). The emulator sends the matching `ImageReleased`.
    pub fn evict_oldest_scrollback_image(&mut self) -> Option<feathercritty::event::ImageKey> {
        let key = self.term.evict_oldest_scrollback_image();
        if key.is_some() {
            self.generation += 1;
        }
        key
    }

    /// Accept the kitty keyboard protocol from programs (off by default). While off, programs'
    /// requests to push, pop, set or query enhancement flags are ignored, so keys keep their
    /// legacy encoding. Switching it either way drops any flags a program has set.
    pub fn set_kitty_keyboard(&mut self, enabled: bool) {
        if self.config.kitty_keyboard == enabled {
            return;
        }
        self.config.kitty_keyboard = enabled;
        let seen = self.shared.lock().events.len();
        self.term.set_options(self.config.clone());
        self.drop_reannounced_title(seen);
        self.generation += 1;
    }

    /// Set the scrollback limit of the normal screen (the alternate screen keeps none). Raising
    /// it keeps everything; lowering it drops the oldest lines at once, and a view scrolled
    /// further back is pulled down to the new oldest line. Returns how many history lines were
    /// dropped. Like [`Terminal::set_kitty_keyboard`], the title the emulator re-announces is
    /// discarded.
    pub fn set_scrollback(&mut self, lines: usize) -> usize {
        // With no scrollback the normal screen keeps nothing a log could catch, so the log ends
        // here (flushing the screen) rather than watching rows vanish unlogged.
        if lines == 0 {
            crate::log::stop(self);
        }
        let before = self.history_len();
        self.config.scrolling_history = lines;
        let seen = self.shared.lock().events.len();
        self.term.set_options(self.config.clone());
        self.drop_reannounced_title(seen);
        self.generation += 1;
        before.saturating_sub(self.history_len())
    }

    /// The scrollback limit the `scrollback_lines` setting chose for the normal screen. Zero
    /// means no history at all, and an output log then has nothing to write from.
    pub fn scrollback_limit(&self) -> usize {
        self.config.scrolling_history
    }

    /// The file this pane's output log is writing to, or `None` when it is not logging.
    pub fn log_path(&self) -> Option<&Path> {
        self.log.as_ref().map(|sink| sink.path.as_path())
    }

    /// End this pane's output log: write the rows that newly entered history and the screen
    /// rows down to the cursor, tell the writer to close the file, and drop the sink (see
    /// [`crate::log::stop`]). Returns whether this pane was logging when the call arrived;
    /// [`Terminal::drop`] calls the same path, so a pane closed while logging still leaves a
    /// complete file.
    pub fn stop_log(&mut self) -> bool {
        crate::log::stop(self)
    }

    /// Compress history lines older than the `keep` newest (`None`: compress nothing, and
    /// decompress what is compressed). Only marks blocks: the work is done by history jobs,
    /// which [`crate::history_worker`] runs off the lock. Like [`Terminal::set_kitty_keyboard`],
    /// the title the emulator re-announces is discarded.
    pub fn set_history_compression(&mut self, keep: Option<usize>) {
        if self.config.history_compression == keep {
            return;
        }
        self.config.history_compression = keep;
        let seen = self.shared.lock().events.len();
        self.term.set_options(self.config.clone());
        self.drop_reannounced_title(seen);
        self.generation += 1;
    }

    /// The history compression setting (`None`: off).
    pub fn history_compression(&self) -> Option<usize> {
        self.config.history_compression
    }

    /// Whether history blocks may be waiting to be compressed or decompressed. O(1), so it is
    /// checked after every feed.
    pub fn has_history_jobs(&self) -> bool {
        self.term.has_history_jobs()
    }

    /// The next history job, with a copy of its block; run it without the lock.
    pub fn next_history_job(&mut self) -> Option<HistoryJob> {
        self.term.next_history_job()
    }

    /// Up to `max` history jobs, oldest first; run them without the lock.
    pub fn next_history_jobs(&mut self, max: usize) -> Vec<HistoryJob> {
        self.term.next_history_jobs(max)
    }

    /// Install a finished history job. `false` when the result is stale (the history changed
    /// since the job was taken) and was dropped; that is normal.
    pub fn install_history_job(&mut self, done: HistoryDone) -> bool {
        self.term.install_history_job(done)
    }

    /// Free the decompressed history blocks kept for reads (up to 256 KiB with compression on;
    /// nothing otherwise). Called once after a sweep of the whole history (a search, an export),
    /// so the blocks it read last do not stay resident.
    pub fn drop_history_cache(&mut self) {
        self.term.drop_history_cache();
        #[cfg(test)]
        {
            self.cache_drops += 1;
        }
    }

    /// Run and install every pending history job now, under the caller's lock (tests and
    /// measurements; the app leaves them to [`crate::history_worker`]).
    pub fn run_history_jobs(&mut self) {
        self.term.run_history_jobs();
    }

    /// Lines of scrollback the normal screen holds (while the alternate screen is up, the
    /// normal screen's, which is kept aside).
    pub fn history_len(&self) -> usize {
        if self.term.mode().contains(TermMode::ALT_SCREEN) {
            self.term.inactive_grid().history_size()
        } else {
            self.term.grid().history_size()
        }
    }

    /// Setting options re-announces the current title; nothing changed, so remove that one event
    /// (raised after `seen` events were pending) and keep any title a program set before.
    fn drop_reannounced_title(&self, seen: usize) {
        let mut sh = self.shared.lock();
        if let Some(i) =
            (seen..sh.events.len()).find(|&i| matches!(sh.events[i], TermEvent::Title(_)))
        {
            sh.events.remove(i);
        }
    }

    pub fn kitty_keyboard(&self) -> bool {
        self.config.kitty_keyboard
    }

    /// Show pictures programs send (`enabled`), and whether a picture whose rows have all scrolled
    /// off the screen stays in the history or becomes a line saying how big it was
    /// (`keep_scrollback`).
    ///
    /// Switching `enabled` off drops everything the emulator already stored or displayed: each
    /// picture on screen gets one [`TermEvent::ImageReleased`] and its cells are freed; programs'
    /// picture sequences are consumed and answered as unsupported from then on. Switching it back
    /// on does not bring the pictures back. Unlike [`Terminal::set_kitty_keyboard`], nothing is
    /// re-announced here, so no title event needs dropping.
    pub fn set_images(&mut self, enabled: bool, keep_scrollback: bool) {
        if self.images_enabled != enabled {
            self.images_enabled = enabled;
            self.term.set_images_enabled(enabled);
            self.generation += 1;
        }
        if self.scrollback_images != keep_scrollback {
            self.scrollback_images = keep_scrollback;
            self.term.set_scrollback_images(keep_scrollback);
            self.generation += 1;
        }
    }

    /// Whether pictures programs send are shown (the `inline_images` setting).
    pub fn images_enabled(&self) -> bool {
        self.images_enabled
    }

    /// Whether pictures stay when their rows scroll off the screen (the `scrollback_images`
    /// setting).
    pub fn scrollback_images(&self) -> bool {
        self.scrollback_images
    }

    /// Start with grapheme clusters on (DEC private mode 2027) after a reset or a restart. This
    /// only sets the default: the mode a running program has is never flipped. Like
    /// [`Terminal::set_kitty_keyboard`], the title the emulator re-announces is discarded.
    pub fn set_grapheme_clusters(&mut self, on: bool) {
        if self.config.grapheme_clusters == on {
            return;
        }
        self.config.grapheme_clusters = on;
        let seen = self.shared.lock().events.len();
        self.term.set_options(self.config.clone());
        self.drop_reannounced_title(seen);
        self.generation += 1;
    }

    /// The grapheme clusters default (the setting), not the live mode.
    pub fn grapheme_clusters(&self) -> bool {
        self.config.grapheme_clusters
    }

    /// Put mode 2027 back to the default, for a new session taking over this terminal.
    pub fn reset_grapheme_clusters(&mut self) {
        self.term.reset_grapheme_cluster_mode();
        self.generation += 1;
    }

    /// Counter bumped by every change that can alter what is drawn.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The current text selection, in grid coordinates.
    ///
    /// Stored as the emulator's own selection, which moves with its text when output scrolls and
    /// is dropped when that text is erased or scrolls out of history.
    pub fn selection(&self) -> Option<Selection> {
        let range = self.term.selection.as_ref()?.to_range(&self.term)?;
        let mut sel = Selection::start(range.start);
        sel.update(range.end);
        Some(sel)
    }

    pub fn set_selection(&mut self, selection: Option<Selection>) {
        self.term.selection = selection.map(|s| {
            let (start, end) = s.bounds();
            let mut inner = EmuSelection::new(SelectionType::Simple, start, Side::Left);
            inner.update(end, Side::Right);
            inner
        });
        self.generation += 1;
    }

    /// Show the oldest line of the scrollback.
    pub fn scroll_to_top(&mut self) {
        self.term.scroll_display(Scroll::Top);
        self.generation += 1;
    }

    /// Show the newest output (leave scrollback).
    pub fn scroll_to_bottom(&mut self) {
        self.term.scroll_display(Scroll::Bottom);
        self.generation += 1;
    }

    /// Resize the grid, and with it the cell size programs are told: the new grid carries the
    /// window's physical scale (see [`Self::set_cell_pixel_size`]). This is a pane's first real
    /// grid for the purposes of [`Self::hold_until_sized`], so anything that waited for it is
    /// parsed here, after the new size and cell pixels are applied.
    pub fn resize(&mut self, size: GridSize) {
        self.shared.lock().size = size;
        let (cell_w, cell_h) = size.physical_cell();
        let (cols_before, rows_before) = {
            let g = self.term.grid();
            (g.columns(), g.screen_lines())
        };
        let new_cols = usize::from(size.cols.max(1));
        let new_rows = usize::from(size.rows.max(1));
        // A log is the only reason to split the resize in two. When rows and columns change at
        // once, one resize at the new width reflows the very rows the height change is pushing
        // into history while none of them has been logged yet: they land below the new seam and
        // are lost silently. At the old width they enter history, get logged as they arrive, and
        // only then does the width change reflow what remains, with the cut moving the
        // watermark to the new seam. Without a sink the single resize stands exactly as always.
        let both_dims = self.log.is_some() && new_cols != cols_before && new_rows != rows_before;
        if both_dims {
            self.term.resize(Dims {
                cols: cols_before,
                rows: new_rows,
            });
            crate::log::log_new_rows(self);
        }
        self.term.resize(dims(size));
        self.term.set_cell_pixel_size(cell_w, cell_h);
        // A width change reflows the grid, and with it the stable lines the log tracks: cut the
        // live batch at the seam so the reflowed rows are never double-counted (see
        // [`crate::log::resize_cut`]). A height change scrolls rows out of the viewport into
        // history (or back out of it) with no bytes to trigger the hook, so log those arrivals
        // too; only a size that changes nothing leaves the log untouched.
        if self.log.is_some() {
            if self.term.grid().columns() != cols_before {
                crate::log::resize_cut(self);
            } else {
                crate::log::log_new_rows(self);
            }
        }
        self.generation += 1;
        self.sized();
    }

    /// The physical pixel size of one text cell. Placements convert pixels to cells with it, and
    /// `CSI 14 t` / `CSI 16 t` answer from it, so programs that size their output by the cell see
    /// what is drawn. Each axis is clamped to at least 1 by the emulator.
    pub fn set_cell_pixel_size(&mut self, width: u32, height: u32) {
        self.term.set_cell_pixel_size(width, height);
        self.generation += 1;
    }

    /// Set the palette used to answer colour queries.
    pub fn set_colors(&mut self, foreground: Rgb, background: Rgb, cursor: Rgb, ansi: [Rgb; 16]) {
        let mut sh = self.shared.lock();
        sh.foreground = foreground;
        sh.background = background;
        sh.cursor = cursor;
        sh.ansi = ansi;
        drop(sh);
        self.generation += 1;
    }

    pub fn size(&self) -> GridSize {
        self.shared.lock().size
    }

    /// Scroll the viewport; positive moves towards older history.
    pub fn scroll(&mut self, delta_lines: i32) {
        self.term.scroll_display(Scroll::Delta(delta_lines));
        self.generation += 1;
    }

    /// Keep the view still while new output arrives, for as long as the user holds a selection
    /// over the pane's edge (see [`crate::widget::input`]). What a [`Terminal::feed`] sends into
    /// history raises the display offset by the same amount, so the rows under the selection do
    /// not move; the scrollback limit still bounds the view, and the alternate screen is never
    /// pinned because it has no scrollback. Nothing this changes is drawn, so it does not bump
    /// [`Terminal::generation`].
    pub fn set_hold_view(&mut self, hold: bool) {
        self.hold_view = hold;
    }

    /// Whether a held selection pins the view (see [`Terminal::set_hold_view`]).
    pub fn hold_view(&self) -> bool {
        self.hold_view
    }

    pub fn mode(&self) -> TermMode {
        *self.term.mode()
    }

    pub fn take_events(&mut self) -> Vec<TermEvent> {
        std::mem::take(&mut self.shared.lock().events)
    }

    pub fn term(&self) -> &Term<EventProxy> {
        &self.term
    }
}

impl Drop for Terminal {
    /// Hand this terminal's id back to the image store: queued work for it is dropped and its
    /// share of the app-wide budget is freed (the store holds no strong reference back, so the
    /// tab dropping is what ends the terminal → hooks → store chain).
    fn drop(&mut self) {
        crate::images::store().drop_owner(self.image_owner);
        // A pane closed while logging must not leave a half-written file: stopping here flushes
        // the screen and seals the last batch (see [`crate::log::stop`]). Sends never block, so
        // this is safe even when the terminal's last reference drops on the log writer thread
        // itself, mid-backfill.
        self.stop_log();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use feathercritty::index::{Column, Line};
    use feathercritty::term::cell::Flags;
    use feathercritty::vte::ansi::{Color, Rgb};

    fn size(cols: u16, rows: u16) -> GridSize {
        GridSize {
            cols,
            rows,
            cell_width: 8.0,
            cell_height: 16.0,
            scale: 1.0,
        }
    }

    /// A grid of fractional cells (logical px) in a window at `scale`.
    fn grid_of(cols: u16, rows: u16, cell_width: f32, cell_height: f32, scale: f32) -> GridSize {
        GridSize {
            cols,
            rows,
            cell_width,
            cell_height,
            scale,
        }
    }

    /// A fractional advance (7.4) and a ceiled line height (15.6): what `measure` gives a font
    /// whose size is not a whole multiple of 5.
    #[test]
    fn physical_cell_is_the_logical_cell_rounded_at_the_scale() {
        for (scale, w, h) in [(1.0, 7, 16), (2.0, 15, 31), (1.25, 9, 20), (1.5, 11, 23)] {
            let g = grid_of(80, 24, 7.4, 15.6, scale);
            assert_eq!(g.physical_cell(), (w, h), "scale {scale}");
        }
    }

    #[test]
    fn physical_cell_is_at_least_one_pixel() {
        let tiny = grid_of(80, 24, 0.2, 0.4, 1.0);
        assert_eq!(tiny.physical_cell(), (1, 1));
        // A window that reported no scale at all still has cells of a whole pixel.
        let unscaled = grid_of(80, 24, 7.4, 15.6, 0.0);
        assert_eq!(unscaled.physical_cell(), (1, 1));
    }

    /// The area a program is told must be the physical cell by the cells, not the whole grid
    /// rounded once: `TIOCGWINSZ` and `CSI 14 t` report the area, and programs divide it by their
    /// column and row counts to get the cell size. Rounding the grid as a whole (1680 x 972 here)
    /// would divide back to a different cell than images are placed with.
    #[test]
    fn physical_area_is_the_physical_cell_by_the_cells() {
        let g = grid_of(100, 30, 8.4, 16.2, 2.0);
        assert_eq!(g.physical_cell(), (17, 32), "8.4 and 16.2 px at 2x");
        assert_eq!(g.physical_area(), (1700, 960));

        let at_one = grid_of(100, 30, 8.4, 16.2, 1.0);
        assert_eq!(at_one.physical_cell(), (8, 16));
        assert_eq!(at_one.physical_area(), (800, 480));
    }

    #[test]
    fn the_area_divides_back_to_the_physical_cell() {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let g = grid_of(100, 30, 8.4, 16.2, scale);
            let (cell_w, cell_h) = g.physical_cell();
            let (w, h) = g.physical_area();
            assert_eq!(w / u32::from(g.cols), cell_w, "scale {scale}, width");
            assert_eq!(h / u32::from(g.rows), cell_h, "scale {scale}, height");
        }
    }

    #[test]
    fn physical_area_of_an_empty_axis_is_zero() {
        let g = grid_of(0, 0, 8.0, 16.0, 2.0);
        assert_eq!(g.physical_area(), (0, 0));
        assert_eq!(
            g.physical_cell(),
            (16, 32),
            "the cell is still a whole pixel"
        );
        let rows_only = grid_of(40, 0, 8.0, 16.0, 1.0);
        assert_eq!(rows_only.physical_area(), (320, 0));
    }

    #[test]
    fn physical_sizes_saturate_instead_of_overflowing() {
        let huge = grid_of(u16::MAX, u16::MAX, 1e20, 1e20, 1e9);
        assert_eq!(huge.physical_cell(), (u32::MAX, u32::MAX));
        assert_eq!(huge.physical_area(), (u32::MAX, u32::MAX));
        // A product that is not even a finite number.
        let infinite = grid_of(10, 10, f32::MAX, f32::MAX, f32::MAX);
        assert_eq!(infinite.physical_cell(), (u32::MAX, u32::MAX));
        assert_eq!(infinite.physical_area(), (u32::MAX, u32::MAX));
    }

    #[test]
    fn feed_plain_text_lands_in_grid() {
        let mut t = Terminal::new(size(80, 24), 100);
        t.feed(b"hi");
        let g = t.term().grid();
        assert_eq!(g.screen()[Line(0)][Column(0)].c, 'h');
        assert_eq!(g.screen()[Line(0)][Column(1)].c, 'i');
    }

    #[test]
    fn sgr_truecolor_sets_cell_fg() {
        let mut t = Terminal::new(size(80, 24), 100);
        t.feed(b"\x1b[38;2;10;20;30mX");
        let c = &t.term().grid().screen()[Line(0)][Column(0)];
        assert_eq!(
            c.fg,
            Color::Spec(Rgb {
                r: 10,
                g: 20,
                b: 30
            })
        );
    }

    #[test]
    fn wide_char_occupies_two_cells() {
        let mut t = Terminal::new(size(80, 24), 100);
        t.feed("界".as_bytes());
        let g = t.term().grid();
        assert!(
            g.screen()[Line(0)][Column(0)]
                .flags
                .contains(Flags::WIDE_CHAR)
        );
        assert!(
            g.screen()[Line(0)][Column(1)]
                .flags
                .contains(Flags::WIDE_CHAR_SPACER)
        );
    }

    #[test]
    fn resize_reflows_and_keeps_scrollback() {
        let mut t = Terminal::new(size(80, 24), 1000);
        for i in 0..100 {
            t.feed(format!("line {i}\r\n").as_bytes());
        }
        t.resize(size(40, 24));
        assert!(t.term().grid().history_size() > 0);
        assert_eq!(t.term().grid().columns(), 40);
    }

    #[test]
    fn scrollback_is_capped() {
        let mut t = Terminal::new(size(80, 24), 100);
        for i in 0..1000 {
            t.feed(format!("line {i}\r\n").as_bytes());
        }
        assert!(t.term().grid().history_size() <= 100);
        assert!(t.term().grid().history_size() > 0);
    }

    fn fill(t: &mut Terminal, n: usize) {
        for i in 0..n {
            t.feed(format!("line {i}\r\n").as_bytes());
        }
    }

    #[test]
    fn set_scrollback_raises_and_lowers_limit() {
        let mut t = Terminal::new(size(20, 5), 100);
        fill(&mut t, 500);
        assert_eq!(t.history_len(), 100);
        assert_eq!(t.set_scrollback(300), 0, "raising drops nothing");
        fill(&mut t, 500);
        assert_eq!(t.history_len(), 300);
        t.set_scrollback(50);
        assert_eq!(t.history_len(), 50);
        fill(&mut t, 500);
        assert_eq!(t.history_len(), 50, "the new limit holds as output arrives");
    }

    #[test]
    fn set_scrollback_keeps_alt_screen_at_zero() {
        let mut t = Terminal::new(size(20, 5), 100);
        fill(&mut t, 50);
        let held = t.history_len();
        t.feed(b"\x1b[?1049h");
        assert_eq!(t.term().grid().history_size(), 0);
        let dropped = t.set_scrollback(20);
        assert_eq!(
            dropped,
            held - 20,
            "the kept-aside normal screen is trimmed"
        );
        fill(&mut t, 100);
        assert_eq!(
            t.term().grid().history_size(),
            0,
            "alt screen has no history"
        );
        t.feed(b"\x1b[?1049l");
        assert_eq!(t.history_len(), 20);
    }

    #[test]
    fn set_scrollback_keeps_title() {
        let mut t = Terminal::new(size(20, 5), 100);
        t.feed(b"\x1b]2;my title\x07");
        assert_eq!(t.take_events(), vec![TermEvent::Title("my title".into())]);
        t.set_scrollback(10);
        assert!(t.take_events().is_empty(), "no title re-announced");
        t.feed(b"\x1b]2;next\x07");
        t.set_scrollback(20);
        assert_eq!(t.take_events(), vec![TermEvent::Title("next".into())]);
    }

    #[test]
    fn set_scrollback_reports_dropped_lines() {
        let mut t = Terminal::new(size(20, 5), 1000);
        fill(&mut t, 200);
        let held = t.history_len();
        assert!(held > 100);
        assert_eq!(t.set_scrollback(40), held - 40);
        assert_eq!(t.set_scrollback(40), 0);
        assert_eq!(t.set_scrollback(0), 40);
        assert_eq!(t.history_len(), 0);
    }

    #[test]
    fn lowering_scrollback_clamps_scrolled_view() {
        let mut t = Terminal::new(size(20, 5), 5000);
        fill(&mut t, 5100);
        assert_eq!(t.history_len(), 5000);
        t.scroll_to_top();
        assert_eq!(t.term().grid().display_offset(), 5000);
        let old_top = t.stable_line(feathercritty::index::Line(-5000));
        let old_kept = t.stable_line(feathercritty::index::Line(-1000));
        assert!(t.grid_line(old_top).is_some());
        assert_eq!(t.set_scrollback(1000), 4000);
        assert!(t.term().grid().display_offset() <= 1000);
        assert_eq!(t.grid_line(old_top), None, "dropped lines resolve to None");
        assert!(t.grid_line(old_kept).is_some());
        t.scroll(5);
        t.scroll_to_bottom();
    }

    #[test]
    fn device_attributes_query_produces_ptywrite() {
        let mut t = Terminal::new(size(80, 24), 100);
        t.feed(b"\x1b[c");
        let ev = t.take_events();
        assert!(
            ev.iter()
                .any(|e| matches!(e, TermEvent::PtyWrite(b) if !b.is_empty()))
        );
        assert!(t.take_events().is_empty());
    }

    fn reply(t: &mut Terminal) -> String {
        let b: Vec<u8> = t
            .take_events()
            .into_iter()
            .filter_map(|e| {
                if let TermEvent::PtyWrite(b) = e {
                    Some(b)
                } else {
                    None
                }
            })
            .flatten()
            .collect();
        String::from_utf8(b).unwrap()
    }

    #[test]
    fn osc11_background_query_gets_reply() {
        let mut t = Terminal::new(size(80, 24), 100);
        t.feed(b"\x1b]11;?\x07");
        assert!(reply(&mut t).contains("rgb:"));
    }

    #[test]
    fn csi_14t_gets_pixel_size_reply() {
        let mut t = Terminal::new(size(80, 24), 100);
        t.feed(b"\x1b[14t");
        assert_eq!(reply(&mut t), "\x1b[4;384;640t");
    }

    /// The emulator answers `CSI 16 t` (one cell) and `CSI 14 t` (the text area) from the physical
    /// cell size the host reported with `set_cell_pixel_size`, so a program that sizes its output
    /// by the cell uses the numbers the drawing actually uses.
    #[test]
    fn size_reports_answer_in_physical_pixels() {
        let mut t = Terminal::new(grid_of(10, 5, 8.4, 16.2, 2.0), 100);
        t.feed(b"\x1b[16t");
        assert_eq!(
            reply(&mut t),
            "\x1b[6;32;17t",
            "the cell at the window's scale"
        );
        t.feed(b"\x1b[14t");
        // 10 cells of 17 px, 5 rows of 32: the area the emulator answers is the physical cell by
        // the cells, exactly what `physical_area` reports and PTYs and SSH are told.
        let (w, h) = t.size().physical_area();
        assert_eq!((w, h), (170, 160));
        assert_eq!(reply(&mut t), format!("\x1b[4;{h};{w}t"));

        // Resizing carries the new grid's scale too.
        t.resize(grid_of(20, 8, 8.4, 16.2, 1.0));
        let (w, h) = t.size().physical_area();
        assert_eq!((w, h), (160, 128));
        t.feed(b"\x1b[16t\x1b[14t");
        assert_eq!(reply(&mut t), format!("\x1b[6;16;8t\x1b[4;{h};{w}t"));
    }

    #[test]
    fn osc52_read_gets_empty_reply() {
        let mut t = Terminal::new(size(80, 24), 100);
        t.feed(b"\x1b]52;c;?\x07");
        assert_eq!(reply(&mut t), "\x1b]52;c;\x07");
    }

    #[test]
    fn osc52_write_is_ignored() {
        let mut t = Terminal::new(size(80, 24), 100);
        t.feed(b"\x1b]52;c;aGVsbG8=\x07");
        assert!(t.take_events().is_empty());
    }

    fn select_word_and_scroll(prefill: usize) -> (String, String) {
        use feathercritty::index::Point;
        let mut t = Terminal::new(size(20, 5), 100);
        for i in 0..prefill {
            t.feed(format!("old {i}\r\n").as_bytes());
        }
        t.feed(b"\x1b[2J\x1b[Hhello world\r\n");
        let mut sel = Selection::start(Point::new(Line(0), Column(6)));
        sel.update(Point::new(Line(0), Column(10)));
        t.set_selection(Some(sel));
        let before = t.selection().unwrap().text(&t);
        for i in 0..8 {
            t.feed(format!("new {i}\r\n").as_bytes());
        }
        let after = t.selection().map(|s| s.text(&t)).unwrap_or_default();
        (before, after)
    }

    #[test]
    fn selection_follows_text_when_output_scrolls() {
        assert_eq!(select_word_and_scroll(0), ("world".into(), "world".into()));
        // Full history: lines drop off the top while history size stays constant.
        assert_eq!(
            select_word_and_scroll(500),
            ("world".into(), "world".into())
        );
    }

    #[test]
    fn generation_tracks_changes() {
        let mut t = Terminal::new(size(80, 24), 100);
        let g0 = t.generation();
        t.feed(b"x");
        let g1 = t.generation();
        assert!(g1 > g0);
        t.set_selection(None);
        assert!(t.generation() > g1);
    }

    #[test]
    fn scroll_to_bottom_leaves_history() {
        let mut t = Terminal::new(size(80, 24), 1000);
        for i in 0..100 {
            t.feed(format!("line {i}\r\n").as_bytes());
        }
        t.scroll(10);
        assert_eq!(t.term().grid().display_offset(), 10);
        t.scroll_to_bottom();
        assert_eq!(t.term().grid().display_offset(), 0);
    }

    fn esc(t: &Terminal) -> Vec<u8> {
        use iced::keyboard::key::{Code, Named, Physical};
        use iced::keyboard::{Key, Modifiers};
        crate::encode_key(
            &Key::Named(Named::Escape),
            Physical::Code(Code::Escape),
            None,
            Modifiers::empty(),
            t.mode(),
        )
        .unwrap()
    }

    #[test]
    fn grapheme_setting_sets_default_not_live_mode() {
        let mut t = Terminal::new(size(80, 24), 100);
        assert!(!t.grapheme_clusters());
        t.set_grapheme_clusters(true);
        assert!(t.grapheme_clusters());
        assert!(
            !t.mode().contains(TermMode::GRAPHEME_CLUSTER),
            "never flips a live mode"
        );
        t.reset_grapheme_clusters();
        assert!(t.mode().contains(TermMode::GRAPHEME_CLUSTER));
    }

    /// `(char, wide)` for the first `n` cells of line 0.
    fn cells(t: &Terminal, n: usize) -> Vec<(char, bool)> {
        (0..n)
            .map(|c| {
                let cell = &t.term().grid().screen()[Line(0)][Column(c)];
                (cell.c, cell.flags.contains(Flags::WIDE_CHAR))
            })
            .collect()
    }

    const CLUSTERS: &str = "🇮🇹 👍🏽 👨\u{200D}👩\u{200D}👧 ❤\u{FE0F}";

    #[test]
    fn clusters_with_mode_one_cell_each() {
        let mut t = Terminal::new(size(80, 24), 100);
        t.feed(format!("\x1b[?2027h{CLUSTERS}").as_bytes());
        let wide: Vec<char> = cells(&t, 11)
            .into_iter()
            .filter(|&(_, wide)| wide)
            .map(|(c, _)| c)
            .collect();
        assert_eq!(wide, ['🇮', '👍', '👨', '❤']);
        assert_eq!(t.term().grid().cursor.point.column, Column(11));
    }

    #[test]
    fn clusters_without_mode_unchanged() {
        let mut t = Terminal::new(size(80, 24), 100);
        t.feed(CLUSTERS.as_bytes());
        // Regional indicators and the family's members take cells of their own; zero-width
        // pieces attach to the cell before them: 2 + 1 + 4 + 1 + 6 + 1 + 1 columns.
        assert_eq!(t.term().grid().cursor.point.column, Column(16));
        assert_eq!(cells(&t, 2), [('🇮', false), ('🇹', false)]);
    }

    #[test]
    fn kitty_requests_ignored_when_setting_off() {
        let mut t = Terminal::new(size(80, 24), 100);
        assert!(!t.kitty_keyboard());
        t.feed(b"\x1b[>1u\x1b[=8;1u\x1b[?u");
        assert!(!t.mode().intersects(TermMode::KITTY_KEYBOARD_PROTOCOL));
        assert!(reply(&mut t).is_empty(), "no answer to the flags query");
        assert_eq!(esc(&t), b"\x1b");
    }

    #[test]
    fn kitty_push_query_set_pop_when_setting_on() {
        let mut t = Terminal::new(size(80, 24), 100);
        t.set_kitty_keyboard(true);
        t.feed(b"\x1b[>1u");
        assert!(t.mode().contains(TermMode::DISAMBIGUATE_ESC_CODES));
        assert_eq!(esc(&t), b"\x1b[27u");
        t.feed(b"\x1b[?u");
        assert_eq!(reply(&mut t), "\x1b[?1u");
        t.feed(b"\x1b[=10;2u");
        assert!(t.mode().contains(
            TermMode::DISAMBIGUATE_ESC_CODES
                | TermMode::REPORT_EVENT_TYPES
                | TermMode::REPORT_ALL_KEYS_AS_ESC
        ));
        t.feed(b"\x1b[<u");
        assert!(!t.mode().intersects(TermMode::KITTY_KEYBOARD_PROTOCOL));
        assert_eq!(esc(&t), b"\x1b");
    }

    #[test]
    fn turning_kitty_off_drops_active_flags() {
        let mut t = Terminal::new(size(80, 24), 100);
        t.feed(b"\x1b]0;keep\x07");
        t.take_events();
        t.feed(b"\x1b]0;pending\x07");
        t.set_kitty_keyboard(true);
        assert_eq!(
            t.take_events(),
            vec![TermEvent::Title("pending".into())],
            "a title set before the toggle is kept, the re-announcement dropped"
        );
        t.feed(b"\x1b[>31u");
        assert!(t.mode().contains(TermMode::KITTY_KEYBOARD_PROTOCOL));
        t.set_kitty_keyboard(false);
        assert!(!t.mode().intersects(TermMode::KITTY_KEYBOARD_PROTOCOL));
        assert!(t.take_events().is_empty(), "no spurious title event");
        assert_eq!(esc(&t), b"\x1b");
    }

    /// Depth of the flag stack, measured by popping: pops `n` and reports whether any
    /// flags remain. Leaves the stack shorter.
    fn flags_after_popping(t: &mut Terminal, n: u16) -> bool {
        t.feed(format!("\x1b[<{n}u").as_bytes());
        t.mode().intersects(TermMode::KITTY_KEYBOARD_PROTOCOL)
    }

    fn pushes(n: usize) -> Vec<u8> {
        b"\x1b[>1u".repeat(n)
    }

    /// Regression test for the feathercritty fix (its README, change 1): a full
    /// flag stack evicts its oldest entry instead of panicking.
    #[test]
    fn flag_stack_floods_do_not_crash_and_stay_capped() {
        let mut t = Terminal::new(size(80, 24), 100);
        t.set_kitty_keyboard(true);
        let flood = pushes(5000);
        t.feed(&flood);
        assert!(t.mode().contains(TermMode::DISAMBIGUATE_ESC_CODES));
        // Capped at 4096 entries: popping 4095 leaves one, the next pop empties it.
        assert!(flags_after_popping(&mut t, 4095));
        assert!(!flags_after_popping(&mut t, 1));
        // One byte at a time.
        for chunk in flood.chunks(1) {
            t.feed(chunk);
        }
        assert!(flags_after_popping(&mut t, 4095));
        assert!(!flags_after_popping(&mut t, 1));
    }

    #[test]
    fn screen_swaps_cannot_grow_the_flag_stack_past_its_cap() {
        let mut t = Terminal::new(size(80, 24), 100);
        t.set_kitty_keyboard(true);
        // `CSI ? 1049 ; 0 ; 0 ... h` with 31 extra parameters still swaps screens.
        let extra = ";0".repeat(31);
        let enter = format!("\x1b[?1049{extra}h");
        let leave = format!("\x1b[?1049{extra}l");
        let burst = pushes(128);
        for _ in 0..40 {
            t.feed(&burst);
            t.feed(enter.as_bytes());
            t.feed(b"\x1b[<128u");
            t.feed(leave.as_bytes());
        }
        assert!(!t.mode().contains(TermMode::ALT_SCREEN));
        // Main screen holds 40 * 128 = 5120 pushes, capped at 4096.
        assert!(flags_after_popping(&mut t, 4095));
        assert!(!flags_after_popping(&mut t, 1));
    }

    /// A sixel on screen, then the setting switched off: the placement is gone at once and its
    /// image released exactly once; switching it back on does not bring it back.
    #[test]
    fn switch_off_clears_images() {
        let mut t = Terminal::new(size(80, 24), 100);
        // Cells of 8x16 px: the picture below covers one cell.
        t.set_cell_pixel_size(8, 16);
        assert!(t.images_enabled(), "on by default");
        // A red 4x12 px sixel: four painted columns, then a second band of four.
        t.feed(b"\x1bPq#0;2;100;0;0#0~~~~-~~~~\x1b\\");
        let keys: Vec<ImageKey> = t
            .take_events()
            .iter()
            .filter_map(|e| match e {
                TermEvent::ImageReceived { key, data } => {
                    match data {
                        ImageData::Rgba { width, height, .. } => {
                            assert_eq!((*width, *height), (4, 12))
                        }
                        ImageData::Encoded { .. } => panic!("a sixel's pixels arrive decoded"),
                    }
                    Some(*key)
                }
                _ => None,
            })
            .collect();
        assert_eq!(keys.len(), 1, "one picture arrives");
        let key = keys[0];
        assert_eq!(
            t.term().visible_placements().len(),
            1,
            "and it is on screen"
        );
        t.set_images(false, false);
        assert!(!t.images_enabled());
        assert!(!t.scrollback_images());
        assert!(
            t.term().visible_placements().is_empty(),
            "switching off clears what is on screen"
        );
        assert_eq!(
            t.take_events(),
            vec![TermEvent::ImageReleased(key)],
            "the picture is released exactly once"
        );
        t.set_images(true, false);
        assert!(
            t.term().visible_placements().is_empty(),
            "switching back on does not resurrect it"
        );
        assert!(t.take_events().is_empty());
    }

    /// The text of screen row `row`, spaces trimmed.
    fn line(t: &Terminal, row: usize) -> String {
        let cols = usize::from(t.size().cols);
        let grid = t.term().grid();
        let row: String = (0..cols)
            .map(|c| grid.screen()[Line(row as i32)][Column(c)].c)
            .collect();
        row.trim_end().to_string()
    }

    /// Minimal standard-alphabet base64 (padding included) for building kitty frames in tests.
    fn b64(bytes: &[u8]) -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let n = (u32::from(chunk[0]) << 16)
                | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
                | u32::from(*chunk.get(2).unwrap_or(&0));
            let t = |i: u32| T[i as usize] as char;
            out.push(t(n >> 18));
            out.push(t((n >> 12) & 63));
            out.push(if chunk.len() > 1 {
                t((n >> 6) & 63)
            } else {
                '='
            });
            out.push(if chunk.len() > 2 { t(n & 63) } else { '=' });
        }
        out
    }

    /// A terminal whose window has not laid out yet holds its output: nothing is parsed, and no
    /// query is answered, until the first resize brings the grid the pane really has.
    #[test]
    fn held_output_is_parsed_by_the_first_resize() {
        let mut t = Terminal::new(grid_of(80, 24, 8.0, 16.0, 1.0), 100);
        t.hold_until_sized();
        assert!(t.holding(), "the hold is opt-in but stays up");

        t.feed(b"hi\r\nthere");
        assert_eq!(line(&t, 0), "", "nothing is drawn while held");
        assert_eq!(line(&t, 1), "");
        assert!(t.take_events().is_empty());
        // A program asking for the cell size before the layout gets no answer yet.
        t.feed(b"\x1b[16t");
        assert!(reply(&mut t).is_empty(), "held output asks nothing");

        // The pane's first real grid: cells of 8.4x16.2 logical px in a 2x window = 17x32 px.
        t.resize(grid_of(40, 6, 8.4, 16.2, 2.0));
        assert!(!t.holding(), "the first resize releases the hold");
        assert_eq!(line(&t, 0), "hi");
        assert_eq!(line(&t, 1), "there");
        // The query that arrived while held is answered once, from the cells it was parsed against.
        assert_eq!(reply(&mut t), "\x1b[6;32;17t");

        // And output after the release parses at once, as ever.
        t.feed(b"\x1b[H\x1b[Jafter");
        assert_eq!(line(&t, 0), "after");
    }

    /// The defect this hold is for, end to end: a picture transmitted before the pane's first
    /// layout used to be placed against the provisional cells (8x16 px at scale 1), and its span
    /// never changed again. Held until that layout, it gets the span the real pixels imply.
    #[test]
    fn a_held_image_gets_its_span_from_the_new_cells() {
        // The grid a new window's first pane starts at: 80x24 cells of 8x16 logical px at scale 1.
        let mut t = Terminal::new(grid_of(40, 10, 8.0, 16.0, 1.0), 100);
        t.hold_until_sized();

        // A 160x32 px opaque picture (transmit and display, raw RGBA): 20 cells wide at the
        // provisional cells, 10 at the real ones.
        let pixels = vec![255u8; 160 * 32 * 4];
        t.feed(format!("\x1b_Ga=T,i=1,f=32,s=160,v=32;{}\x1b\\", b64(&pixels)).as_bytes());
        assert!(
            t.term().visible_placements().is_empty(),
            "nothing is placed while held"
        );

        // The window laid out on a 2x display: the same cells, twice the physical pixels.
        t.resize(grid_of(40, 10, 8.0, 16.0, 2.0));
        let placements = t.term().visible_placements();
        let [placement] = &placements[..] else {
            panic!("exactly one placement after the release, got {placements:?}");
        };
        assert_eq!(
            (placement.cols, placement.rows),
            (10, 1),
            "160x32 px against cells of 16x32 physical px"
        );
    }

    /// A pane that never lays out must not buffer forever: at the cap the hold releases, everything
    /// queued is parsed, and later output arrives as it would anywhere else.
    #[test]
    fn the_hold_releases_at_the_cap() {
        let mut t = Terminal::new(grid_of(80, 24, 8.0, 16.0, 1.0), 100);
        t.hold_until_sized();
        let chunk = vec![b'x'; HOLD_CAP / 2];

        t.feed(&chunk);
        assert!(t.holding(), "under the cap it still waits");
        assert_eq!(line(&t, 0), "");

        t.feed(&chunk);
        assert!(!t.holding(), "reaching the cap releases the hold");
        assert_eq!(line(&t, 0).len(), 80, "the queued bytes were parsed");

        // Past the cap this terminal is an ordinary one: no more buffering.
        t.feed(b"tail");
        assert!(line(&t, 23).ends_with('l'), "later output lands at once");
    }

    /// The same grid, already applied: nothing resizes, so `sized` is what releases the hold (this
    /// is the case a pane's first layout takes when its terminal was started at the size that
    /// layout turned out to need).
    #[test]
    fn sized_releases_output_without_a_resize() {
        let grid = grid_of(30, 8, 9.0, 18.0, 2.0);
        let mut t = Terminal::new(grid, 100);
        t.hold_until_sized();
        t.feed(b"ready");
        assert_eq!(line(&t, 0), "");

        assert!(t.sized(), "the bytes it waited for are parsed now");
        assert!(!t.holding());
        assert_eq!(line(&t, 0), "ready");
        assert!(!t.sized(), "and only once");
    }

    /// `Terminal::new` does not hold, so export, tests and any other host that sizes its own
    /// terminal keep parsing at once.
    #[test]
    fn a_fresh_terminal_parses_at_once() {
        let mut t = Terminal::new(size(80, 24), 100);
        assert!(!t.holding(), "the hold is opt-in");
        t.feed(b"hi");
        assert_eq!(line(&t, 0), "hi");
    }

    #[test]
    fn title_and_bell_events() {
        let mut t = Terminal::new(size(80, 24), 100);
        t.feed(b"\x1b]0;hello\x07\x07");
        let ev = t.take_events();
        assert!(ev.contains(&TermEvent::Title("hello".into())));
        assert!(ev.contains(&TermEvent::Bell));
    }

    /// The row the pane draws at viewport `row` (0 at the top), spaces trimmed: `Selection`
    /// numbers lines from the top of the screen buffer with history above it, so a row in view is
    /// `row - display_offset` (see `crate::widget::geometry::pixel_to_point`).
    fn visible_row(t: &Terminal, row: usize) -> String {
        let offset = t.term().grid().display_offset() as i32;
        let cols = usize::from(t.size().cols);
        Selection::on_line(row as i32 - offset, 0, cols - 1)
            .text(t)
            .trim_end()
            .to_string()
    }

    /// What a held selection pins: while the drag holds, output goes into the scrollback and the
    /// rows in view stay put - the view gives back exactly what history gained - and letting go
    /// lets output show its newest line again (see [`Terminal::set_hold_view`]).
    #[test]
    fn a_held_selection_keeps_the_view_while_output_arrives() {
        let mut t = Terminal::new(size(20, 5), 100);
        fill(&mut t, 20);
        t.set_hold_view(true);
        let before: Vec<String> = (0..5).map(|r| visible_row(&t, r)).collect();
        let held = t.history_len();

        t.feed(b"line 21\r\nline 22\r\nline 23\r\nline 24\r\nline 25\r\n");

        let after: Vec<String> = (0..5).map(|r| visible_row(&t, r)).collect();
        assert_eq!(
            after[..4],
            before[..4],
            "five lines of output moved no row in view"
        );
        // The one row that may differ is the bottom one: it is the cursor row, and new output
        // lands on it while every row above stays exactly where it was.
        assert_eq!(
            after[4], "line 21",
            "the new line lands on the cursor row at the bottom of the held view"
        );
        assert_eq!(
            t.term().grid().display_offset(),
            5,
            "the view gave back exactly the five lines that went into history"
        );
        assert!(
            t.history_len() >= held + 5,
            "what the feed sent is kept, not dropped"
        );

        // Letting go: the view is no longer pinned, so a pane at the bottom follows new output.
        t.set_hold_view(false);
        t.scroll_to_bottom();
        t.feed(b"line 26\r\n");
        assert_eq!(
            t.term().grid().display_offset(),
            0,
            "a released hold does not keep raising the view"
        );
        let rows: Vec<String> = (0..5).map(|r| visible_row(&t, r)).collect();
        assert!(
            rows.iter().any(|r| r == "line 26"),
            "the new line reaches the pane once the hold is released: {rows:?}"
        );

        // The alternate screen has no scrollback to hold still against: it is never pinned.
        t.feed(b"\x1b[?1049h");
        t.set_hold_view(true);
        t.feed(b"alt\r\n");
        assert_eq!(
            t.term().grid().display_offset(),
            0,
            "a hold on the alternate screen raises nothing"
        );
    }

    /// A feed whose parse ends on the other screen than it started on raises nothing: only the
    /// grid the hold is pinning may move the view through its own scrollback (see
    /// [`Terminal::feed`]).
    #[test]
    fn a_feed_that_ends_on_the_other_screen_raises_nothing() {
        let mut t = Terminal::new(size(20, 5), 100);
        fill(&mut t, 20);
        t.set_hold_view(true);

        // Entering the alternate screen inside a held feed: the count after the switch is the
        // fresh grid's, and the view gives back none of the jump between two grids' counts.
        t.feed(b"line 21\r\nline 22\r\n\x1b[?1049h");
        assert_eq!(
            t.term().grid().display_offset(),
            0,
            "a feed that ends on the alternate screen raises the held view by nothing"
        );
        t.feed(b"alt a\r\nalt b\r\nalt c\r\nalt d\r\nalt e\r\nalt f\r\n");
        assert_eq!(
            t.term().grid().display_offset(),
            0,
            "output on the alternate screen raises the held view by nothing either"
        );

        // Crossing back out inside one feed: the restored grid already holds its whole
        // scrollback, and raising by that count would jump the view up out of place.
        t.feed(b"\x1b[?1049l");
        assert_eq!(
            t.term().grid().display_offset(),
            0,
            "a feed starting on the alternate screen raises nothing: it counts the grid it restores"
        );

        // A round trip through the alternate screen inside one feed reads the pinned grid twice
        // (swap_alt restores that very grid), so the lines it fed on that grid raise the view by
        // exactly their number - which is what the guard is for: it stops other grids' counts,
        // not real output on the pinned one.
        t.feed(b"line 23\r\nline 24\r\n\x1b[?1049hx1\r\n\x1b[?1049l");
        assert_eq!(
            t.term().grid().display_offset(),
            2,
            "a feed that dips into the alternate screen and returns raises exactly the primary lines fed on it"
        );
    }
}
