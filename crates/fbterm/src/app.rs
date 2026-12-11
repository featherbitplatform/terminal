//! Application state and the update loop: windows of tabs, each tab one session.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::time::Duration;

use fbterm_config::{
    ConfigError, Paths, ProfileId, ProfileKind, ProfileStore, SavedState, Settings, TabBar,
    discover_shells,
};
use fbterm_secrets::{SecretBackend, SecretStore};
use fbterm_session::ssh::tunnel::{TunnelKey, TunnelState};
use fbterm_session::ssh::{SshContext, SshPool};
use fbterm_session::{EventSink, SessionEvent, SessionHandle, SessionId};
use fbterm_term::{GridSize, SearchOutcome, TerminalOutput, TerminalStyle};
use iced::window::{self, Screenshot};
use iced::{Event, Subscription, Task, Theme};
use parking_lot::Mutex;
use tokio::sync::mpsc::unbounded_channel;

use crate::archive_window::{ArchiveMsg, ArchiveState};
use crate::chrome::{self, BarAction, Chrome};
use crate::display_rate;
use crate::editor::{EditorMsg, EditorState};
use crate::find::FindMsg;
use crate::find::all::{FindAll, FindAllMsg};
use crate::keys::{Action, Bindings};
use crate::layout::PaneId;
use crate::palette::{PaletteMsg, Palettes, Recency};
use crate::prompts::{
    PromptEvent, PromptMsg, PromptQueues, PromptReceiver, UiPrompter, prompt_stream,
};
use crate::restore;
use crate::schemes_window::{SchemesMsg, SchemesState};
use crate::sessions::{EventReceiver, session_stream, write_notice};
use crate::settings_window::{SettingsMsg, SettingsState};
use crate::tabs::{Page, Pane, TabId, TabState, WindowState};
use crate::theme;
use crate::tunnels::{Tunnels, tunnel_stream};
use crate::tunnels_panel::{TunnelsMsg, TunnelsPanels};
use crate::visibility;
use crate::watch::{self, Changed, ConfigDir};

/// What a tab bar asks of its own window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TabBarMsg {
    Select(usize),
    Close(usize),
    /// A right-click on the tab at `index`: its menu, at `at` (window logical pixels).
    Menu {
        index: usize,
        at: iced::Point,
    },
    /// A double-click on the tab at `index`: rename it (see [`crate::tab_rename`]).
    Rename(usize),
    /// The sidebar's list scrolled: its offset and visible height (see `tab_sidebar.rs`).
    Scrolled {
        offset: f32,
        height: f32,
    },
    /// The top bar's tab strip scrolls by this many logical pixels (positive: toward later
    /// tabs): the wheel over it, or a drag near its edge.
    StripScroll(f32),
    /// A chevron of the top bar's tab strip: scroll it one tab toward `-1` (earlier tabs) or `1`.
    StripStep(i8),
    /// The sidebar's rule is being dragged: its new chosen width (window logical pixels,
    /// unclamped).
    SidebarResize(f32),
    /// The drag ended (or a double-click reset the width): remember it.
    SidebarResizeEnd,
    /// A click on the header of the sidebar's section at this index: fold or unfold it.
    ToggleGroup(usize),
    New,
    Profiles,
    /// The tunnels indicator: shows or hides the window's tunnels panel.
    Tunnels,
    /// The files button: shows or hides the window's file panel.
    Files,
    Settings,
}

/// A value handed through a (cloneable) message exactly once.
pub struct Delivered<T>(Arc<Mutex<Option<T>>>);

impl<T> Delivered<T> {
    pub fn new(value: T) -> Self {
        Self(Arc::new(Mutex::new(Some(value))))
    }
    pub fn take(&self) -> Option<T> {
        self.0.lock().take()
    }
}

impl<T> Clone for Delivered<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> std::fmt::Debug for Delivered<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Delivered(..)")
    }
}

#[allow(
    dead_code,
    reason = "some variants are sent by the palette, editor and restore"
)]
#[derive(Debug, Clone)]
pub(crate) enum Message {
    Session(SessionId, SessionEvent),
    /// A system font scan for missing suggested fonts finished (see `crate::theme_fonts`).
    FontsScanned(Arc<Vec<crate::theme_fonts::NewFace>>),
    Terminal(window::Id, PaneId, TerminalOutput),
    /// Focus, divider drags and the area of a window's panes.
    Tiles(window::Id, crate::tiles::TilesMsg),
    /// A tab or tile carried between the tab bar and the panes.
    Drag(window::Id, crate::windows::DragMsg),
    /// A pane's resize quiet period passed; applies if no newer resize came (its generation).
    ResizeSettled(PaneId, u64),
    /// Tab-bar and shortcut actions act on the focused window.
    NewTab,
    CloseTab(usize),
    /// `--perf-close-after`: close every tab of the window but the active one.
    PerfCloseOthers(window::Id),
    SelectTab(usize),
    NextTab,
    PrevTab,
    OpenProfile {
        profile: ProfileId,
        window: window::Id,
    },
    /// A dial finished; carries the pty size it was opened with.
    Connected(PaneId, Delivered<SessionHandle>, GridSize),
    ConnectFailed(PaneId, String),
    /// A dial was refused because the host key changed: fail the pane and explain.
    HostKeyChanged {
        pane: PaneId,
        host: String,
        port: u16,
        reason: String,
    },
    NewWindow,
    WindowOpened(window::Id),
    /// Any window (terminal, editor, Settings, ...) opened.
    AnyWindowOpened(window::Id),
    WindowFocused(window::Id),
    WindowUnfocused(window::Id),
    /// A terminal window became visible (`true`) or stopped being visible.
    WindowVisible(window::Id, bool),
    /// The refresh rate of the display a terminal window is on (`None`: unknown).
    DisplayRate(window::Id, Option<u32>),
    WindowClosed(window::Id),
    /// A click in a window's tab bar; acts on that window whatever has focus.
    TabBar(window::Id, TabBarMsg),
    /// A press on empty title-bar space, a drawn window control or a drawn window's edge:
    /// move, zoom, minimize, close or resize that window.
    TitleBar(window::Id, BarAction),
    /// Seen on a window while a move or resize request is watched (see [`crate::move_watch`]).
    MoveSeen(window::Id, crate::move_watch::Seen),
    /// The answer time of the watched move or resize request (its token) passed.
    MoveCheck(u64),
    Shortcut(window::Id, Action),
    DismissNotices,
    /// Palette input for one window.
    Palette(window::Id, PaletteMsg),
    /// The terminal's right-click menu in a window (see [`crate::context_menu`]).
    ContextMenu(window::Id, crate::context_menu::MenuMsg),
    /// The tab menu's own: the password copy and its clipboard clear.
    TabMenu(crate::tab_menu::TabMenuMsg),
    /// The button on the bar over a dropped pane: bring that pane back.
    Revive(window::Id, PaneId),
    /// Renaming a tab (see [`crate::tab_rename`]).
    Rename(crate::tab_rename::RenameMsg),
    /// The Welcome tab's.
    Welcome(crate::welcome::WelcomeMsg),
    /// The find bar of a window's active tab.
    Find(window::Id, FindMsg),
    /// A pane's find-bar search finished.
    Found {
        pane: PaneId,
        seq: u64,
        outcome: SearchOutcome,
    },
    /// Search a pane's find bar again for the output that arrived (one timer per burst).
    FindRefresh(PaneId),
    /// The find-in-all-tabs box, open in a window.
    FindAll(window::Id, FindAllMsg),
    /// One pane's part of a find-in-all-tabs search finished.
    FoundAll {
        seq: u64,
        pane: PaneId,
        outcome: SearchOutcome,
    },
    /// Debug aid: open the find bar or the box with a query once output has arrived.
    DebugFind {
        all: bool,
        query: String,
    },
    /// Debug aid: the rename field on the first window's active tab, with this text.
    DebugRename(String),
    /// Debug aid: start logging a window's active tab's focused pane to this file (the first
    /// window with such a pane, lowest window id first); `left` is how many more times it may
    /// wait for a pane that is up.
    DebugLog {
        path: PathBuf,
        left: u8,
    },
    Editor(EditorMsg),
    Settings(SettingsMsg),
    /// The Color schemes tab.
    Schemes(SchemesMsg),
    /// A window's tunnels panel.
    Tunnels(TunnelsMsg),
    /// The export and import window.
    Archive(ArchiveMsg),
    /// Exporting a tab to a file.
    Export(crate::export::ExportMsg),
    /// Logging a pane's output to a file.
    Log(crate::output_log::LogMsg),
    Prompt(PromptMsg),
    /// The main password dialogs and moving saved secrets.
    Vault(crate::saved_secrets::VaultMsg),
    /// The secret changes of profile editor save `seq` ran.
    EditorSecrets(u64, Delivered<Result<crate::editor::SecretResults, String>>),
    /// The saved secrets of profile editor duplicate `seq` were copied (how many), or not.
    EditorDuplicated(u64, Result<usize, String>),
    /// Quit has waited for the editor's saved-secret write as long as it will.
    ExitWaitOver,
    Shoot,
    Shot(Screenshot),
    /// The OS close button (or equivalent) was used on a window; see [`App::close_requested`].
    CloseRequested(window::Id),
    /// A window was resized (or has just reported its size).
    WindowResized(window::Id, iced::Size),
    /// The window is entering or has left native fullscreen: ask for its mode
    /// (see [`crate::fullscreen`]).
    FullscreenMoved(window::Id),
    /// The OS scale factor of a window (asked when it opens, and on a change).
    WindowScale(window::Id, f32),
    /// A window's mode, asked after a resize (entering or leaving full screen resizes).
    WindowMode(window::Id, window::Mode),
    /// Whether a window is maximized, asked after a resize where the chrome is drawn.
    WindowMaximized(window::Id, bool),
    /// The quiet period after a resize passed; saves if no newer resize happened (its count).
    SaveState(u64),
    /// `profiles.toml`, `settings.toml` and/or a file in `schemes/` changed on disk.
    ConfigChanged(Changed),
    /// A tunnel's state changed (see [`crate::tunnels`]).
    Tunnel(TunnelKey, TunnelState),
    /// The file panel (see [`crate::file_panel`]).
    FilePanel(crate::file_panel::FilePanelMsg),
    /// An update check finished (see [`crate::update`]): a newer release, none, or why not.
    UpdateChecked(Result<Option<crate::update::Available>, String>),
}

/// Where a settings change came from. The scrollback notice is for edits made in
/// `settings.toml` only; a change confirmed in the Settings tab already told the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SettingsSource {
    /// `settings.toml` was edited on disk and reloaded.
    File,
    /// The Settings tab applied it (for a lowered scrollback: after the user confirmed).
    Window,
}

/// Size used for sessions started before their window has laid out.
pub(crate) const DEFAULT_GRID: GridSize = GridSize {
    cols: 80,
    rows: 24,
    cell_width: 8.0,
    cell_height: 16.0,
    scale: 1.0,
};

/// Which window `FBTERM_SCREENSHOT` captures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShotWindow {
    Terminal,
    Editor,
    Settings,
    Schemes,
    Archive,
}

impl ShotWindow {
    /// What `FBTERM_SCREENSHOT_WINDOW` names; the terminal window for anything else.
    pub(crate) fn parse(name: Option<&str>) -> Self {
        match name {
            Some("editor") => Self::Editor,
            Some("settings") => Self::Settings,
            Some("schemes") => Self::Schemes,
            Some("archive") => Self::Archive,
            _ => Self::Terminal,
        }
    }
}

pub struct App {
    pub settings: Settings,
    /// Every action's chord: the platform defaults with `settings.keys` applied.
    pub bindings: Bindings,
    pub profiles: ProfileStore,
    /// Config problems found at startup (path:line: message), shown until dismissed.
    pub notices: Vec<String>,
    pub notices_dismissed: bool,
    /// Each window's tab sidebar list: scroll offset and visible height, as last scrolled.
    pub(crate) sidebar_scroll: HashMap<window::Id, (f32, f32)>,
    /// The active tab each window's sidebar last scrolled into view.
    pub(crate) sidebar_shown: HashMap<window::Id, TabId>,
    /// How far each window's top tab strip is scrolled (see `tab_strip.rs`).
    pub(crate) strip_offset: HashMap<window::Id, f32>,
    /// What each window's strip last scrolled the active tab into view for (see
    /// `tab_strip::StripSeen`): the reveal repeats only when that changes, so a scroll by hand
    /// is left alone.
    pub(crate) strip_seen: HashMap<window::Id, crate::tab_strip::StripSeen>,
    /// Each window's chosen sidebar width (see `tab_sidebar.rs`); absent: the default.
    pub(crate) sidebar_widths: HashMap<window::Id, f32>,
    /// Windows whose sidebar rule is being dragged (no row tooltips meanwhile).
    pub(crate) sidebar_resizing: HashSet<window::Id>,
    /// Windows whose column came back from the top: their next reveal unfolds nothing.
    pub(crate) sidebar_quiet: HashSet<window::Id>,
    /// Each window's folded tab groups, by key (see `tab_groups.rs`).
    pub(crate) collapsed: HashMap<window::Id, std::collections::BTreeSet<String>>,
    /// Each tab's group at the last regroup, to move a tab whose group changes.
    pub(crate) tab_group_seen: HashMap<TabId, crate::tab_groups::Group>,
    /// How many passwords the tab menu copied this run: a copy's clipboard clear runs only
    /// while it is still the latest (see `tab_menu.rs`).
    pub(crate) clip_generation: u64,
    /// `profiles.toml` exists but could not be parsed; the in-memory profiles are a stand-in.
    /// While set, nothing may save the profile store: that would overwrite the user's file.
    pub profiles_error: Option<ConfigError>,
    pub(crate) paths: Paths,
    /// Saved secrets, wherever `secret_storage` keeps them: the same store as `backend`,
    /// shared with the connection pool, the editor and the archive window. Every call may
    /// reach the vault, so none is made on the UI thread.
    pub(crate) secrets: Arc<dyn fbterm_secrets::SecretStore>,
    pub(crate) backend: Arc<SecretBackend>,
    /// The main password dialogs, moving secrets and the Settings section's state.
    pub(crate) vault: crate::saved_secrets::VaultUi,
    pub(crate) pool: Arc<SshPool>,
    /// Every tunnel that has run, with its state (see [`crate::tunnels`]).
    pub(crate) tunnels: Tunnels,
    /// `tunnel_max_retries`, shared with running tunnels so a change applies to them at once.
    pub(crate) tunnel_retries: Arc<AtomicU32>,
    /// The file panel of every window (see [`crate::file_panel`]).
    pub(crate) file_panels: crate::file_panel::FilePanels,
    /// The file panel's background work: opening SFTP sessions and reading folders.
    pub(crate) file_panel_work: crate::file_panel::Work,
    /// The tunnels panel of every window (see [`crate::tunnels_panel`]).
    pub(crate) tunnels_panels: TunnelsPanels,
    pub(crate) events: EventSink,
    pub(crate) receiver: EventReceiver,
    pub(crate) visibility: visibility::Changes,
    /// Windows entering and leaving native fullscreen (see [`crate::fullscreen`]).
    pub(crate) fullscreen_changes: crate::fullscreen::Changes,
    /// Terminal windows that cannot be seen (see [`crate::visibility`]).
    pub(crate) occluded: std::collections::HashSet<window::Id>,
    pub(crate) display: display_rate::Changes,
    /// The refresh rate of the display each terminal window is on, where known.
    pub(crate) display_rates: HashMap<window::Id, Option<u32>>,
    pub windows: BTreeMap<window::Id, WindowState>,
    /// Each pane's grid as its view last laid it out.
    pub(crate) grids: HashMap<PaneId, GridSize>,
    /// The area each terminal window lays its panes out in, as last drawn.
    pub(crate) areas: HashMap<window::Id, iced::Size>,
    /// Session resizes waiting for their quiet period: generation, grid and whether any of them
    /// changed the columns (a reflow), by pane.
    pub(crate) pending_resizes: HashMap<PaneId, (u64, GridSize, bool)>,
    /// Counts pane resizes, so only the last of a burst reaches the session.
    pub(crate) resize_generation: u64,
    /// The window that last had focus: where unscoped actions go.
    pub focused: Option<window::Id>,
    /// The terminal window that last had focus: where questions go, and where the `Tunnels`
    /// action opens the panel, while another of our windows (Settings, say) has it.
    pub(crate) last_terminal: Option<window::Id>,
    /// Open quick-launch palettes, by window.
    pub palettes: Palettes,
    /// The terminal's right-click menu, when open (one at a time).
    pub(crate) context_menu: Option<crate::context_menu::ContextMenu>,
    /// The tab being renamed, when one is (one at a time; see [`crate::tab_rename`]).
    pub(crate) renaming: Option<crate::tab_rename::Renaming>,
    /// The tab or tile being dragged, and in which window.
    pub(crate) carry: Option<(window::Id, crate::windows::Carry)>,
    /// The tab button a carried tab hovers: window, index and the hover's generation.
    pub(crate) hover: Option<(window::Id, usize, u64)>,
    /// Counts hovers, so only the latest one's timer switches tabs.
    pub(crate) hover_generation: u64,
    /// The tab that was active when a tab drag began: a drag that ends on the bar without a
    /// move shows it again, undoing any hover switch on the way.
    pub(crate) carry_from: Option<TabId>,
    /// The find-in-all-tabs box, when open (in one window at a time).
    pub find_box: Option<FindAll>,
    /// The profile editor tab, when open.
    pub editor: Option<(window::Id, EditorState)>,
    /// Numbers the editor's saves, so the result of one for a replaced editor is dropped.
    pub(crate) editor_seq: u64,
    /// The saved-secret write of an editor Save or Duplicate, while it runs (open editor or
    /// not): another Save, Duplicate, Import or storage change waits for it.
    pub(crate) editor_job: Option<crate::editor::SecretJob>,
    /// Quit waits for `editor_job` to end before the process exits.
    pub(crate) exit_waiting: bool,
    /// The Settings tab, when open.
    pub settings_win: Option<(window::Id, SettingsState)>,
    /// The Color schemes tab, when open, with the window hosting it.
    pub schemes_win: Option<(window::Id, SchemesState)>,
    /// The export and import window, when open.
    pub archive_win: Option<(window::Id, ArchiveState)>,
    /// Numbers the archive window's dialogs and background jobs, so a late answer for one it
    /// no longer waits for (even from a window since closed) is dropped.
    pub(crate) archive_seq: u64,
    /// Tests: run the archive window's background work at once instead of on the blocking
    /// pool (the app's tasks never run in tests).
    pub(crate) blocking_inline: bool,
    /// Connection dialogs waiting per window.
    pub prompts: PromptQueues,
    pub(crate) prompt_tx: tokio::sync::mpsc::UnboundedSender<PromptEvent>,
    pub(crate) prompt_rx: PromptReceiver,
    /// When each profile was last opened (persisted in `state.toml`).
    pub recency: Recency,
    /// Whether `state.toml` is written. Off for debug aids that open tabs (`FBTERM_OPEN_TABS`,
    /// `FBTERM_SCREENSHOT`, the perf runs): they would overwrite the user's real layout.
    pub(crate) state_saving_enabled: bool,
    /// The app is quitting: windows closing from now on are not the user dropping them, so
    /// the layout saved at quit must stay as it is.
    pub(crate) quitting: bool,
    /// macOS: `Cmd+Q` is taken from the app menu's Quit (while transfers run, so the key
    /// reaches the app's Quit, which asks first); see [`App::sync_quit_key`].
    pub(crate) quit_key_free: bool,
    /// Windows we asked to close. A window that closes without being asked is the OS tearing
    /// the app down (macOS Cmd+Q from the menu): that is a quit too.
    pub(crate) closing: std::collections::HashSet<window::Id>,
    /// Last known inner size of each terminal window.
    pub(crate) sizes: HashMap<window::Id, (f32, f32)>,
    /// Windows in full screen (terminal windows and the editor).
    pub fullscreen: std::collections::HashSet<window::Id>,
    /// Maximized windows, where the chrome is drawn (their edges do not resize, and the
    /// maximize control restores).
    pub maximized: std::collections::HashSet<window::Id>,
    /// Every open window, of any kind (their decorations switch with the chrome).
    pub(crate) open_windows: std::collections::HashSet<window::Id>,
    /// The look each terminal window's macOS blur view has now, for the windows that have one
    /// (opened with blur); re-tuned in place when it should change (`blur_style.rs`).
    pub(crate) blur_views: HashMap<window::Id, chrome::BlurLook>,
    /// The windows the system may not move now: the pointer is over a tab or a button of
    /// their unified bar ([`chrome::Chrome::system_may_drag`]).
    pub(crate) held_still: std::collections::HashSet<window::Id>,
    /// The chrome in use: [`chrome::CHROME`], or in tests a cell of the app's own.
    pub(crate) chrome: &'static chrome::ChromeCell,
    /// Whose window conventions this run follows and the chrome it started with (see
    /// [`chrome::chrome_for_setting`]).
    pub(crate) chrome_base: (chrome::Platform, Chrome),
    /// Whether move and resize requests are watched for a desktop refusing them (Linux).
    pub(crate) watch_moves: bool,
    pub(crate) move_watch: crate::move_watch::MoveWatch,
    /// The desktop refused a move or resize: the system title bar for the rest of the session
    /// (until `window_decorations` is set to `"fbterm"` again from the Settings tab).
    pub(crate) chrome_fell_back: bool,
    /// The fallback notice was shown (once per session).
    pub(crate) chrome_notice_shown: bool,
    /// Counts resizes, so only the last one of a burst saves.
    pub(crate) resize_count: u64,
    /// The text of `profiles.toml` / `settings.toml` as last loaded or written by us: a change
    /// event for exactly this text is our own write (or a touch), not an edit.
    pub(crate) profiles_seen: Option<String>,
    pub(crate) settings_seen: Option<String>,
    /// The banner line for a `settings.toml` that failed to load.
    pub(crate) settings_notice: Option<String>,
    /// Every color scheme: the built-ins and the files in `schemes/`.
    pub schemes: fbterm_config::schemes::SchemeSet,
    /// The scheme files that did not load, as banner lines.
    pub(crate) scheme_errors: Vec<String>,
    /// The banner lines about schemes now in `notices` (see `App::refresh_scheme_notices`).
    pub(crate) scheme_notices: Vec<String>,
    /// The banner lines about `font_features` entries now in `notices`
    /// (see `App::refresh_feature_notices`).
    pub(crate) feature_notices: Vec<String>,
    /// Terminals of tabs the user closed that a session task (or a history worker turn) still
    /// holds; the release is requested when `SessionEvent::Released` shows the last holder let go
    /// (`windows.rs`).
    pub(crate) pending_release: Vec<Vec<crate::memory::WeakTerminal>>,
    /// Whether one of our windows has focus at all (the app is in front).
    pub app_active: bool,
    pub style: TerminalStyle,
    pub theme: Theme,
    pub tokens: &'static theme::Tokens,
    pub(crate) screenshot: Option<PathBuf>,
    /// `FBTERM_SCREENSHOT_WINDOW=editor|settings|schemes|archive` (debug aid): capture
    /// that window instead.
    pub(crate) screenshot_window: ShotWindow,
    pub(crate) shooting: bool,
    /// `FBTERM_DEMO_TOOLTIP=new|profiles|tunnels|files|settings|close` (debug aid): that tab-bar
    /// button's tooltip always shows.
    pub(crate) demo_tip: Option<crate::tooltip::DemoTip>,
    /// `FBTERM_SCALE` (debug aid): extra UI scale on top of the OS's, e.g. 0.625 on a 2x
    /// screen for a fractional 1.25 physical scale. 1.0 otherwise.
    pub(crate) ui_scale: f32,
    /// The OS scale factor of each window, where known.
    pub(crate) os_scales: HashMap<window::Id, f32>,
    /// The window whose tab export is under way (its Save dialog open or its file being
    /// written).
    pub(crate) exporting: Option<window::Id>,
    /// The last export's outcome, shown in the window it ran in until dismissed.
    pub(crate) export_notice: Option<crate::export::ExportNotice>,
    /// The panes logging their output to a file right now: each with the file and the id of
    /// that pane's running log (the source for menus, the tab icon and the palette row; the
    /// id is what tells a running log's end from an older log's late report — see
    /// [`crate::output_log`]).
    pub(crate) output_logs: HashMap<PaneId, (PathBuf, u64)>,
    /// Panes whose log Save dialog is open: one at a time per pane, so a second row press
    /// can't queue a second file for it (see [`App::toggle_log`], and the same guard the
    /// export dialog keeps in `exporting`).
    pub(crate) log_dialogs: HashSet<PaneId>,
    /// The last logging outcome, shown in the window it ran in until dismissed.
    pub(crate) log_notice: Option<crate::export::ExportNotice>,
    /// `FBTERM_DEMO_LOG` (debug aid): the demo log has not reached its pane yet, so a
    /// screenshot waits (see [`App::first_window_ready`] and `vault.demo_pending`).
    pub(crate) demo_log_pending: bool,
    /// A newer release found by the update check (cleared when `check_updates` goes off).
    pub(crate) update_available: Option<crate::update::Available>,
    /// The last theme catalog loaded in this run (kept in memory only, never on disk).
    pub(crate) gallery_catalog: Option<fbterm_config::catalog::Catalog>,
    /// The generation of the latest catalog fetch; a result of any other is stale.
    pub(crate) gallery_generation: u64,
    /// A catalog fetch is under way (at most one per run at a time, whatever the window).
    pub(crate) gallery_loading: bool,
    /// How the theme gallery fetches its catalog and opens credit links (fakes in tests).
    pub(crate) gallery_io: crate::schemes_window::gallery::GalleryIo,
    /// How the app lists, scans for and loads fonts (fakes in tests).
    pub(crate) font_io: crate::theme_fonts::FontIo,
    /// The installed families as last read through `font_io` (sorted), on a user action only;
    /// never read per frame. See `crate::theme_fonts`.
    pub(crate) installed_fonts: Vec<String>,
    /// Each scheme's resolved font (its own, or with `use_theme_fonts` its installed
    /// suggestion; `None`: the global font), rebuilt when the schemes, the installed list or
    /// the settings change, so drawing a pane only looks it up.
    pub(crate) scheme_fonts: HashMap<String, Option<&'static str>>,
    /// A system font scan is under way on the blocking pool.
    pub(crate) fonts_scanning: bool,
    /// A scan was asked for while one ran (for example a catalog arrived): run one more when
    /// it finishes.
    pub(crate) fonts_rescan: bool,
    /// The running scan also looks for every monospace family the renderer does not know
    /// (the Settings font list was opened), not only missing suggestions.
    pub(crate) fonts_monospace: bool,
    /// The follow-up scan in `fonts_rescan` was asked for by the Settings font list.
    pub(crate) fonts_monospace_next: bool,
    /// Whether the Welcome tab may open at this launch: off in unit tests, and off once it
    /// opened (or was found not due) this run. See `crate::welcome`.
    pub(crate) ask_welcome: bool,
    /// `FBTERM_DEMO_UPDATE=<version>` (debug aid): the update check reports this version
    /// without any network access.
    pub(crate) demo_update: Option<String>,
}

impl App {
    /// Run `job` on the blocking pool and deliver its result as `done(result)`: at once
    /// when `blocking_inline` (tests, whose tasks never run). `fallback` stands in for the
    /// result if the job panics.
    pub(crate) fn run_blocking<T: Send + 'static>(
        &mut self,
        job: impl FnOnce() -> T + Send + 'static,
        fallback: fn(String) -> T,
        done: impl FnOnce(T) -> Message + Send + 'static,
    ) -> Task<Message> {
        if self.blocking_inline {
            let msg = done(job());
            return self.update(msg);
        }
        Task::perform(
            async move {
                tokio::task::spawn_blocking(job)
                    .await
                    .unwrap_or_else(|e| fallback(e.to_string()))
            },
            done,
        )
    }
}

pub(crate) fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Configuration directory: `FBTERM_CONFIG_DIR` (debug aid: keeps manual runs away from the
/// real config) or the platform default.
pub(crate) fn paths() -> Paths {
    match std::env::var_os("FBTERM_CONFIG_DIR") {
        Some(dir) if !dir.is_empty() => Paths {
            config_dir: dir.into(),
        },
        _ if crate::perf::opts().is_some() => {
            // Measurement runs never touch the real config.
            let dir = std::env::temp_dir().join(format!("fbterm-perf-{}", std::process::id()));
            let _ = std::fs::create_dir_all(&dir);
            Paths { config_dir: dir }
        }
        _ => Paths::from_env(),
    }
}

/// Load profiles without ever writing the file. A missing file is seeded with the discovered
/// shells; a malformed one is reported and replaced in memory by them.
/// Returns the store and whether the file failed to load.
pub(crate) fn load_profiles(
    paths: &Paths,
    notices: &mut Vec<String>,
) -> (ProfileStore, Option<ConfigError>) {
    let path = paths.profiles();
    let mut failed = None;
    let mut store = if path.exists() {
        match ProfileStore::load(&path) {
            Ok(store) => store,
            Err(e) => {
                notices.push(e.to_string());
                failed = Some(e);
                ProfileStore::default()
            }
        }
    } else {
        ProfileStore::default()
    };
    if !store
        .profiles
        .iter()
        .any(|p| matches!(p.kind, ProfileKind::Local(_)))
    {
        store.profiles.extend(discover_shells());
    }
    for e in store.validate() {
        notices.push(format!("{}: {e}", path.display()));
    }
    (store, failed)
}

/// Ask for `id`'s mode now and once the full-screen animation is over (the last resize can
/// arrive before the OS reports the window as full screen). Where the chrome is `drawn`, ask
/// whether it is maximized too.
fn query_mode(id: window::Id, drawn: bool) -> Task<Message> {
    let after_settling = || {
        Task::perform(
            async { tokio::time::sleep(Duration::from_millis(800)).await },
            |()| (),
        )
    };
    let now = window::mode(id).map(move |m| Message::WindowMode(id, m));
    let settled = after_settling()
        .then(move |()| window::mode(id))
        .map(move |m| Message::WindowMode(id, m));
    if !drawn {
        return Task::batch([now, settled]);
    }
    // Maximizing and restoring resize the window too. The window manager may report the
    // maximized state only after the resize (X11 updates it separately), so ask again later.
    let maximized = window::is_maximized(id).map(move |m| Message::WindowMaximized(id, m));
    let maximized_settled = after_settling()
        .then(move |()| window::is_maximized(id))
        .map(move |m| Message::WindowMaximized(id, m));
    Task::batch([now, settled, maximized, maximized_settled])
}

/// Record `id`'s fullscreen state in `set` and report whether it changed. [`query_mode`] asks
/// for the mode again after every resize, so the same state arrives several times in a row and
/// only a real change may act on it.
fn fullscreen_changed(set: &mut HashSet<window::Id>, id: window::Id, fullscreen: bool) -> bool {
    if fullscreen {
        set.insert(id)
    } else {
        set.remove(&id)
    }
}

/// The chrome cell the app switches: the one every window reads, or in tests one of its own,
/// so a test that switches cannot change the chrome other tests see.
fn app_chrome_cell() -> &'static chrome::ChromeCell {
    if cfg!(test) {
        Box::leak(Box::new(chrome::ChromeCell::new()))
    } else {
        &chrome::CHROME
    }
}

/// A debug-only environment variable (`FBTERM_SCREENSHOT`, `FBTERM_OPEN_TABS`, ...); release
/// builds ignore them.
pub(crate) fn debug_env(name: &str) -> Option<std::ffi::OsString> {
    if cfg!(debug_assertions) {
        std::env::var_os(name).filter(|v| !v.is_empty())
    } else {
        None
    }
}

impl App {
    pub fn boot() -> (Self, Task<Message>) {
        // FBTERM_SECRETS=memory (debug aid) keeps secrets in memory and never touches the keychain.
        let memory_secrets = std::env::var("FBTERM_SECRETS").as_deref() == Ok("memory")
            || crate::perf::opts().is_some();
        Self::build(paths(), memory_secrets)
    }

    pub(crate) fn build(paths: Paths, memory_secrets: bool) -> (Self, Task<Message>) {
        Self::build_with(paths, move |settings, paths| {
            if memory_secrets {
                SecretBackend::in_memory(settings.secret_storage)
            } else {
                SecretBackend::new(settings.secret_storage, paths)
            }
        })
    }

    /// [`Self::build`] with the secret backend `make` gives for the loaded settings. Nothing
    /// asks the secret storage here: with `"auto"` the first secret needed checks it.
    pub(crate) fn build_with(
        paths: Paths,
        make: impl FnOnce(&Settings, &Paths) -> SecretBackend,
    ) -> (Self, Task<Message>) {
        let mut notices = Vec::new();
        let mut settings_notice = None;
        // A settings warning (a value out of range, already clamped) is shown like an error,
        // but the clamped settings are used.
        let settings = match Settings::load_checked(&paths.settings()) {
            Ok((settings, warning)) => {
                if let Some(w) = warning {
                    notices.push(w.to_string());
                    settings_notice = Some(w.to_string());
                }
                settings
            }
            Err(e) => {
                notices.push(e.to_string());
                settings_notice = Some(e.to_string());
                Settings::default()
            }
        };
        // `FBTERM_TAB_BAR=left` (debug aid): start with tabs on the left, writing nothing.
        let mut settings = settings;
        if debug_env("FBTERM_TAB_BAR").is_some_and(|v| v == "left") {
            settings.tab_bar = Some(TabBar::Left);
        }
        let (profiles, profiles_error) = load_profiles(&paths, &mut notices);
        let saved = SavedState::load_or_default(&paths.state());
        // With a profiles.toml that failed to load every saved tab would look orphaned: restore
        // nothing, and (see `save_state`) leave state.toml alone until the file loads.
        let plan = if profiles_error.is_some() || crate::perf::opts().is_some() {
            Vec::new()
        } else {
            restore::plan(&saved, &profiles)
        };
        let (schemes, scheme_errors) = crate::schemes::load(&paths.schemes());
        let profiles_seen = std::fs::read_to_string(paths.profiles()).ok();
        let settings_seen = std::fs::read_to_string(paths.settings()).ok();

        let backend = Arc::new(make(&settings, &paths));
        let secrets: Arc<dyn SecretStore> = backend.clone();
        let known_hosts = directories::BaseDirs::new()
            .map(|d| d.home_dir().join(".ssh").join("known_hosts"))
            .unwrap_or_else(|| PathBuf::from("known_hosts"));
        let (prompt_tx, prompt_rx) = unbounded_channel();
        // Auto checks the system storage on the first secret needed (off the UI thread): a
        // move to the vault reaches the update loop with the prompt events.
        let switched_tx = prompt_tx.clone();
        backend.on_auto_switch(move || {
            let _ = switched_tx.send(PromptEvent::StorageAutoSwitched);
        });
        // Dials pass a prompter for their own window; this one asks over the focused window.
        let pool = Arc::new(SshPool::new(SshContext {
            known_hosts,
            secrets: secrets.clone(),
            prompter: Arc::new(UiPrompter::new(None, prompt_tx.clone())),
        }));

        let style = crate::settings_window::terminal_style(&settings);
        let (events, rx) = unbounded_channel();
        // A tab closed while a history worker turn held its terminal: the worker lets go last
        // and says so here, like a session task does.
        fbterm_term::history_worker::on_released(crate::memory::worker_release_notice(
            events.clone(),
        ));
        let tunnel_retries = Arc::new(AtomicU32::new(settings.tunnel_max_retries));
        let mut app = Self {
            tunnels: Tunnels::new(pool.clone()),
            file_panels: crate::file_panel::FilePanels::new(
                saved.file_panel_width,
                saved.file_panel_show_hidden.unwrap_or(true),
            ),
            file_panel_work: crate::file_panel::Work::new(pool.clone()),
            tunnels_panels: TunnelsPanels::new(saved.tunnels_panel_width),
            tunnel_retries,
            bindings: Bindings::current(&settings.keys.map),
            // Replaced by `retheme` below, once the scheme set and settings are in.
            theme: theme::chrome_theme(&theme::DARK),
            tokens: &theme::DARK,
            settings,
            profiles,
            notices,
            notices_dismissed: false,
            sidebar_scroll: HashMap::new(),
            sidebar_shown: HashMap::new(),
            strip_offset: HashMap::new(),
            strip_seen: HashMap::new(),
            sidebar_widths: HashMap::new(),
            sidebar_resizing: HashSet::new(),
            sidebar_quiet: HashSet::new(),
            collapsed: HashMap::new(),
            tab_group_seen: HashMap::new(),
            clip_generation: 0,
            profiles_error,
            paths,
            secrets,
            backend,
            vault: Default::default(),
            pool,
            events,
            receiver: EventReceiver::new(rx),
            visibility: visibility::Changes::new(),
            fullscreen_changes: crate::fullscreen::Changes::new(),
            occluded: Default::default(),
            display: display_rate::Changes::new(),
            display_rates: HashMap::new(),
            windows: BTreeMap::new(),
            grids: HashMap::new(),
            areas: HashMap::new(),
            pending_resizes: HashMap::new(),
            resize_generation: 0,
            focused: None,
            last_terminal: None,
            palettes: Palettes::new(),
            context_menu: None,
            renaming: None,
            carry: None,
            hover: None,
            hover_generation: 0,
            carry_from: None,
            find_box: None,
            editor: None,
            editor_seq: 0,
            editor_job: None,
            exit_waiting: false,
            settings_win: None,
            schemes_win: None,
            archive_win: None,
            archive_seq: 0,
            blocking_inline: false,
            prompts: PromptQueues::default(),
            prompt_tx,
            prompt_rx: PromptReceiver(Arc::new(Mutex::new(Some(prompt_rx)))),
            recency: Recency::from(saved.recency),
            state_saving_enabled: debug_env("FBTERM_OPEN_TABS").is_none()
                && debug_env("FBTERM_SPLITS").is_none()
                && debug_env("FBTERM_SCREENSHOT").is_none()
                && crate::perf::opts().is_none(),
            quitting: false,
            quit_key_free: false,
            closing: Default::default(),
            sizes: HashMap::new(),
            fullscreen: Default::default(),
            maximized: Default::default(),
            open_windows: Default::default(),
            blur_views: HashMap::new(),
            held_still: Default::default(),
            chrome: app_chrome_cell(),
            chrome_base: (chrome::setup().look, chrome::setup().chrome),
            watch_moves: chrome::Platform::current() == chrome::Platform::Linux,
            move_watch: crate::move_watch::MoveWatch::for_session(chrome::wayland_session()),
            chrome_fell_back: false,
            chrome_notice_shown: false,
            resize_count: 0,
            profiles_seen,
            settings_seen,
            settings_notice,
            schemes,
            scheme_errors,
            scheme_notices: Vec::new(),
            feature_notices: Vec::new(),
            pending_release: Vec::new(),
            app_active: true,
            style,
            screenshot: debug_env("FBTERM_SCREENSHOT").map(PathBuf::from),
            screenshot_window: ShotWindow::parse(
                debug_env("FBTERM_SCREENSHOT_WINDOW")
                    .as_deref()
                    .and_then(std::ffi::OsStr::to_str),
            ),
            shooting: false,
            demo_tip: debug_env("FBTERM_DEMO_TOOLTIP")
                .and_then(|v| crate::tooltip::DemoTip::parse(&v.to_string_lossy())),
            exporting: None,
            export_notice: None,
            output_logs: HashMap::new(),
            log_dialogs: HashSet::new(),
            log_notice: None,
            demo_log_pending: false,
            ui_scale: debug_env("FBTERM_SCALE")
                .and_then(|v| v.to_string_lossy().parse::<f32>().ok())
                .filter(|s| s.is_finite() && (0.25..=4.0).contains(s))
                .unwrap_or(1.0),
            os_scales: HashMap::new(),
            update_available: None,
            gallery_catalog: None,
            gallery_generation: 0,
            gallery_loading: false,
            gallery_io: crate::schemes_window::gallery::GalleryIo::default(),
            font_io: crate::theme_fonts::FontIo::default(),
            installed_fonts: Vec::new(),
            scheme_fonts: HashMap::new(),
            fonts_scanning: false,
            fonts_rescan: false,
            fonts_monospace: false,
            fonts_monospace_next: false,
            ask_welcome: !cfg!(test),
            demo_update: debug_env("FBTERM_DEMO_UPDATE").map(|v| v.to_string_lossy().into_owned()),
        };
        app.retheme();
        app.update_output_rate();
        if app.settings.use_theme_fonts {
            app.refresh_installed_fonts();
        } else {
            app.rebuild_scheme_fonts();
        }
        app.refresh_scheme_notices();
        app.refresh_feature_notices();
        app.warm_ligature_sets();
        // A report the last run left: said once (debug-aid runs that keep no state leave the
        // marker for a real run).
        if app.state_saving_enabled
            && let Some(line) = crate::crash::take_pending(&app.paths)
        {
            app.notices.push(line);
        }
        // Before any window opens: the Linux `window_decorations` setting picks the chrome.
        let _ = app.reapply_chrome();
        let mut task = match crate::perf::opts() {
            Some(o) => app.open_perf_tabs(o),
            None => app.restore_windows(&plan),
        };
        // The first-launch questions, once, before any debug aid.
        task = task.chain(app.open_welcome_if_due());
        task = task.chain(app.open_debug_tabs());
        task = task.chain(app.open_debug_splits());
        task = task.chain(app.open_debug_palette());
        task = task.chain(app.open_debug_editor());
        task = task.chain(app.open_debug_settings());
        task = task.chain(app.open_debug_schemes());
        task = task.chain(app.open_debug_tunnels());
        task = task.chain(app.open_debug_welcome());
        task = task.chain(app.open_debug_archive());
        task = task.chain(app.open_debug_prompt());
        task = task.chain(app.open_debug_find());
        task = task.chain(app.open_debug_rename());
        task = task.chain(app.open_debug_log());
        task = task.chain(app.open_debug_files());
        let demo_vault = app.open_debug_vault();
        (app, Task::batch([demo_vault, task]))
    }

    /// The first local profile, preferring the user's login shell.
    pub fn default_profile(&self) -> Option<ProfileId> {
        let shell = std::env::var_os("SHELL").map(PathBuf::from);
        let locals = || {
            self.profiles.profiles.iter().filter_map(|p| match &p.kind {
                ProfileKind::Local(l) => Some((p.id, &l.program)),
                ProfileKind::Ssh(_) => None,
            })
        };
        locals()
            .find(|(_, program)| shell.as_ref() == Some(*program))
            .or_else(|| locals().next())
            .map(|(id, _)| id)
    }

    /// Show `line` in every window's banner (once, while it is not already there), also
    /// when the banner was dismissed.
    pub(crate) fn show_notice(&mut self, line: String) {
        if !self.notices.contains(&line) {
            self.notices.push(line);
        }
        self.notices_dismissed = false;
    }

    /// Notices to show: config problems, and the move to the vault when Auto made it.
    pub fn visible_notices(&self) -> Vec<String> {
        if self.notices_dismissed {
            return Vec::new();
        }
        let mut out = self.notices.clone();
        if self.profiles_error.is_some() {
            out.push("Profiles are read-only until profiles.toml is fixed".into());
        }
        out
    }

    pub fn title(&self, id: window::Id) -> String {
        if self.archive_window() == Some(id) {
            return self.archive_title().into();
        }
        match self.windows.get(&id).and_then(WindowState::active_tab) {
            Some(tab) => format!("{} · fbterm", tab.shown_title()),
            None => "fbterm".into(),
        }
    }

    /// The color windows are cleared with: clear when the background is translucent (every
    /// window then paints its own background), the theme's background otherwise.
    pub fn style(&self, theme: &Theme) -> iced::theme::Style {
        let p = theme.palette();
        iced::theme::Style {
            background_color: if self.settings.background_opacity < 1.0 {
                iced::Color::TRANSPARENT
            } else {
                p.background
            },
            text_color: p.text,
        }
    }

    pub fn subscription(&self) -> Subscription<Message> {
        let mut subs = vec![
            Subscription::run_with(self.receiver.clone(), session_stream)
                .map(|(id, ev)| Message::Session(id, ev)),
            iced::event::listen_with(|event, _, id| match event {
                Event::Window(window::Event::Opened { .. }) => Some(Message::AnyWindowOpened(id)),
                Event::Window(window::Event::Focused) => Some(Message::WindowFocused(id)),
                Event::Window(window::Event::Unfocused) => Some(Message::WindowUnfocused(id)),
                Event::Window(window::Event::Rescaled(s)) => Some(Message::WindowScale(id, s)),
                // Window geometry goes to the run log, for reports of windows that jump or
                // vanish between screens (logical pixels; the scale is logged when it changes).
                Event::Window(window::Event::Moved(p)) => {
                    tracing::info!(window = ?id, x = p.x, y = p.y, "window moved");
                    None
                }
                // Files dropped from the OS on a window: uploaded with its file panel open, else
                // their paths are typed (`file_drop`).
                Event::Window(window::Event::FileDropped(path)) => Some(Message::FilePanel(
                    crate::file_panel::FilePanelMsg::Dropped(id, path),
                )),
                _ => None,
            }),
            window::close_events().map(Message::WindowClosed),
            window::close_requests().map(Message::CloseRequested),
            Subscription::run_with(self.prompt_rx.clone(), prompt_stream).map(Message::Prompt),
            Subscription::run_with(self.tunnels.receiver.clone(), tunnel_stream)
                .map(|(key, state)| Message::Tunnel(key, state)),
            Subscription::run_with(
                self.file_panel_work.receiver.clone(),
                crate::file_panel::panel_stream,
            )
            .map(|event| {
                Message::FilePanel(crate::file_panel::FilePanelMsg::Event(Delivered::new(
                    event,
                )))
            }),
            Subscription::run_with(
                self.file_panel_work.transfers.clone(),
                crate::file_panel::transfer_stream,
            )
            .map(|(id, event)| {
                Message::FilePanel(crate::file_panel::FilePanelMsg::Transfer(id, event))
            }),
            Subscription::run_with(self.visibility.clone(), visibility::stream)
                .map(|(id, visible)| Message::WindowVisible(id, visible)),
            // A window can go fullscreen without a resize, so the resizes' mode queries are
            // not enough (see `crate::fullscreen`).
            Subscription::run_with(self.fullscreen_changes.clone(), crate::fullscreen::stream)
                .map(Message::FullscreenMoved),
            Subscription::run_with(self.display.clone(), display_rate::stream)
                .map(|(id, hz)| Message::DisplayRate(id, hz)),
        ];
        if self.screenshot.is_some() && !self.shooting && self.first_window_ready() {
            // Give the renderer time to load fonts and present a few frames.
            subs.push(iced::time::every(Duration::from_millis(1500)).map(|_| Message::Shoot));
        }
        subs.push(window::resize_events().map(|(id, size)| Message::WindowResized(id, size)));
        if self.key_log_listening() {
            // Debug aid, only while a shortcut is recorded: log what the windows receive.
            subs.push(iced::event::listen_with(crate::key_log::listen));
        }
        if self.move_watch.watching() {
            // Only while a move or resize request is watched (at most `ANSWER_TIME`).
            subs.push(iced::event::listen_with(crate::move_watch::watch_event));
        }
        if self.update_check_scheduled() {
            // Checks at once, then sleeps a day between checks (no ticks in between).
            subs.push(
                Subscription::run_with(
                    crate::update::CheckKey {
                        demo: self.demo_update.clone(),
                    },
                    crate::update::check_stream,
                )
                .map(Message::UpdateChecked),
            );
        }
        subs.push(
            Subscription::run_with(
                ConfigDir(self.paths.config_dir.clone()),
                watch::config_stream,
            )
            .map(Message::ConfigChanged),
        );
        Subscription::batch(subs)
    }

    /// The pointer moved onto a widget of window `wid`'s bar that takes a press (`over`) or
    /// off it: let the system move the window or not (only when that changes).
    pub(crate) fn pointer_over_bar_widget(&mut self, wid: window::Id, over: bool) -> Task<Message> {
        let movable = self.chrome.get().system_may_drag(over);
        let changed = if movable {
            self.held_still.remove(&wid)
        } else {
            self.held_still.insert(wid)
        };
        if changed {
            chrome::set_system_drag(wid, movable)
        } else {
            Task::none()
        }
    }

    /// Whether the key log listens to every window's keyboard events now (`FBTERM_LOG_KEYS`
    /// and a shortcut being recorded).
    pub(crate) fn key_log_listening(&self) -> bool {
        crate::key_log::active(crate::key_log::enabled(), self.recording_window()).is_some()
    }

    /// The Settings tab while it records a shortcut.
    pub(crate) fn recording_window(&self) -> Option<window::Id> {
        self.settings_win
            .as_ref()
            .filter(|(_, state)| state.recording.is_some())
            .map(|(id, _)| *id)
    }

    /// A recording ends as soon as the Settings tab stops being active
    /// (tab select, close, new tab, drag): the keys go to a shell then, and must neither be
    /// logged as recording text nor be taken as the chord on return.
    fn sync_recording(&mut self) {
        let Some((wid, state)) = &mut self.settings_win else {
            return;
        };
        if state.recording.is_none() {
            return;
        }
        let shown = self
            .windows
            .get(wid)
            .and_then(WindowState::active_tab)
            .is_some_and(|t| t.page == Some(crate::tabs::Page::Settings));
        if !shown {
            state.cancel_recording();
        }
    }

    fn first_window_ready(&self) -> bool {
        match self.screenshot_window {
            ShotWindow::Editor if self.editor.is_none() => return false,
            ShotWindow::Settings if self.settings_win.is_none() => return false,
            ShotWindow::Schemes if self.schemes_win.is_none() => return false,
            ShotWindow::Archive if self.archive_win.is_none() => return false,
            _ => {}
        }
        // `FBTERM_DEMO_RENAME`: the field opens after about a second.
        if debug_env("FBTERM_DEMO_RENAME").is_some() && self.renaming.is_none() {
            return false;
        }
        // `FBTERM_DEMO_LOG`: the log icon shows once the aid has found its pane.
        if self.demo_log_pending {
            return false;
        }
        self.windows
            .values()
            .next()
            .and_then(WindowState::active_tab)
            .is_some_and(|t| t.state() != &TabState::NotConnected)
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        let task = self.dispatch(message);
        // Whatever changed (focus, tabs, connections, the panel itself), each open file panel
        // shows its focused pane's profile.
        self.sync_file_panels();
        self.sync_context_menu();
        self.sync_renaming();
        self.sync_palette_items();
        self.sync_quit_key();
        self.sync_update_state();
        self.sync_recording();
        crate::key_log::set_recording(self.recording_window());
        // Folding keeps each window's tab order grouped, before the sidebar reveals a row.
        self.regroup_all();
        let more: Vec<Task<Message>> = [
            self.reveal_active_tabs(),
            self.sync_panel_focus(),
            self.sync_tunnels_focus(),
            // The blur style, a scheme or the active tab changed: re-tune the blur views.
            self.sync_blur_views(),
        ]
        .into_iter()
        .flatten()
        .collect();
        if more.is_empty() {
            task
        } else {
            Task::batch(std::iter::once(task).chain(more))
        }
    }

    fn dispatch(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Session(id, event) => self.session_event(id, event),
            Message::Terminal(wid, pane, output) => self.terminal_output(wid, pane, output),
            Message::Tiles(wid, msg) => self.tiles_msg(wid, msg),
            Message::Drag(wid, msg) => self.drag_msg(wid, msg),
            Message::ResizeSettled(pane, generation) => self.resize_settled(pane, generation),
            Message::NewTab => self.action(None, Action::NewTab),
            Message::CloseTab(i) => match self.focused_window() {
                Some(wid) => self.close_tab_asking(wid, i),
                None => Task::none(),
            },
            Message::PerfCloseOthers(wid) => self.perf_close_others(wid),
            Message::SelectTab(i) => self.with_focused(|w| w.select(i)),
            Message::NextTab => self.with_focused(WindowState::next),
            Message::PrevTab => self.with_focused(WindowState::prev),
            Message::OpenProfile { profile, window } => self.open_tab(window, profile),
            Message::Connected(pane, delivered, requested) => {
                if let Some(handle) = delivered.take() {
                    self.connected(pane, handle, requested);
                }
                Task::none()
            }
            Message::ConnectFailed(pane, reason) => {
                self.connect_failed(pane, reason);
                Task::none()
            }
            Message::HostKeyChanged {
                pane,
                host,
                port,
                reason,
            } => {
                let task = self.host_key_changed(pane, host, port);
                self.connect_failed(pane, reason);
                task
            }
            Message::NewWindow => self.action(None, Action::NewWindow),
            Message::WindowOpened(id) => {
                self.focused.get_or_insert(id);
                if self.windows.contains_key(&id) {
                    let backdrop = Chrome::current().backdrop(
                        self.settings.background_opacity,
                        self.settings.background_blur,
                    );
                    // Not gated on `blur_here`: on Windows its probe may still run when the
                    // first window opens, and a build without backdrops refuses harmlessly.
                    let blur = if backdrop.blur {
                        self.add_system_backdrop(id)
                    } else {
                        Task::none()
                    };
                    Task::batch([
                        visibility::watch(id, &self.visibility),
                        display_rate::watch(id, &self.display),
                        blur,
                    ])
                } else {
                    Task::none()
                }
            }
            Message::AnyWindowOpened(id) => {
                self.open_windows.insert(id);
                // The chrome switched after this window was asked for: give it the current
                // decorations, as the switch gave every window already open.
                let decorations = match chrome::take_created(id) {
                    Some(made) if chrome::needs_toggle(made, self.chrome.get()) => {
                        window::toggle_decorations(id)
                    }
                    _ => Task::none(),
                };
                // Read its scale (changes arrive as `Rescaled` events) and round its corners
                // as the system does.
                Task::batch([
                    decorations,
                    window::scale_factor(id).map(move |s| Message::WindowScale(id, s)),
                    chrome::system_corners(id),
                    crate::fullscreen::watch(id, &self.fullscreen_changes),
                ])
            }
            Message::WindowVisible(id, visible) => {
                if visible {
                    // Take the redraw the active tab left pending while the window was unseen.
                    if self.occluded.remove(&id) {
                        return self.shown(id);
                    }
                } else if self.windows.contains_key(&id) {
                    self.occluded.insert(id);
                }
                Task::none()
            }
            Message::DisplayRate(id, hz) => {
                if self.windows.contains_key(&id) {
                    let hz = display_rate::merge(self.display_rates.get(&id).copied(), hz);
                    self.display_rates.insert(id, hz);
                    self.update_output_rate();
                }
                Task::none()
            }
            Message::WindowFocused(id) => {
                self.focused = Some(id);
                if self.windows.contains_key(&id) {
                    self.last_terminal = Some(id);
                }
                self.app_active = true;
                let detect = if self.windows.contains_key(&id) {
                    display_rate::detect(id, &self.display)
                } else {
                    Task::none()
                };
                Task::batch([self.shown(id), detect])
            }
            Message::WindowUnfocused(id) => {
                self.close_context_menu(id);
                // Recording a chord ends when the Settings tab loses focus: the keys go
                // elsewhere then.
                if let Some((sid, state)) = &mut self.settings_win
                    && *sid == id
                {
                    state.cancel_recording();
                }
                // Focus moving to another of our windows reports Focused for it right after.
                if self.focused == Some(id) {
                    self.app_active = false;
                }
                // Never leave a window the system cannot move behind.
                self.pointer_over_bar_widget(id, false)
            }
            Message::TabBar(wid, msg) => {
                self.focused = Some(wid);
                match msg {
                    TabBarMsg::Select(i) => self.with_window(wid, |w| w.select(i)),
                    TabBarMsg::Close(i) => self.close_tab_asking(wid, i),
                    TabBarMsg::Menu { index, at } => self.open_tab_menu(wid, index, at),
                    TabBarMsg::Rename(index) => {
                        match self.windows.get(&wid).and_then(|w| w.tabs.get(index)) {
                            Some(tab) => self.start_rename(wid, tab.id),
                            None => Task::none(),
                        }
                    }
                    TabBarMsg::Scrolled { offset, height } => {
                        self.sidebar_scrolled(wid, offset, height);
                        Task::none()
                    }
                    TabBarMsg::StripScroll(delta) => {
                        self.strip_scrolled_by(wid, delta);
                        Task::none()
                    }
                    TabBarMsg::StripStep(dir) => {
                        self.strip_stepped(wid, dir);
                        Task::none()
                    }
                    TabBarMsg::SidebarResize(width) => {
                        self.sidebar_resize(wid, width);
                        Task::none()
                    }
                    TabBarMsg::SidebarResizeEnd => self.sidebar_resize_end(wid),
                    TabBarMsg::ToggleGroup(section) => self.toggle_group(wid, section),
                    TabBarMsg::New => self.action(Some(wid), Action::NewTab),
                    TabBarMsg::Profiles => self.action(Some(wid), Action::EditProfiles),
                    TabBarMsg::Tunnels => self.action(Some(wid), Action::Tunnels),
                    TabBarMsg::Files => self.action(Some(wid), Action::FilePanel),
                    TabBarMsg::Settings => self.action(Some(wid), Action::Settings),
                }
            }
            // A drawn close control is the OS close button.
            Message::TitleBar(wid, BarAction::Close) => self.close_requested(wid),
            Message::TitleBar(wid, BarAction::PointerOverWidget(over)) => {
                self.pointer_over_bar_widget(wid, over)
            }
            Message::TitleBar(wid, action) => {
                Task::batch([chrome::perform(wid, action), self.watch_move(wid, action)])
            }
            Message::MoveSeen(wid, seen) => {
                self.move_watch.seen(wid, seen);
                Task::none()
            }
            Message::MoveCheck(token) => self.check_move(token),
            Message::WindowClosed(id) => {
                self.close_context_menu(id);
                self.os_scales.remove(&id);
                self.blur_views.remove(&id);
                self.sidebar_scroll.remove(&id);
                self.sidebar_shown.remove(&id);
                self.strip_offset.remove(&id);
                self.strip_seen.remove(&id);
                self.sidebar_widths.remove(&id);
                self.sidebar_resizing.remove(&id);
                self.sidebar_quiet.remove(&id);
                self.collapsed.remove(&id);
                // Closed by the OS button or Quit: same teardown as closing the tab.
                let pages: Vec<Page> = self
                    .windows
                    .get(&id)
                    .map(|w| w.tabs.iter().filter_map(|t| t.page).collect())
                    .unwrap_or_default();
                for page in pages {
                    // The window is going: nothing of what the page leaves behind needs a task.
                    let _ = self.page_closed(page);
                }
                // Dropping the state wipes typed passwords and an opened archive.
                if self.archive_window() == Some(id) {
                    self.archive_win = None;
                }
                self.vault_window_closed(id);
                // Quit and close rules: see `App::quit`. A close nobody asked for is the OS
                // ending the app; state.toml is current (saved on every change), so just
                // stop saving.
                if !self.closing.remove(&id) {
                    self.quitting = true;
                }
                // Closing the window ends its panes' logs: stop them under this lock, while
                // the terminals are alive, so the screen at close time reaches the file now
                // and not when a session task happens to release its terminal. The writers'
                // `Ended` messages still remove the panes from `output_logs`.
                self.stop_window_logs(id);
                // Dropping the window's tabs closes their sessions and abandons their dials;
                // its dialogs answer "no".
                let freed = self
                    .windows
                    .get(&id)
                    .map(|w| crate::memory::weak_terminals(w.tabs.iter().flat_map(|t| &t.panes)))
                    .unwrap_or_default();
                let gone: Vec<PaneId> = self
                    .windows
                    .get(&id)
                    .map(|w| w.tabs.iter().flat_map(|t| &t.panes).map(|p| p.id).collect())
                    .unwrap_or_default();
                self.forget_panes(&gone);
                let was_terminal = self.windows.remove(&id).is_some();
                if was_terminal {
                    self.sync_all_shell_tunnels();
                }
                visibility::unwatch(id);
                crate::fullscreen::unwatch(id);
                display_rate::unwatch(id);
                if self.display_rates.remove(&id).is_some() {
                    self.update_output_rate();
                }
                self.occluded.remove(&id);
                self.sizes.remove(&id);
                self.os_scales.remove(&id);
                self.fullscreen.remove(&id);
                self.maximized.remove(&id);
                self.open_windows.remove(&id);
                self.held_still.remove(&id);
                self.palettes.remove(&id);
                self.file_panels.open.remove(&id);
                self.file_panels.ui.remove(&id);
                self.tunnels_panels.forget(id);
                // A save dialog it had open answers nothing now.
                self.file_panels.saving.remove(&id);
                // Nor does its picker; its drops and undecided uploads are forgotten.
                self.file_panels.picking.remove(&id);
                self.file_panels.dropped.remove(&id);
                self.file_panels.batches.remove(&id);
                if self.carry.is_some_and(|(w, _)| w == id) {
                    self.carry = None;
                    self.hover = None;
                }
                if self.find_box.as_ref().is_some_and(|f| f.window == id) {
                    self.close_find_all();
                }
                self.prompts.remove_window(id);
                self.areas.remove(&id);
                if self.export_notice.as_ref().is_some_and(|n| n.window == id) {
                    self.export_notice = None;
                }
                if self.log_notice.as_ref().is_some_and(|n| n.window == id) {
                    self.log_notice = None;
                }
                // A dialog that never answers (its window went away) must not block exports;
                // a write already running finishes and reports nowhere.
                if self.exporting == Some(id) {
                    self.exporting = None;
                }
                // A log dialog of a pane in this window can answer nothing now either.
                self.log_dialogs.retain(|pane| !gone.contains(pane));
                if self.focused == Some(id) {
                    self.focused = self.windows.keys().next().copied();
                }
                // A window the user closed is dropped from the layout (no-op while quitting).
                if was_terminal {
                    self.save_state();
                }
                if self.windows.is_empty()
                    && self.editor.is_none()
                    && self.settings_win.is_none()
                    && self.archive_win.is_none()
                {
                    self.exit_when_idle()
                } else if self.quitting {
                    Task::none()
                } else {
                    self.release_closed(freed);
                    Task::none()
                }
            }
            Message::Shortcut(wid, action) => self.action(Some(wid), action),
            Message::DismissNotices => {
                self.notices_dismissed = true;
                Task::none()
            }
            Message::Palette(wid, msg) => self.palette(wid, msg),
            Message::ContextMenu(wid, msg) => self.context_menu_msg(wid, msg),
            Message::TabMenu(msg) => self.tab_menu_msg(msg),
            Message::Revive(wid, pane) => self.revive_pane(wid, pane),
            Message::Rename(msg) => self.rename_msg(msg),
            Message::Welcome(msg) => self.welcome_msg(msg),
            Message::Find(wid, msg) => self.find(wid, msg),
            Message::Found { pane, seq, outcome } => self.found(pane, seq, outcome),
            Message::FindRefresh(pane) => self.find_refresh(pane),
            Message::FindAll(wid, msg) => self.find_all(wid, msg),
            Message::FoundAll { seq, pane, outcome } => {
                self.found_all(seq, pane, outcome);
                Task::none()
            }
            Message::DebugFind { all, query } => self.debug_find(all, query),
            Message::DebugRename(text) => self.debug_rename(text),
            Message::DebugLog { path, left } => self.debug_log(path, left),
            Message::Editor(msg) => self.editor_msg(msg),
            Message::Export(msg) => self.export_msg(msg),
            Message::Log(msg) => {
                let changed_logging = matches!(
                    msg,
                    crate::output_log::LogMsg::Started { .. }
                        | crate::output_log::LogMsg::Ended { .. }
                );
                let task = self.log_msg(msg);
                if changed_logging {
                    // A log started or ended: the palette rows name what pressing does now.
                    self.refresh_palettes();
                }
                task
            }
            Message::Settings(msg) => self.settings_msg(msg),
            Message::Schemes(msg) => self.schemes_msg(msg),
            Message::FontsScanned(faces) => self.fonts_scanned(&faces),
            Message::Tunnels(msg) => self.tunnels_msg(msg),
            Message::Archive(msg) => self.archive_msg(msg),
            Message::Prompt(msg) => self.prompt_msg(msg),
            Message::Vault(msg) => self.vault_msg(msg),
            Message::EditorSecrets(seq, results) => self.editor_secrets_done(seq, results),
            Message::EditorDuplicated(seq, result) => self.editor_duplicated(seq, result),
            Message::ExitWaitOver => {
                tracing::warn!("quitting while saved secrets are still being written");
                self.finish_logs();
                iced::exit()
            }
            Message::WindowScale(id, s) => {
                tracing::info!(window = ?id, scale = s, "window scale");
                // Kept for every open window: the editor, Settings and Color schemes tabs
                // draw their hairlines from it too (`physical_scale`).
                let open = self.open_windows.contains(&id) || self.windows.contains_key(&id);
                if open && s.is_finite() && s > 0.0 {
                    self.os_scales.insert(id, s);
                }
                Task::none()
            }
            Message::WindowResized(id, size) => {
                tracing::info!(
                    window = ?id,
                    width = size.width,
                    height = size.height,
                    "window resized"
                );
                self.close_context_menu(id);
                let drawn = self.chrome.get().draws_controls();
                Task::batch([self.window_resized(id, size), query_mode(id, drawn)])
            }
            Message::FullscreenMoved(id) => query_mode(id, self.chrome.get().draws_controls()),
            Message::WindowMode(id, mode) => {
                let fullscreen = mode == window::Mode::Fullscreen;
                if fullscreen_changed(&mut self.fullscreen, id, fullscreen) {
                    // Entering native fullscreen hides the corner toolbar (AppKit draws it as a
                    // band in its own fullscreen strip), leaving shows it again.
                    chrome::set_corner_toolbar_shown(id, !fullscreen)
                } else {
                    // The mode is re-queried after every resize: a report of the state the
                    // window is already in changes nothing.
                    Task::none()
                }
            }
            Message::WindowMaximized(id, maximized) => {
                if maximized {
                    self.maximized.insert(id);
                } else {
                    self.maximized.remove(&id);
                }
                Task::none()
            }
            Message::SaveState(n) => {
                if n == self.resize_count {
                    self.save_state();
                }
                Task::none()
            }
            Message::ConfigChanged(changed) => {
                let mut tasks = Vec::new();
                if changed.schemes {
                    tasks.push(self.reload_schemes());
                }
                if changed.profiles {
                    self.profiles_file_changed();
                }
                if changed.settings {
                    tasks.push(self.settings_file_changed());
                }
                Task::batch(tasks)
            }
            Message::Tunnel(key, state) => self.tunnel_event(key, state),
            Message::FilePanel(msg) => self.file_panel_msg(msg),
            Message::UpdateChecked(result) => {
                self.update_checked(result);
                Task::none()
            }
            Message::CloseRequested(id) => self.close_requested(id),
            Message::Shoot => self.shoot(),
            Message::Shot(shot) => {
                if let Some(path) = &self.screenshot {
                    match crate::window::save_png(path, &shot) {
                        Ok(()) => println!("saved {}", path.display()),
                        Err(e) => eprintln!("screenshot failed: {e}"),
                    }
                }
                self.finish_logs();
                iced::exit()
            }
        }
    }

    fn connect_failed(&mut self, pane: PaneId, reason: String) {
        if let Some((_, t)) = self.pane_mut(pane) {
            t.connecting = None;
            let text = if reason.starts_with("could not connect") {
                format!("{reason}, press Enter to retry")
            } else {
                format!("could not connect: {reason}, press Enter to retry")
            };
            t.state = TabState::Disconnected(reason);
            write_notice(t, &text, false);
        }
    }

    /// Physical pixels per logical pixel in window `id` (the OS's scale times `ui_scale`).
    pub(crate) fn physical_scale(&self, id: window::Id) -> f32 {
        self.os_scales.get(&id).copied().unwrap_or(1.0) * self.ui_scale
    }

    /// [`Self::physical_scale`] without its fallback: `None` while a window has not reported an OS
    /// factor yet. A pane's cells must be measured with the factor it will really draw at - a
    /// provisional 1.0 bakes wrong cell sizes into what the program draws, which is why a pane that
    /// starts before this is known holds its output (see [`fbterm_term::Terminal::hold_until_sized`]).
    /// Window chrome needs a number and keeps using `physical_scale`.
    pub(crate) fn physical_scale_if_known(&self, id: window::Id) -> Option<f32> {
        self.os_scales.get(&id).copied().map(|s| s * self.ui_scale)
    }

    /// The focused terminal window; while another of our windows has focus, the terminal
    /// window focused last (or any, if that one is gone).
    pub(crate) fn focused_window(&self) -> Option<window::Id> {
        let terminal = |id: &window::Id| self.windows.contains_key(id);
        self.focused
            .filter(terminal)
            .or_else(|| self.last_terminal.filter(terminal))
            .or_else(|| self.windows.keys().next().copied())
    }

    /// Change tab selection in the focused window.
    pub(crate) fn with_focused(
        &mut self,
        f: impl FnOnce(&mut WindowState) -> bool,
    ) -> Task<Message> {
        match self.focused_window() {
            Some(wid) => self.with_window(wid, f),
            None => Task::none(),
        }
    }

    /// Change tab selection in `wid`; the newly shown tab gets [`App::shown`].
    pub(crate) fn with_window(
        &mut self,
        wid: window::Id,
        f: impl FnOnce(&mut WindowState) -> bool,
    ) -> Task<Message> {
        if self.windows.get_mut(&wid).is_some_and(f) {
            self.save_state();
            self.shown(wid)
        } else {
            Task::none()
        }
    }

    /// The pane `id`, wherever it is, with its window.
    pub(crate) fn pane_mut(&mut self, id: PaneId) -> Option<(window::Id, &mut Pane)> {
        self.windows.iter_mut().find_map(|(wid, w)| {
            let (t, p) = w.locate(id)?;
            Some((*wid, &mut w.tabs[t].panes[p]))
        })
    }

    fn shoot(&mut self) -> Task<Message> {
        if self.shooting || self.vault.demo_pending {
            return Task::none();
        }
        let target = match self.screenshot_window {
            ShotWindow::Editor => self.editor_window(),
            ShotWindow::Settings => self.settings_window(),
            ShotWindow::Schemes => self.page_tab(crate::tabs::Page::Schemes).map(|(w, _)| w),
            ShotWindow::Archive => self.archive_window(),
            ShotWindow::Terminal => self.windows.keys().next().copied(),
        };
        let Some(wid) = target else {
            return Task::none();
        };
        self.shooting = true;
        window::screenshot(wid).map(Message::Shot)
    }
}

#[cfg(test)]
mod query_mode_tests {
    use super::query_mode;
    use iced::window;

    #[test]
    fn drawn_chrome_asks_for_the_maximized_state_again_once_settled() {
        let id = window::Id::unique();
        // The mode now and once settled.
        assert_eq!(query_mode(id, false).units(), 2);
        // And the maximized state now and once settled: an X11 window manager can update it
        // after the resize, and the controls' glyph and the edges follow it.
        assert_eq!(query_mode(id, true).units(), 4);
    }
}

#[cfg(test)]
mod fullscreen_changed_tests {
    use super::fullscreen_changed;
    use iced::window;
    use std::collections::HashSet;

    /// The mode is re-queried after every resize, so the app acts on a window's fullscreen
    /// state only when it really changes: entering hides the corner toolbar once, leaving shows
    /// it once, and every window keeps its own state.
    #[test]
    fn entering_and_leaving_fullscreen_change_the_toolbar_once() {
        let id = window::Id::unique();
        let mut fullscreen = HashSet::new();
        assert!(
            fullscreen_changed(&mut fullscreen, id, true),
            "a window that has just gone fullscreen must hide its corner toolbar once"
        );
        for _ in 0..3 {
            assert!(
                !fullscreen_changed(&mut fullscreen, id, true),
                "a window already fullscreen must not hide its corner toolbar again"
            );
        }
        assert!(
            fullscreen_changed(&mut fullscreen, id, false),
            "a window that has just left fullscreen must show its corner toolbar once"
        );
        for _ in 0..3 {
            assert!(
                !fullscreen_changed(&mut fullscreen, id, false),
                "a window that is not fullscreen must not show its corner toolbar again"
            );
        }
        // A second window keeps its own state: its first report is a change, while the first
        // window's report of the state it is already in is not.
        let other = window::Id::unique();
        assert!(
            fullscreen_changed(&mut fullscreen, other, true),
            "another window going fullscreen has its own change to report"
        );
        assert!(
            !fullscreen_changed(&mut fullscreen, id, false),
            "a window that is not fullscreen must not show its corner toolbar again"
        );
        assert!(
            !fullscreen_changed(&mut fullscreen, other, true),
            "a window already fullscreen must not hide its corner toolbar again"
        );
    }
}
