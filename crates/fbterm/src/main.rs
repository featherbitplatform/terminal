//! featherbit terminal.
//!
//! Debug aids (environment variables):
//! - `FBTERM_CONFIG_DIR=<dir>`: read `profiles.toml` and `settings.toml` (and keep `state.toml`)
//!   in `<dir>` instead of the platform config directory.
//! - `FBTERM_SECRETS=memory`: keep secrets in memory only; the OS keychain is never touched.
//!
//! - `FBTERM_LOG_KEYS=1` (works in release builds, see `key_log.rs`): while the Settings tab
//!   records a shortcut, log every keyboard event the app receives to stderr.
//!
//! Measurement mode (works in release builds, see `perf.rs`): `--perf-tabs <N> | --perf-panes <N>
//! --perf-cmd <cmd> [--perf-exit-after <secs>] [--perf-close-after <secs>]`.
//!
//! Debug builds only (ignored in release builds):
//! - `FBTERM_OPEN_TABS=<name>,<name>`: also open these profiles (by name) in the first window.
//!   Runs with this set (or `FBTERM_SPLITS`, `FBTERM_SCREENSHOT`) never write `state.toml`.
//! - `FBTERM_SPLITS=<layout>`: replace the first window's first tab with split panes of these
//!   profiles (by name): `|` side by side, `/` stacked, binding left to right with equal
//!   halves, e.g. `A|B/C` (`A` beside `B`, both above `C`).
//! - `FBTERM_PALETTE_QUERY=<text>`: open the quick-launch palette in the first window, pre-filled.
//! - `FBTERM_SCREENSHOT=<path.png>`: once the first window has rendered for a moment, capture
//!   that window only (never the screen), write it as PNG and exit.
//! - `FBTERM_SCREENSHOT_WINDOW=editor|settings|schemes|archive`: capture the window showing the
//!   Profiles tab, the one showing the Settings tab, the one showing the Color schemes tab or
//!   the export and import window instead.
//! - `FBTERM_OPEN_EDITOR=<profile name>`: open the Profiles tab at startup, that profile
//!   selected.
//! - `FBTERM_OPEN_SETTINGS=1`: open the Settings tab at startup (`secrets`: scrolled to the
//!   Saved secrets section).
//! - `FBTERM_DEMO_VAULT=1`: with `FBTERM_SECRETS=memory`, make the in-memory backend's vault
//!   (in its temporary folder, main password `demo`) so Settings shows `Reset vault`.
//! - `FBTERM_OPEN_SCHEMES=1`: open the Color schemes tab in the first window at startup (any
//!   other value: the name of the scheme to select).
//!   With `FBTERM_DEMO_GALLERY=1` as well, it shows the theme gallery with a sample catalog,
//!   never fetched (with `FBTERM_CONFIG_DIR`, its installed themes are written there first);
//!   `FBTERM_DEMO_GALLERY=question` also asks about updating the edited sample theme.
//! - `FBTERM_OPEN_TUNNELS=1`: open the first window's tunnels panel at startup.
//! - `FBTERM_OPEN_ARCHIVE=export|import`: open the export and import window at startup in that
//!   mode. With `FBTERM_DEMO_ARCHIVE=1` as well, export starts with the jump hosts unchecked
//!   and key files on, and import shows a sample archive built in memory (its key folder in
//!   the temporary folder).
//! - `FBTERM_DEMO_PROMPT=hostkey|password|keyfile|changed|unlock|setpassword`: show a sample
//!   connection or main password dialog (`setpassword` only with `FBTERM_SECRETS=memory`) in the first
//!   window (nothing waits for the answer).
//! - `FBTERM_DEMO_TOOLTIP=new|profiles|tunnels|files|settings|close`: keep that tab-bar button's
//!   tooltip showing (for screenshots; `close` is the first tab's).
//! - `FBTERM_FIND=<text>`: open the find bar of the first window's active tab with this query
//!   (about a second after startup, once output has arrived).
//! - `FBTERM_FIND_ALL=<text>`: open the find-in-all-tabs box in the first window with this
//!   query (also after about a second).
//! - `FBTERM_DEMO_RENAME=<text>`: open the rename field on the first window's active tab with
//!   this text (also after about a second).
//! - `FBTERM_DEMO_LOG=<path>`: start logging a window's active tab's focused pane to this file
//!   (the first window with such a pane, lowest window id first; also after about a second,
//!   waiting for the pane; the Save dialog is answered by the aid itself, so none opens; a
//!   screenshot waits for the log icon).
//! - `FBTERM_DEMO_CHROME=windows|linux[:<button-layout>]`: draw that system's window controls
//!   (in GNOME's `button-layout` form for Linux, e.g. `linux:close,minimize,maximize:`) on
//!   any system, for screenshots.
//!
//! `fbterm --version` prints `fbterm <version>` and exits.
//!
//! Every run logs to `fbterm.log` in the config dir as well as stderr; panics and start-up
//! failures append a report to `crash.log` there (see `crash.rs`).
//!
//! Windows release builds are GUI programs (no console window opens next to the app when it
//! starts from the Start menu), so their `--version` line reaches a pipe or a file, e.g.
//! `fbterm --version | more`, but not a console window directly.

// Debug builds keep the console for their log output.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod actions;
mod app;
mod archive_build;
#[cfg(test)]
mod archive_build_tests;
mod archive_import;
#[cfg(test)]
mod archive_import_tests;
mod archive_window;
// The pure layer logic builds and is tested everywhere; only macOS uses it.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod blur_layers;
mod blur_style;
mod chrome;
mod config_files;
mod context_menu;
// The status line builds and is tested everywhere; only Windows logs it.
#[cfg_attr(not(windows), allow(dead_code))]
mod conpty;
#[cfg(test)]
mod conpty_tests;
mod crash;
mod debug;
mod dialogs;
mod display_rate;
mod editor;
mod export;
mod file_drop;
mod file_panel;
mod find;
mod fullscreen;
mod key_log;
mod keys;
mod layout;
mod memory;
mod move_watch;
mod net;
mod output_log;
mod pacing;
mod palette;
mod pane_actions;
mod perf;
mod prompt_view;
mod prompts;
mod reconnect;
mod redact;
mod restore;
#[cfg(test)]
mod restore_tests;
mod saved_secrets;
mod schemes;
#[cfg(test)]
mod schemes_tests;
mod schemes_window;
mod sessions;
mod settings_window;
mod shortcuts;
mod sidebar_resize;
mod tab_drag;
mod tab_groups;
mod tab_look;
mod tab_menu;
mod tab_rename;
mod tab_sidebar;
mod tab_strip;
mod tabs;
mod theme;
#[cfg(test)]
mod theme_app_tests;
mod theme_fonts;
#[cfg(test)]
mod theme_fonts_tests;
mod tiles;
mod tooltip;
mod tunnels;
mod tunnels_panel;
#[cfg(test)]
mod tunnels_tests;
mod ui;
mod update;
mod visibility;
mod watch;
mod welcome;
mod window;
mod windows;

use app::App;

const FONTS: [&[u8]; 5] = [
    include_bytes!("../assets/fonts/GeistMono-Regular.ttf"),
    include_bytes!("../assets/fonts/GeistMono-Bold.ttf"),
    include_bytes!("../assets/fonts/Geist-Regular.ttf"),
    include_bytes!("../assets/fonts/Geist-Medium.ttf"),
    include_bytes!("../assets/fonts/lucide-icons.ttf"),
];

/// `fbterm --version` (or `-V`): the line it prints, `None` for any other run.
fn version_line<I: IntoIterator<Item = String>>(args: I) -> Option<String> {
    args.into_iter()
        .any(|a| a == "--version" || a == "-V")
        .then(|| format!("fbterm {}", env!("CARGO_PKG_VERSION")))
}

/// Restricts where every `LoadLibrary` in this process looks for a DLL: the application's own folder
/// and System32 only. portable-pty sideloads `conpty.dll` by bare name (`win/psuedocon.rs`), and a
/// bare-name load also searches the current directory and PATH — so without this, a planted
/// `conpty.dll` in either could be loaded whenever the file is missing beside `fbterm.exe`. Called as
/// main's first statement, before anything here could load a DLL or start a thread. Its failure is
/// ignored: on the Windows versions fbterm runs on (10.0.17763 and newer, what portable-pty itself
/// requires) it cannot fail, and there is nothing to do yet if it ever did.
#[cfg(windows)]
fn harden_dll_search() {
    use windows_sys::Win32::System::LibraryLoader::{
        LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
    };
    // The two flags are spelled out instead of `LOAD_LIBRARY_SEARCH_DEFAULT_DIRS` (the same pair
    // plus `USER_DIRS`, what Microsoft recommends) on purpose: fbterm resolves every bare-name load
    // from its own folder and System32 only, and no in-process component is expected to have
    // registered a third folder with `AddDllDirectory`.
    // BOOL: zero is the only failure.
    unsafe {
        SetDefaultDllDirectories(
            LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
        );
    }
}

fn main() -> iced::Result {
    #[cfg(windows)]
    harden_dll_search();
    if let Some(line) = version_line(std::env::args().skip(1)) {
        println!("{line}");
        return Ok(());
    }
    crash::install_panic_hook();
    perf::init_from_env();
    // Stderr as always, and `fbterm.log` in the config dir (`crash.rs`).
    crash::init_logging(&app::paths());
    key_log::init_from_env();
    // Which ConPTY host local shells get: the bundled one installed beside fbterm.exe, or the system
    // one (`conpty.rs`). Logging is up by now (`crash::init_logging` above), and this is the run's
    // first line that says anything about what a local shell can do.
    #[cfg(windows)]
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        tracing::info!("{}", conpty::status_line(dir));
    }
    let mut daemon = iced::daemon(App::boot, App::update, window::view)
        .title(App::title)
        .theme(|app: &App, _| app.theme.clone())
        .style(App::style)
        .scale_factor(|app: &App, _| app.ui_scale)
        .subscription(App::subscription)
        .default_font(theme::UI_FONT);
    for font in FONTS {
        daemon = daemon.font(font);
    }
    // Before the first window opens: on Linux this reads the desktop's button layout.
    chrome::init();
    let result = daemon.run();
    if let Err(e) = &result {
        crash::start_failed(&e.to_string());
    }
    result
}
