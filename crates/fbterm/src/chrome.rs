//! Window chrome: how a window's top edge is drawn on each platform.
//!
//! macOS uses a unified title bar: the OS title strip is transparent and hidden, the content
//! runs under it, and the tab bar (or the editor's header) takes its place with the native
//! window buttons drawn over its leading end. Empty space in that bar moves the window and a
//! double click zooms it. While the pointer is over a tab or a button of the bar, the window
//! is not movable by the system ([`Chrome::system_may_drag`], [`set_system_drag`]), so dragging
//! a tab drags only the tab. From macOS 26 the system rounds a window's corners more when it
//! holds a toolbar, so every titled window gets an empty one ([`system_corners`]), which is
//! hidden while the window is in native fullscreen ([`set_corner_toolbar_shown`]).
//!
//! Windows and Linux draw their own: the window has no OS decorations, the tab bar (or the
//! editor's header) is the title bar and holds drawn minimize, maximize and close controls
//! ([`Chrome::Drawn`]). Windows puts them on the right; Linux follows the desktop's button
//! layout ([`controls_layout`]). Empty bar space moves the window, a double click maximizes
//! it, and an [`EDGE_BAND`] wide band along the window's edges resizes it ([`edges`]).
//!
//! [`Chrome::Native`] (the OS title bar) is Linux's other choice: the `window_decorations`
//! setting picks it, and so does a desktop that refuses fbterm's move and resize requests.
//! The chrome can change while fbterm runs ([`ChromeCell`]); open windows then switch their
//! OS decorations.

use fbterm_config::{MacosBlurStyle, WindowDecorations};
use iced::advanced::layout::{self, Layout};
use iced::advanced::mouse::{self, click};
use iced::advanced::widget::{Operation, Tree, Widget, tree};
use iced::advanced::{Clipboard, Shell, overlay, renderer};
use iced::window::Direction;
use iced::{Element, Event, Length, Point, Rectangle, Size, Vector, window};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};

/// Whether the macOS app menu's Quit keeps `Cmd+Q` with `running` transfers: only while none
/// runs. While some do, the key is taken from the menu so it reaches the app's own Quit, which
/// asks first; the menu would end the app at once (and works with every window minimised).
pub(crate) fn quit_key_wanted(running: usize) -> bool {
    running == 0
}

/// Whether a menu item with `action` is the app menu's Quit.
#[cfg(any(test, target_os = "macos"))]
pub(crate) fn is_quit_item(action: Option<&str>) -> bool {
    action == Some("terminate:")
}

/// Give the macOS app menu's Quit its `Cmd+Q` (`menu_has_it`) or take it away, so the key
/// goes through the app's own Quit. The item stays; choosing it with the mouse still ends the
/// app at once. Returns whether the item was found and set (the menu exists once the app has
/// launched). Elsewhere, and in tests, there is no menu: it only reports success.
#[cfg(all(target_os = "macos", not(test)))]
pub(crate) fn set_quit_key(menu_has_it: bool) -> bool {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSApplication;
    use objc2_foundation::NSString;
    // AppKit's menus belong to the main thread, where iced runs `update`.
    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    let Some(menu) = NSApplication::sharedApplication(mtm).mainMenu() else {
        return false;
    };
    let key = NSString::from_str(if menu_has_it { "q" } else { "" });
    let mut set = false;
    for top in menu.itemArray().iter() {
        let Some(submenu) = top.submenu() else {
            continue;
        };
        for item in submenu.itemArray().iter() {
            let action = item
                .action()
                .map(|sel| sel.name().to_string_lossy().into_owned());
            if is_quit_item(action.as_deref()) {
                // The modifier mask (Cmd) stays as the menu built it.
                item.setKeyEquivalent(&key);
                set = true;
            }
        }
    }
    set
}

#[cfg(any(not(target_os = "macos"), test))]
pub(crate) fn set_quit_key(_menu_has_it: bool) -> bool {
    true
}

/// Height of the macOS title bar area in logical pixels (measured on macOS 27: the window
/// buttons are 14 px tall, centered 16 px from the top).
pub const MACOS_TITLEBAR_HEIGHT: f32 = 32.0;

/// Where content may start after the macOS window buttons (the zoom button ends at 69 px).
pub const MACOS_TRAFFIC_LIGHTS_INSET: f32 = 78.0;

/// Height of the tab bar where the OS draws its own title bar.
const NATIVE_BAR_HEIGHT: f32 = 36.0;

/// Leading padding of the tab bar where nothing is drawn over it.
const NATIVE_LEADING_INSET: f32 = 8.0;

/// Height of the drawn title bar (Windows, Linux).
const DRAWN_BAR_HEIGHT: f32 = 36.0;

/// How wide the band along a window's side and bottom edges is that resizes it where the
/// chrome is drawn. It lies within the terminal's padding, and scrollbars along the right edge
/// keep clear of it ([`crate::ui::edge_scrollbar`]).
pub const EDGE_BAND: f32 = 4.0;

/// How tall the band along the top edge is: the gap above the tabs, so a press on a tab never
/// resizes the window.
pub const NORTH_BAND: f32 = 4.0;

/// Within the drawn controls only this outermost corner square still resizes the window.
const CONTROLS_CORNER: f32 = 2.0;

/// Width of a drawn control in the Windows style (the system's caption button width).
pub const WINDOWS_CONTROL_WIDTH: f32 = 46.0;
/// Diameter of a drawn control in the Linux style (round, as the desktops draw them).
pub const LINUX_CONTROL_SIZE: f32 = 24.0;
/// Space between Linux-style controls, and around the group.
pub const LINUX_CONTROL_GAP: f32 = 8.0;

/// How far a corner's resize area reaches along each edge from the corner, so a corner is
/// easier to hit than the band's own 4 by 4 px square.
const CORNER_REACH: f32 = 16.0;

/// The system whose window conventions apply: where the controls go and how they look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    MacOs,
    Windows,
    /// Linux and the other Unix desktops.
    Linux,
}

impl Platform {
    /// The system this build runs on.
    pub const fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else {
            Self::Linux
        }
    }
}

/// How a platform draws the top edge of a window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chrome {
    /// The tab bar is the title bar; the OS draws only its window buttons over it (macOS).
    Unified,
    /// The OS draws a title bar with its decorations above the content.
    Native,
    /// No OS decorations: the tab bar is the title bar and fbterm draws the window controls
    /// in it, and resizes the window from its edges (Windows, Linux).
    Drawn,
}

/// A drawn window control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    Minimize,
    /// Maximize, or restore a maximized window.
    Maximize,
    Close,
}

/// Which end of the bar the drawn controls sit at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

/// Where the drawn controls go and in which order (left to right).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlsLayout {
    pub side: Side,
    pub order: Vec<Control>,
}

impl ControlsLayout {
    /// Minimize, maximize, close on the right: Windows, and Linux when the desktop's layout
    /// cannot be read.
    fn standard() -> Self {
        Self {
            side: Side::Right,
            order: vec![Control::Minimize, Control::Maximize, Control::Close],
        }
    }
}

/// The controls of `platform`. On Linux `desktop` is the desktop's button layout in GNOME's
/// `button-layout` form (`"close,minimize,maximize:"`: names before the colon go left, after
/// it right; KDE's setting is turned into it by `kde_layout`); anything unreadable gives the
/// standard layout. Elsewhere `desktop` is ignored.
pub fn controls_layout(platform: Platform, desktop: Option<&str>) -> ControlsLayout {
    match platform {
        Platform::Linux => desktop
            .and_then(parse_button_layout)
            .unwrap_or_else(ControlsLayout::standard),
        Platform::Windows | Platform::MacOs => ControlsLayout::standard(),
    }
}

/// A GNOME `button-layout` value as [`ControlsLayout`]. The controls sit together at one end:
/// the side that names close (else the side naming more of them, the right on a tie), in the
/// order the value names them. Close is always there (at the outer end if the value leaves it
/// out), so a window can always be closed. `None` when the value names no control.
fn parse_button_layout(value: &str) -> Option<ControlsLayout> {
    let value = value.trim().trim_matches(|c| c == '\'' || c == '"').trim();
    let (left, right) = value.split_once(':')?;
    let names = |part: &str| -> Vec<Control> {
        part.split(',')
            .filter_map(|name| match name.trim() {
                "minimize" => Some(Control::Minimize),
                "maximize" => Some(Control::Maximize),
                "close" => Some(Control::Close),
                _ => None,
            })
            .collect()
    };
    let (left, right) = (names(left), names(right));
    if left.is_empty() && right.is_empty() {
        return None;
    }
    let side = if left.contains(&Control::Close) {
        Side::Left
    } else if right.contains(&Control::Close) || right.len() >= left.len() {
        Side::Right
    } else {
        Side::Left
    };
    let mut order: Vec<Control> = Vec::new();
    for c in left.into_iter().chain(right) {
        if !order.contains(&c) {
            order.push(c);
        }
    }
    if !order.contains(&Control::Close) {
        match side {
            Side::Left => order.insert(0, Control::Close),
            Side::Right => order.push(Control::Close),
        }
    }
    Some(ControlsLayout { side, order })
}

/// KDE's button setting (`ButtonsOnLeft` / `ButtonsOnRight` in the `[org.kde.kdecoration2]`
/// group of `kwinrc`, one letter per button: `I` minimize, `A` maximize, `X` close) in GNOME's
/// `button-layout` form. A key left out has KDE's default. `None` when the group sets neither.
#[cfg(any(test, target_os = "linux"))]
fn kde_layout(kwinrc: &str) -> Option<String> {
    let mut in_group = false;
    let (mut left, mut right) = (None, None);
    for line in kwinrc.lines().map(str::trim) {
        if line.starts_with('[') {
            in_group = line == "[org.kde.kdecoration2]";
        } else if in_group && let Some((key, value)) = line.split_once('=') {
            match key.trim() {
                "ButtonsOnLeft" => left = Some(value.trim().to_owned()),
                "ButtonsOnRight" => right = Some(value.trim().to_owned()),
                _ => {}
            }
        }
    }
    if left.is_none() && right.is_none() {
        return None;
    }
    let names = |letters: &str| -> String {
        letters
            .chars()
            .filter_map(|c| match c {
                'I' => Some("minimize"),
                'A' => Some("maximize"),
                'X' => Some("close"),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(",")
    };
    Some(format!(
        "{}:{}",
        names(left.as_deref().unwrap_or("MS")),
        names(right.as_deref().unwrap_or("HIAX"))
    ))
}

/// The desktop's button layout, read once before the first window opens: KDE's `kwinrc`
/// under KDE, else GNOME's `button-layout` through `gsettings` (a subprocess given at most
/// `PROBE_TIMEOUT`, killed after that). `None` when neither can be read.
#[cfg(target_os = "linux")]
fn desktop_layout() -> Option<String> {
    if is_kde() {
        let dir = std::env::var_os("XDG_CONFIG_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|h| std::path::Path::new(&h).join(".config"))
            })?;
        let rc = std::fs::read_to_string(dir.join("kwinrc")).ok()?;
        return kde_layout(&rc);
    }
    gsettings_button_layout()
}

#[cfg(target_os = "linux")]
fn gsettings_button_layout() -> Option<String> {
    let mut command = std::process::Command::new("gsettings");
    command.args(["get", "org.gnome.desktop.wm.preferences", "button-layout"]);
    probe_output(command, PROBE_TIMEOUT, "gsettings")
}

/// What this run draws, chosen once by [`init`] before the first window opens.
#[derive(Debug)]
pub struct Setup {
    /// The chrome the run starts with; [`Chrome::current`] is what it uses now.
    pub chrome: Chrome,
    /// Whose conventions the drawn controls follow (look and default placement).
    pub look: Platform,
    pub controls: ControlsLayout,
}

static SETUP: OnceLock<Setup> = OnceLock::new();

/// This run's chrome. Without [`init`] (tests) it is the platform's, with the standard
/// controls.
pub fn setup() -> &'static Setup {
    SETUP.get_or_init(|| {
        let platform = Platform::current();
        Setup {
            chrome: Chrome::for_platform(platform),
            look: platform,
            controls: controls_layout(platform, None),
        }
    })
}

/// Choose this run's chrome, before the first window opens (on Linux this reads the desktop's
/// button layout: see `desktop_layout`). The Linux `window_decorations` setting and the
/// fallback to [`Chrome::Native`] where the desktop refuses drawn chrome switch it later,
/// through [`CHROME`].
///
/// Debug aid: `FBTERM_DEMO_CHROME=windows|linux[:<button-layout>]` draws that system's
/// controls on any system (e.g. `linux:close,minimize,maximize:`), for screenshots.
pub fn init() {
    let platform = Platform::current();
    // Blur is the real system's, also with the debug aid.
    probe_blur(platform);
    let demo =
        crate::app::debug_env("FBTERM_DEMO_CHROME").and_then(|v| v.to_str().and_then(demo_chrome));
    let setup = match demo {
        Some((look, desktop)) => Setup {
            chrome: Chrome::Drawn,
            look,
            controls: controls_layout(look, desktop.as_deref()),
        },
        None => {
            let chrome = Chrome::for_platform(platform);
            #[cfg(target_os = "linux")]
            let desktop = (chrome == Chrome::Drawn).then(desktop_layout).flatten();
            #[cfg(not(target_os = "linux"))]
            let desktop: Option<String> = None;
            Setup {
                chrome,
                look: platform,
                controls: controls_layout(platform, desktop.as_deref()),
            }
        }
    };
    tracing::info!(chrome = ?setup.chrome, controls = ?setup.controls, "window chrome");
    let _ = SETUP.set(setup);
}

/// The chrome for the `window_decorations` setting where the run started with `initial`
/// (see [`init`]) on a system with `look`'s conventions. Only Linux has the choice: the
/// system's title bar for `System`, or for the rest of the session once the desktop refused
/// drawn chrome (`fell_back`). Elsewhere the setting is ignored.
pub fn chrome_for_setting(
    look: Platform,
    initial: Chrome,
    setting: WindowDecorations,
    fell_back: bool,
) -> Chrome {
    if look != Platform::Linux || initial != Chrome::Drawn {
        return initial;
    }
    if setting == WindowDecorations::System || fell_back {
        Chrome::Native
    } else {
        Chrome::Drawn
    }
}

/// What decides whether this system can blur behind a window (read once by [`init`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlurProbe {
    /// Windows' build number, if known.
    pub windows_build: Option<u32>,
    /// The session is a Wayland one (Linux).
    pub wayland: bool,
    /// The desktop is KDE (Linux).
    pub kde: bool,
}

/// The first Windows build with system backdrops (`DWMWA_SYSTEMBACKDROP_TYPE`): Windows 11
/// 22H2.
pub const WINDOWS_BACKDROP_BUILD: u32 = 22621;

/// Whether `platform` can blur what shows through a window, given `probe`. macOS always can;
/// Windows 11 from [`WINDOWS_BACKDROP_BUILD`] through its acrylic backdrop; Linux on Wayland
/// under KDE, whose compositor offers the KDE blur protocol (the one the windowing layer
/// speaks; X11 has none it uses).
pub fn blur_supported(platform: Platform, probe: &BlurProbe) -> bool {
    match platform {
        Platform::MacOs => true,
        Platform::Windows => probe
            .windows_build
            .is_some_and(|b| b >= WINDOWS_BACKDROP_BUILD),
        Platform::Linux => probe.wayland && probe.kde,
    }
}

/// Whether this system can blur, once known (see [`blur_here`]).
static BLUR: OnceLock<bool> = OnceLock::new();

/// Whether this system can blur what shows through a window ([`blur_supported`]). Until the
/// probe [`init`] starts has answered (Windows reads its build in the background) and in
/// tests, it is what the platform alone says: macOS yes, the others no.
pub fn blur_here() -> bool {
    BLUR.get()
        .copied()
        .unwrap_or_else(|| blur_supported(Platform::current(), &BlurProbe::default()))
}

/// Find out whether this system can blur: at once where that only takes reading the
/// environment, on a background thread on Windows (a registry query), so startup never waits.
fn probe_blur(platform: Platform) {
    if platform == Platform::Windows {
        let spawned = std::thread::Builder::new()
            .name("blur-probe".into())
            .spawn(move || {
                let _ = BLUR.set(blur_supported(platform, &BlurProbe::read()));
            });
        if spawned.is_err() {
            let _ = BLUR.set(false);
        }
    } else {
        let _ = BLUR.set(blur_supported(platform, &BlurProbe::read()));
    }
}

/// The build number in the output of `reg query "HKLM\SOFTWARE\Microsoft\Windows
/// NT\CurrentVersion" /v CurrentBuildNumber`: the line `CurrentBuildNumber    REG_SZ
/// 22631`, the same in every system language. Anything else (a missing value, another type,
/// a value that is not a whole number) gives `None`.
#[cfg(any(test, target_os = "windows"))]
pub fn windows_build(reg: &str) -> Option<u32> {
    reg.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let (name, kind, value) = (fields.next()?, fields.next()?, fields.next()?);
        let digits = !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit());
        (name == "CurrentBuildNumber" && kind == "REG_SZ" && digits && fields.next().is_none())
            .then(|| value.parse().ok())
            .flatten()
    })
}

/// Where `reg.exe` is, from the `SystemRoot` environment variable (`C:\Windows` when it is
/// unset or empty): by full path, so a `reg.exe` beside fbterm's own program never runs.
#[cfg(any(test, target_os = "windows"))]
pub fn reg_exe(system_root: Option<std::ffi::OsString>) -> std::ffi::OsString {
    let mut path = system_root
        .filter(|root| !root.is_empty())
        .unwrap_or_else(|| r"C:\Windows".into());
    if !path.to_string_lossy().ends_with('\\') {
        path.push(r"\");
    }
    path.push(r"System32\reg.exe");
    path
}

impl BlurProbe {
    /// This system's (on Windows a registry query, given at most `WINDOWS_PROBE_TIMEOUT`).
    fn read() -> Self {
        #[cfg(target_os = "linux")]
        {
            Self {
                windows_build: None,
                wayland: wayland_session(),
                kde: is_kde(),
            }
        }
        #[cfg(target_os = "windows")]
        {
            Self {
                windows_build: read_windows_build(),
                ..Self::default()
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            Self::default()
        }
    }
}

/// Whether this is a Wayland session (as the windowing picks it: a Wayland display is set).
/// Always false off Linux.
pub fn wayland_session() -> bool {
    #[cfg(target_os = "linux")]
    {
        let set = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
        set("WAYLAND_DISPLAY") || set("WAYLAND_SOCKET")
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Whether the desktop is KDE.
#[cfg(target_os = "linux")]
fn is_kde() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP")
        .is_ok_and(|d| d.split(':').any(|d| d.eq_ignore_ascii_case("kde")))
}

/// How long the desktop query at startup may take (it runs before the first window opens).
#[cfg(target_os = "linux")]
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(300);

/// How long the Windows build query may take (it runs in the background).
#[cfg(target_os = "windows")]
const WINDOWS_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// The output of `command`, or `None` if it fails or takes longer than `timeout` (then it is
/// killed).
#[cfg(any(target_os = "linux", target_os = "windows"))]
fn probe_output(
    mut command: std::process::Command,
    timeout: std::time::Duration,
    what: &str,
) -> Option<String> {
    use std::io::Read;
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                tracing::info!("{what} did not answer");
                return None;
            }
        }
    };
    let mut out = String::new();
    child.stdout.take()?.read_to_string(&mut out).ok()?;
    status.success().then_some(out)
}

/// Windows' build number, from the registry through `reg query` (no console window).
#[cfg(target_os = "windows")]
fn read_windows_build() -> Option<u32> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut command = std::process::Command::new(reg_exe(std::env::var_os("SystemRoot")));
    command
        .args([
            "query",
            r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion",
            "/v",
            "CurrentBuildNumber",
        ])
        .creation_flags(CREATE_NO_WINDOW);
    probe_output(command, WINDOWS_PROBE_TIMEOUT, "reg query")
        .as_deref()
        .and_then(windows_build)
}

/// `FBTERM_DEMO_CHROME`: the system to imitate and its button layout.
fn demo_chrome(value: &str) -> Option<(Platform, Option<String>)> {
    let (system, desktop) = match value.split_once(':') {
        Some((system, rest)) => (system, Some(rest.to_owned())),
        None => (value, None),
    };
    match system {
        "windows" => Some((Platform::Windows, None)),
        "linux" => Some((Platform::Linux, desktop)),
        _ => None,
    }
}

/// Where a point `point` (window coordinates) in a window of `size` resizes it from: the
/// [`EDGE_BAND`] wide band along each edge ([`NORTH_BAND`] along the top, above the tabs),
/// corners reaching `CORNER_REACH` along both edges. A maximized (or full-screen) window does
/// not resize from its edges. `controls`: where the drawn controls are (see
/// [`controls_rect`]); a press there is theirs, except in the outermost corner.
pub fn edge_hit(
    size: Size,
    point: Point,
    maximized: bool,
    controls: Option<Rectangle>,
) -> Option<Direction> {
    let (x, y, w, h) = (point.x, point.y, size.width, size.height);
    if maximized || x < 0.0 || y < 0.0 || x > w || y > h {
        return None;
    }
    if controls.is_some_and(|r| r.contains(point)) {
        let corner = y < CONTROLS_CORNER && (x < CONTROLS_CORNER || x >= w - CONTROLS_CORNER);
        if !corner {
            return None;
        }
    }
    let (north, south) = (y < NORTH_BAND, y >= h - EDGE_BAND);
    let (west, east) = (x < EDGE_BAND, x >= w - EDGE_BAND);
    if !(north || south || west || east) {
        return None;
    }
    let (top, bottom) = (y < CORNER_REACH, y >= h - CORNER_REACH);
    let (left, right) = (x < CORNER_REACH, x >= w - CORNER_REACH);
    Some(if top && left {
        Direction::NorthWest
    } else if top && right {
        Direction::NorthEast
    } else if bottom && left {
        Direction::SouthWest
    } else if bottom && right {
        Direction::SouthEast
    } else if north {
        Direction::North
    } else if south {
        Direction::South
    } else if west {
        Direction::West
    } else {
        Direction::East
    })
}

/// Where the drawn controls of `layout` in `look`'s style sit in a window of `size`: at the
/// top, at the layout's end, as tall as the bar.
pub fn controls_rect(size: Size, layout: &ControlsLayout, look: Platform) -> Rectangle {
    let width = controls_width(look, layout.order.len());
    let x = match layout.side {
        Side::Left => 0.0,
        Side::Right => size.width - width,
    };
    Rectangle::new(Point::new(x, 0.0), Size::new(width, DRAWN_BAR_HEIGHT))
}

/// Width of `count` drawn controls in `look`'s style, with their spacing.
pub fn controls_width(look: Platform, count: usize) -> f32 {
    let n = count as f32;
    match look {
        Platform::Windows => n * WINDOWS_CONTROL_WIDTH,
        Platform::Linux | Platform::MacOs => n * LINUX_CONTROL_SIZE + (n + 1.0) * LINUX_CONTROL_GAP,
    }
}

/// The pointer over an edge that resizes toward `direction`.
fn resize_cursor(direction: Direction) -> mouse::Interaction {
    match direction {
        Direction::North | Direction::South => mouse::Interaction::ResizingVertically,
        Direction::East | Direction::West => mouse::Interaction::ResizingHorizontally,
        Direction::NorthEast | Direction::SouthWest => mouse::Interaction::ResizingDiagonallyUp,
        Direction::NorthWest | Direction::SouthEast => mouse::Interaction::ResizingDiagonallyDown,
    }
}

/// What the title bar asks of its window: a press in its empty part, a drawn control, or a
/// press on a drawn window's edge.
#[derive(Debug, Clone, Copy)]
pub enum BarAction {
    /// Move the window with the pointer.
    Drag,
    /// Zoom (maximize) the window, or restore it.
    ToggleMaximize,
    Minimize,
    /// Close the window as its OS close button would (the app may ask first).
    Close,
    /// Resize the window from that edge or corner with the pointer.
    ResizeFrom(Direction),
    /// The pointer is now over a widget of the bar that takes a press (a tab, a button), or
    /// no longer is. Only the unified bar reports it (see [`Chrome::system_may_drag`]).
    PointerOverWidget(bool),
}

impl PartialEq for BarAction {
    fn eq(&self, other: &Self) -> bool {
        use std::mem::discriminant;
        match (self, other) {
            // `Direction` has no `PartialEq`; it has no fields either.
            (Self::ResizeFrom(a), Self::ResizeFrom(b)) => discriminant(a) == discriminant(b),
            (Self::PointerOverWidget(a), Self::PointerOverWidget(b)) => a == b,
            _ => discriminant(self) == discriminant(other),
        }
    }
}

impl Eq for BarAction {}

impl Chrome {
    /// The strategy in use now (see [`init`] and [`CHROME`]).
    pub fn current() -> Self {
        CHROME.get()
    }

    /// The default strategy of `platform`.
    pub const fn for_platform(platform: Platform) -> Self {
        match platform {
            Platform::MacOs => Self::Unified,
            Platform::Windows | Platform::Linux => Self::Drawn,
        }
    }

    /// Height of the bar at the top of a window (the tab bar, the editor's header).
    pub fn bar_height(self) -> f32 {
        match self {
            Self::Unified => MACOS_TITLEBAR_HEIGHT,
            Self::Native => NATIVE_BAR_HEIGHT,
            Self::Drawn => DRAWN_BAR_HEIGHT,
        }
    }

    /// Space before the first tab: clear of the window buttons where they sit in the bar. In
    /// full screen the OS hides them, so the tabs start at the edge. Drawn controls are laid
    /// out beside the tabs, not over them.
    pub fn leading_inset(self, fullscreen: bool) -> f32 {
        match self {
            Self::Unified if !fullscreen => MACOS_TRAFFIC_LIGHTS_INSET,
            Self::Unified | Self::Native | Self::Drawn => NATIVE_LEADING_INSET,
        }
    }

    /// Whether this window has a bar of its own above the content (the editor's header): only
    /// where the OS title bar is gone.
    pub fn draws_title_bar(self) -> bool {
        matches!(self, Self::Unified | Self::Drawn)
    }

    /// Whether fbterm draws the window controls (and resizes from the edges) itself.
    pub fn draws_controls(self) -> bool {
        self == Self::Drawn
    }

    /// Whether the system itself may move the window from a press in its bar, with the pointer
    /// over a widget that takes the press (`over_widget`: a tab, a button) or not. Not over a
    /// widget of the unified bar: the tab strip lies in AppKit's title-bar drag region (the
    /// content runs under the transparent title strip and the content view never declines
    /// `mouseDownCanMoveWindow`), so the Window Server would move the window from a press on a
    /// tab while the app drags the tab. The pointer moves onto a widget before it presses
    /// there, so the window is made not movable then ([`set_system_drag`]) and movable again
    /// when the pointer leaves it. Empty bar space keeps the system's own move.
    pub fn system_may_drag(self, over_widget: bool) -> bool {
        self != Self::Unified || !over_widget
    }

    /// What a unified bar reports when the pointer's place changes: `Some(over)` when `over`
    /// (over a widget that takes a press) differs from what it last reported (`reported`,
    /// `None` before the first report). Other bars report nothing.
    pub fn pointer_report(self, reported: Option<bool>, over: bool) -> Option<bool> {
        (self == Self::Unified && reported != Some(over)).then_some(over)
    }

    /// What a left press in the bar means. `captured` is whether a widget in the bar (a tab, a
    /// button) took it; only presses on empty space act on the window. `modal` is whether the
    /// palette or a dialog covers the window: then the bar does nothing.
    pub fn bar_press(self, captured: bool, modal: bool, kind: click::Kind) -> Option<BarAction> {
        if captured || modal || self == Self::Native {
            return None;
        }
        match kind {
            click::Kind::Single => Some(BarAction::Drag),
            click::Kind::Double => Some(BarAction::ToggleMaximize),
            click::Kind::Triple => None,
        }
    }

    /// `base` with this platform's title-bar treatment applied.
    pub fn window_settings(self, base: window::Settings) -> window::Settings {
        // Linux desktops match a window to its desktop entry (`fbterm.desktop`, installed by
        // the packages) by this id: the Wayland app id and the X11 window class.
        #[cfg(target_os = "linux")]
        let base = window::Settings {
            platform_specific: window::settings::PlatformSpecific {
                application_id: LINUX_APP_ID.to_owned(),
                ..base.platform_specific
            },
            ..base
        };
        #[cfg(target_os = "macos")]
        if self == Self::Unified {
            return window::Settings {
                platform_specific: window::settings::PlatformSpecific {
                    title_hidden: true,
                    titlebar_transparent: true,
                    fullsize_content_view: true,
                },
                ..base
            };
        }
        if self == Self::Drawn {
            #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
            let mut settings = window::Settings {
                decorations: false,
                ..base
            };
            // Windows 11 keeps the shadow and rounded corners of an undecorated window only
            // when asked.
            #[cfg(target_os = "windows")]
            {
                settings.platform_specific.undecorated_shadow = true;
                settings.platform_specific.corner_preference =
                    window::settings::platform::CornerPreference::Round;
            }
            return settings;
        }
        base
    }
}

/// The Linux application id: the basename of the packages' desktop entry `fbterm.desktop`.
#[cfg(target_os = "linux")]
const LINUX_APP_ID: &str = "fbterm";

/// The chrome in use, which can switch between [`Chrome::Drawn`] and [`Chrome::Native`]
/// while fbterm runs (Linux: the `window_decorations` setting, or a desktop that refuses
/// drawn chrome). Until first switched it is the [`Setup`]'s.
#[derive(Debug)]
pub struct ChromeCell(AtomicU8);

/// The chrome every window uses now.
pub static CHROME: ChromeCell = ChromeCell::new();

impl ChromeCell {
    const UNSET: u8 = 0;

    /// A cell that follows [`setup`] until switched.
    pub const fn new() -> Self {
        Self(AtomicU8::new(Self::UNSET))
    }

    /// A cell that starts at `chrome` (tests, and the app's own cell in tests).
    #[cfg(test)]
    pub fn starting(chrome: Chrome) -> Self {
        Self(AtomicU8::new(Self::code(chrome)))
    }

    fn code(chrome: Chrome) -> u8 {
        match chrome {
            Chrome::Unified => 1,
            Chrome::Native => 2,
            Chrome::Drawn => 3,
        }
    }

    pub fn get(&self) -> Chrome {
        match self.0.load(Ordering::Relaxed) {
            1 => Chrome::Unified,
            2 => Chrome::Native,
            3 => Chrome::Drawn,
            _ => setup().chrome,
        }
    }

    /// Use `to` from now on, if this is a switch between drawn and system chrome (the
    /// unified bar never switches). Returns whether it changed.
    fn switch(&self, to: Chrome) -> bool {
        let from = self.get();
        let switchable = |c: Chrome| matches!(c, Chrome::Drawn | Chrome::Native);
        if from == to || !switchable(from) || !switchable(to) {
            return false;
        }
        self.0.store(Self::code(to), Ordering::Relaxed);
        true
    }
}

impl Default for ChromeCell {
    fn default() -> Self {
        Self::new()
    }
}

/// Switch `cell` to `to` (drawn or system chrome). The `open` windows were made for the old
/// one, so each has its OS decorations toggled; new windows get `to`'s through
/// [`Chrome::window_settings`]. `None` when nothing changes. The caller forgets what it
/// tracks only for drawn chrome (which windows are maximized).
pub fn use_chrome<T: Send + 'static>(
    cell: &ChromeCell,
    to: Chrome,
    open: impl IntoIterator<Item = window::Id>,
) -> Option<iced::Task<T>> {
    cell.switch(to).then(|| {
        tracing::info!(chrome = ?to, "window chrome switched");
        iced::Task::batch(open.into_iter().map(window::toggle_decorations))
    })
}

/// Give up drawn chrome for this run: the desktop's title bar on every open window and every
/// new one (see [`use_chrome`]).
pub fn fall_back_to_system<T: Send + 'static>(
    cell: &ChromeCell,
    open: impl IntoIterator<Item = window::Id>,
) -> Option<iced::Task<T>> {
    use_chrome(cell, Chrome::Native, open)
}

/// The chrome each window was opened with, until the app sees it open (see
/// [`take_created`]).
static CREATED: std::sync::Mutex<Vec<(window::Id, Chrome)>> = std::sync::Mutex::new(Vec::new());

/// Note that window `id` was opened with `chrome`'s window settings.
pub fn record_created(id: window::Id, chrome: Chrome) {
    if let Ok(mut created) = CREATED.lock() {
        created.push((id, chrome));
    }
}

/// The chrome window `id` was opened with, once (`None` if not recorded or already taken).
pub fn take_created(id: window::Id) -> Option<Chrome> {
    let mut created = CREATED.lock().ok()?;
    let i = created.iter().position(|(w, _)| *w == id)?;
    Some(created.swap_remove(i).1)
}

/// Open a window from `base` with the chrome in use now, noting which (a switch can come
/// before the window has opened; the app then fixes its decorations).
pub fn open_window(base: window::Settings) -> (window::Id, iced::Task<window::Id>) {
    open_window_as(Chrome::current(), base)
}

/// [`open_window`] with `chrome`, the chrome in use the caller already read.
pub fn open_window_as(
    chrome: Chrome,
    base: window::Settings,
) -> (window::Id, iced::Task<window::Id>) {
    let (id, open) = window::open(chrome.window_settings(base));
    record_created(id, chrome);
    (id, open)
}

/// Whether a window opened with `made` needs its decorations toggled to suit `now`.
pub fn needs_toggle(made: Chrome, now: Chrome) -> bool {
    let switchable = |c: Chrome| matches!(c, Chrome::Drawn | Chrome::Native);
    made != now && switchable(made) && switchable(now)
}

/// How a terminal window is created for a background opacity and blur setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backdrop {
    /// The window can show what is behind it. Fixed when the window opens.
    pub transparent: bool,
    /// What shows through is blurred. Fixed when the window opens.
    pub blur: bool,
}

impl Chrome {
    /// The backdrop of a terminal window opened now. On macOS windows are always created
    /// transparent and paint an opaque background at full opacity, so a changed opacity applies
    /// to open windows at once; elsewhere only a window opened while the opacity is below 1 is
    /// transparent. Blur only matters, and is only asked for, below full opacity.
    pub fn backdrop(self, opacity: f32, blur: bool) -> Backdrop {
        let translucent = opacity < 1.0;
        Backdrop {
            transparent: translucent || self == Self::Unified,
            blur: blur && translucent,
        }
    }

    /// Whether a window with `backdrop` asks the window library for its blur. Never on macOS:
    /// the library blurs there through a private window-server call that keeps the window's
    /// pre-26 shape, which shrinks the corners of every blurred window on macOS 26 and later.
    /// macOS windows get [`system_backdrop`] instead, the system's own blur view.
    pub fn window_blur(self, backdrop: Backdrop) -> bool {
        backdrop.blur && self != Self::Unified
    }
}

/// A material of the macOS blur view (`NSVisualEffectMaterial`), by its AppKit value. Kept as
/// the raw value so the pure code below builds and tests on every system, and so the debug
/// override can also name the older materials AppKit still accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlurMaterial(pub isize);

impl BlurMaterial {
    pub const TITLEBAR: Self = Self(3);
    pub const SELECTION: Self = Self(4);
    pub const MENU: Self = Self(5);
    pub const POPOVER: Self = Self(6);
    pub const SIDEBAR: Self = Self(7);
    pub const HEADER_VIEW: Self = Self(10);
    pub const SHEET: Self = Self(11);
    pub const WINDOW_BACKGROUND: Self = Self(12);
    pub const HUD_WINDOW: Self = Self(13);
    pub const FULL_SCREEN_UI: Self = Self(15);
    pub const TOOL_TIP: Self = Self(17);
    pub const CONTENT_BACKGROUND: Self = Self(18);
    pub const UNDER_WINDOW_BACKGROUND: Self = Self(21);
    pub const UNDER_PAGE_BACKGROUND: Self = Self(22);

    /// The names `FBTERM_DEMO_BLUR` takes: every current public material, then the older
    /// ones AppKit has deprecated but still draws (handy to compare, never a default).
    pub const NAMED: &[(&'static str, Self)] = &[
        ("titlebar", Self::TITLEBAR),
        ("selection", Self::SELECTION),
        ("menu", Self::MENU),
        ("popover", Self::POPOVER),
        ("sidebar", Self::SIDEBAR),
        ("header-view", Self::HEADER_VIEW),
        ("sheet", Self::SHEET),
        ("window-background", Self::WINDOW_BACKGROUND),
        ("hud-window", Self::HUD_WINDOW),
        ("full-screen-ui", Self::FULL_SCREEN_UI),
        ("tool-tip", Self::TOOL_TIP),
        ("content-background", Self::CONTENT_BACKGROUND),
        ("under-window-background", Self::UNDER_WINDOW_BACKGROUND),
        ("under-page-background", Self::UNDER_PAGE_BACKGROUND),
        ("appearance-based", Self(0)),
        ("light", Self(1)),
        ("dark", Self(2)),
        ("medium-light", Self(8)),
        ("ultra-dark", Self(9)),
    ];
}

/// The appearance a blur view draws its material in: the window's own (which follows the
/// system's light or dark mode), or one fixed to a scheme's variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlurAppearance {
    Inherited,
    Dark,
    Light,
}

/// The tunable parameters of a window's macOS blur view. Blending (behind the window) and
/// state (always active) never change.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BlurLook {
    pub material: BlurMaterial,
    pub appearance: BlurAppearance,
    /// The view's alpha: below 1 lets some of the unblurred background through.
    pub alpha: f32,
    /// Hide the material's own fill, tone and tint layers, keeping only the blurred backdrop
    /// (`blur_layers`), so the terminal background at its opacity is the only tint.
    pub clear: bool,
}

impl BlurLook {
    /// The blur view fbterm 0.8.3 shipped, unchanged: the `"native"` style.
    pub const NATIVE: Self = Self {
        material: BlurMaterial::UNDER_WINDOW_BACKGROUND,
        appearance: BlurAppearance::Inherited,
        alpha: 1.0,
        clear: false,
    };

    /// The material of the `"classic"` style, drawn without its fill (`clear`). The earlier
    /// blur (the window server's own) was a plain blur: no fill and no added saturation. Of
    /// the materials measured (`dev/blur/README.md`), titlebar's backdrop alone blurs without
    /// a saturation filter, so with its fill hidden it is the closest public match.
    pub const CLASSIC_MATERIAL: BlurMaterial = BlurMaterial::TITLEBAR;

    /// The material classic falls back to when the blur view's layers do not have the
    /// expected shape and its fill cannot be hidden: the one with the lightest fill measured
    /// (HUD: 40% dark, 48% light, and a tone layer that barely changes anything).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub const CLASSIC_FALLBACK: BlurMaterial = BlurMaterial::HUD_WINDOW;
}

/// `FBTERM_DEMO_BLUR=<material>[:<alpha>]` (debug builds): replaces the classic style's
/// material and alpha, to compare candidates on a real desktop without rebuilding.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DemoBlur {
    pub material: BlurMaterial,
    pub alpha: Option<f32>,
    /// Keep the material's fill (`+fill`), to compare with the system's own look.
    pub fill: bool,
}

/// Read an `FBTERM_DEMO_BLUR` value: a name from [`BlurMaterial::NAMED`], optionally `+fill`,
/// optionally `:` and an alpha above 0 and at most 1. Anything else is no override.
pub fn parse_demo_blur(value: &str) -> Option<DemoBlur> {
    let (name, alpha) = match value.split_once(':') {
        Some((name, alpha)) => {
            let a: f32 = alpha.parse().ok()?;
            (a.is_finite() && a > 0.0 && a <= 1.0).then_some(())?;
            (name, Some(a))
        }
        None => (value, None),
    };
    let (name, fill) = match name.strip_suffix("+fill") {
        Some(name) => (name, true),
        None => (name, false),
    };
    let material = BlurMaterial::NAMED
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, m)| *m)?;
    Some(DemoBlur {
        material,
        alpha,
        fill,
    })
}

/// The `FBTERM_DEMO_BLUR` override, read once (always `None` in release builds).
pub fn demo_blur() -> Option<DemoBlur> {
    static DEMO: OnceLock<Option<DemoBlur>> = OnceLock::new();
    *DEMO.get_or_init(|| {
        crate::app::debug_env("FBTERM_DEMO_BLUR").and_then(|v| v.to_str().and_then(parse_demo_blur))
    })
}

/// The blur view's parameters for `style` in a window showing a dark scheme (`dark`) or a
/// light one. Native is the system's look whatever the scheme; classic is the blur alone,
/// the material's fill hidden, in the scheme's own appearance (which only matters for the
/// fallback material), with `demo` replacing its material and alpha (and, with `+fill`,
/// keeping the fill).
pub fn blur_look(style: &MacosBlurStyle, dark: bool, demo: Option<DemoBlur>) -> BlurLook {
    match style {
        MacosBlurStyle::Classic => BlurLook {
            material: demo.map_or(BlurLook::CLASSIC_MATERIAL, |d| d.material),
            appearance: if dark {
                BlurAppearance::Dark
            } else {
                BlurAppearance::Light
            },
            alpha: demo.and_then(|d| d.alpha).unwrap_or(1.0),
            clear: !demo.is_some_and(|d| d.fill),
        },
        MacosBlurStyle::Native | MacosBlurStyle::Invalid(_) => BlurLook::NATIVE,
    }
}

/// What blurs what shows through terminal window `id`, beyond what its window settings ask
/// for (`blur` there covers the KDE blur protocol on Linux, see [`Chrome::window_blur`]): on
/// Windows, the acrylic system backdrop; on macOS, the system's blur view behind the content,
/// clipped to the window's own corners, drawn with `look`. Nothing elsewhere.
pub fn system_backdrop<T: Send + 'static>(id: window::Id, look: BlurLook) -> iced::Task<T> {
    #[cfg(target_os = "windows")]
    {
        let _ = look;
        window::run(id, set_acrylic_backdrop).discard()
    }
    #[cfg(target_os = "macos")]
    {
        window::run(id, move |w| add_blur_view(w, look)).discard()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = (id, look);
        iced::Task::none()
    }
}

/// Give window `id`'s blur view (added by [`system_backdrop`]) the parameters of `look`, in
/// place (or a new view of the right kind when `look.clear` changes). Nothing when the
/// window has no blur view, and nothing off macOS.
pub fn retune_blur<T: Send + 'static>(id: window::Id, look: BlurLook) -> iced::Task<T> {
    #[cfg(target_os = "macos")]
    {
        window::run(id, move |w| retune_blur_view(w, look)).discard()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (id, look);
        iced::Task::none()
    }
}

/// The identifier fbterm's blur view carries, so it can be found again among the frame
/// view's subviews (AppKit puts views of its own there too).
#[cfg(target_os = "macos")]
const BLUR_VIEW_ID: &str = "fbterm.blur";

/// The window's frame view: the superview of its content view.
#[cfg(target_os = "macos")]
fn frame_view(
    ns_window: &objc2_app_kit::NSWindow,
) -> Option<(
    objc2::rc::Retained<objc2_app_kit::NSView>,
    objc2::rc::Retained<objc2_app_kit::NSView>,
)> {
    let content = ns_window.contentView()?;
    // SAFETY: called on the main thread (every caller holds an `ns_window`, which is only
    // `Some` there) with the window's live content view; the frame view that holds it is
    // AppKit's and lives as long as the window.
    let frame = unsafe { content.superview() }?;
    Some((frame, content))
}

/// Put the system's blur view (`NSVisualEffectView`, blending behind the window) under
/// `window`'s content view, filling the window and following its size. It sits inside the
/// window's frame view, so the window's corner mask clips it: the blur keeps the window's
/// current shape. The content view still draws the terminal at its opacity on top of it.
/// A `clear` look gets the classic view, which keeps its fill hidden; any other look gets
/// the plain system view, set up exactly as 0.8.3 did (plus the identifier that finds it).
#[cfg(target_os = "macos")]
fn add_blur_view(window: &dyn window::Window, look: BlurLook) {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{
        NSAutoresizingMaskOptions, NSUserInterfaceItemIdentification, NSVisualEffectBlendingMode,
        NSVisualEffectState, NSVisualEffectView, NSWindowOrderingMode,
    };
    use objc2_foundation::NSString;

    let Some(ns_window) = ns_window(window) else {
        return;
    };
    // `ns_window` is only `Some` on the main thread.
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let Some((frame_view, content)) = frame_view(&ns_window) else {
        return;
    };
    if find_blur_view(window).is_some() {
        return;
    }
    let classic = look
        .clear
        .then(|| crate::blur_layers::mac::ClearBlurView::create(mtm, frame_view.bounds()));
    let blur: objc2::rc::Retained<NSVisualEffectView> = match &classic {
        Some(view) => objc2::rc::Retained::into_super(view.clone()),
        None => NSVisualEffectView::initWithFrame(mtm.alloc(), frame_view.bounds()),
    };
    blur.setIdentifier(Some(&NSString::from_str(BLUR_VIEW_ID)));
    blur.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
    blur.setState(NSVisualEffectState::Active);
    // A fresh view already has the inherited appearance and alpha 1: native sets only its
    // material, as 0.8.3 did.
    tune_blur_view(&blur, look, false);
    blur.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    frame_view.addSubview_positioned_relativeTo(&blur, NSWindowOrderingMode::Below, Some(&content));
    if let Some(classic) = &classic {
        // Build its layers now, so the first check sees the material's tree.
        blur.layoutSubtreeIfNeeded();
        blur.displayIfNeeded();
        classic.retry();
    }
    if take_dump_request() {
        dump_materials(mtm, &frame_view, &blur);
    }
}

/// Give `window`'s blur view `look`: in place while the kind of view fits (classic for a
/// `clear` look, plain otherwise), else a new view of the right kind in its place.
#[cfg(target_os = "macos")]
fn retune_blur_view(window: &dyn window::Window, look: BlurLook) {
    use crate::blur_layers::mac::ClearBlurView;
    let Some(view) = find_blur_view(window) else {
        return;
    };
    match (view.downcast::<ClearBlurView>(), look.clear) {
        // Classic stays classic: new look, then hide its fill afresh (or fall back once).
        (Ok(classic), true) => {
            tune_blur_view(&classic, look, true);
            classic.retry();
        }
        // Native stays native: in place.
        (Err(plain), false) => tune_blur_view(&plain, look, true),
        // The kind changes: remove this view and add one of the other kind.
        (Ok(classic), false) => {
            classic.removeFromSuperview();
            add_blur_view(window, look);
        }
        (Err(plain), true) => {
            plain.removeFromSuperview();
            add_blur_view(window, look);
        }
    }
}

/// fbterm's blur view in `window`, if it has one.
#[cfg(target_os = "macos")]
fn find_blur_view(
    window: &dyn window::Window,
) -> Option<objc2::rc::Retained<objc2_app_kit::NSVisualEffectView>> {
    use objc2_app_kit::{NSUserInterfaceItemIdentification, NSVisualEffectView};

    let ns_window = ns_window(window)?;
    let (frame_view, _) = frame_view(&ns_window)?;
    frame_view.subviews().iter().find_map(|view| {
        let ours = view
            .identifier()
            .is_some_and(|id| id.to_string() == BLUR_VIEW_ID);
        if ours {
            view.downcast::<NSVisualEffectView>().ok()
        } else {
            None
        }
    })
}

/// Set the material of `look` on `view`, and its appearance and alpha where they differ
/// from a fresh view's or `always` (a re-tune, which may be undoing an earlier look). Main
/// thread only.
#[cfg(target_os = "macos")]
fn tune_blur_view(view: &objc2_app_kit::NSVisualEffectView, look: BlurLook, always: bool) {
    use objc2_app_kit::{
        NSAppearance, NSAppearanceCustomization, NSAppearanceNameAqua, NSAppearanceNameDarkAqua,
        NSVisualEffectMaterial,
    };

    view.setMaterial(NSVisualEffectMaterial(look.material.0));
    if always || look.appearance != BlurAppearance::Inherited {
        // SAFETY: the appearance names are AppKit's own constants, read on the main thread.
        let appearance = unsafe {
            match look.appearance {
                BlurAppearance::Inherited => None,
                BlurAppearance::Dark => NSAppearance::appearanceNamed(NSAppearanceNameDarkAqua),
                BlurAppearance::Light => NSAppearance::appearanceNamed(NSAppearanceNameAqua),
            }
        };
        view.setAppearance(appearance.as_deref());
    }
    if always || look.alpha != 1.0 {
        view.setAlphaValue(f64::from(look.alpha));
    }
}

/// `FBTERM_DEMO_BLUR_DUMP=1` (debug builds): true the first time it is asked, so the first
/// blur view dumps its layer trees once.
#[cfg(target_os = "macos")]
fn take_dump_request() -> bool {
    static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    crate::app::debug_env("FBTERM_DEMO_BLUR_DUMP").is_some_and(|v| v == "1")
        && !DONE.swap(true, Ordering::Relaxed)
}

/// Log the layer tree an unmodified system blur view builds for every material in both
/// appearances (the measurement behind `dev/blur/README.md`), on a temporary plain view laid
/// under `used` and removed afterwards, so nothing of fbterm's hides a layer; then log
/// `used`'s own tree as it stands. Main thread only.
#[cfg(target_os = "macos")]
fn dump_materials(
    mtm: objc2::MainThreadMarker,
    frame_view: &objc2_app_kit::NSView,
    used: &objc2_app_kit::NSVisualEffectView,
) {
    use crate::blur_layers::mac;
    use objc2_app_kit::{
        NSVisualEffectBlendingMode, NSVisualEffectState, NSVisualEffectView, NSWindowOrderingMode,
    };
    let settle = |view: &NSVisualEffectView| {
        view.layoutSubtreeIfNeeded();
        view.displayIfNeeded();
        mac::flush();
    };
    let tree = |view: &NSVisualEffectView| {
        let mut out = String::new();
        match mac::root_layer(view) {
            Some(root) => mac::dump(&root, 0, &mut out),
            None => out.push_str("(no layer)\n"),
        }
        out
    };
    let probe = NSVisualEffectView::initWithFrame(mtm.alloc(), frame_view.bounds());
    probe.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
    probe.setState(NSVisualEffectState::Active);
    frame_view.addSubview_positioned_relativeTo(&probe, NSWindowOrderingMode::Below, Some(used));
    for (name, material) in BlurMaterial::NAMED {
        for appearance in [BlurAppearance::Dark, BlurAppearance::Light] {
            tune_blur_view(
                &probe,
                BlurLook {
                    material: *material,
                    appearance,
                    alpha: 1.0,
                    clear: false,
                },
                true,
            );
            settle(&probe);
            tracing::info!("blur layer dump: {name} {appearance:?}\n{}", tree(&probe));
        }
    }
    probe.removeFromSuperview();
    settle(used);
    tracing::info!("blur layer dump: as used\n{}", tree(used));
}

/// Ask DWM for the acrylic backdrop behind `window` (Windows 11 22H2 and later; older builds
/// refuse the attribute, which only logs).
#[cfg(target_os = "windows")]
fn set_acrylic_backdrop(window: &dyn window::Window) {
    use raw_window_handle::RawWindowHandle;
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::Graphics::Dwm::{
        DWMSBT_TRANSIENTWINDOW, DWMWA_SYSTEMBACKDROP_TYPE, DwmSetWindowAttribute,
    };
    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return;
    };
    let hwnd = win32.hwnd.get() as HWND;
    let backdrop = DWMSBT_TRANSIENTWINDOW;
    // SAFETY: `hwnd` is the handle of a live window: iced runs this callback on the thread
    // that owns the window, while it exists. The value pointer is to a local i32 that outlives
    // the call, and its size is passed with it; DWM only reads it.
    let result = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE as u32,
            (&raw const backdrop).cast(),
            std::mem::size_of_val(&backdrop) as u32,
        )
    };
    if result != 0 {
        tracing::info!(result, "the system refused the blurred backdrop");
    }
}

/// Round the corners of window `id` as the system rounds its own windows. From macOS 26 the
/// system gives a window with a toolbar a larger corner radius than a window with only a title
/// bar, so a titled window gets an empty toolbar in the expanded style, the one style that
/// leaves the window buttons where [`MACOS_TITLEBAR_HEIGHT`] and
/// [`MACOS_TRAFFIC_LIGHTS_INSET`] expect them; the transparent title strip shows nothing of
/// it and clicks under it still reach the content. Nothing on older macOS or elsewhere.
pub fn system_corners<T: Send + 'static>(id: window::Id) -> iced::Task<T> {
    #[cfg(target_os = "macos")]
    {
        window::run(id, attach_corner_toolbar).discard()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = id;
        iced::Task::none()
    }
}

/// The first macOS whose window corner radius depends on a toolbar.
#[cfg(target_os = "macos")]
const MACOS_TOOLBAR_CORNERS: isize = 26;

/// Give `window` the empty toolbar of [`system_corners`], once, when the system is new enough
/// and the window is titled (a drawn-chrome window has no title bar to round).
#[cfg(target_os = "macos")]
fn attach_corner_toolbar(window: &dyn window::Window) {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSToolbar, NSWindowStyleMask, NSWindowToolbarStyle};
    use objc2_foundation::{NSProcessInfo, ns_string};

    if NSProcessInfo::processInfo()
        .operatingSystemVersion()
        .majorVersion
        < MACOS_TOOLBAR_CORNERS
    {
        return;
    }
    let Some(ns_window) = ns_window(window) else {
        return;
    };
    if !ns_window.styleMask().contains(NSWindowStyleMask::Titled) || ns_window.toolbar().is_some() {
        return;
    }
    // `ns_window` is only `Some` on the main thread.
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let toolbar = NSToolbar::initWithIdentifier(mtm.alloc(), ns_string!(CORNER_TOOLBAR_ID));
    ns_window.setToolbar(Some(&toolbar));
    ns_window.setToolbarStyle(NSWindowToolbarStyle::Expanded);
}

/// The identifier the toolbar of [`system_corners`] carries, so [`set_corner_toolbar_shown`]
/// changes that one and leaves another window's toolbar alone.
#[cfg(target_os = "macos")]
const CORNER_TOOLBAR_ID: &str = "fbterm.corners";

/// Show (`shown`) or hide window `id`'s toolbar of [`system_corners`]. macOS 26 and later round
/// a window's corners more when it holds a toolbar, which is why every titled window has that
/// empty one; in native fullscreen AppKit moves the title bar and the window's toolbars into a
/// strip of its own at the top of the screen, and an ordinary toolbar stays visible in it, so
/// the corner toolbar would lie across the window's top as a grey band for the whole time it is
/// fullscreen. The corners do not matter there, so it goes while the window is fullscreen and
/// comes back when it leaves
/// (see `docs/superpowers/specs/2026-11-28-fullscreen-toolbar-band-design.md`). Nothing
/// elsewhere.
pub fn set_corner_toolbar_shown<T: Send + 'static>(id: window::Id, shown: bool) -> iced::Task<T> {
    #[cfg(target_os = "macos")]
    {
        window::run(id, move |w| set_corner_toolbar(w, shown)).discard()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (id, shown);
        iced::Task::none()
    }
}

/// Show (`shown`) or hide `window`'s toolbar when it is the one [`system_corners`] gave it; a
/// window with another toolbar, or none, is left alone.
#[cfg(target_os = "macos")]
fn set_corner_toolbar(window: &dyn window::Window, shown: bool) {
    use objc2_foundation::ns_string;

    let Some(ns_window) = ns_window(window) else {
        return;
    };
    let Some(toolbar) = ns_window.toolbar() else {
        return;
    };
    let ours = toolbar
        .identifier()
        .isEqualToString(ns_string!(CORNER_TOOLBAR_ID));
    if !ours {
        return;
    }
    toolbar.setVisible(shown);
}

/// Let the system move window `id` from a press in its bar (`movable`), or not: on macOS the
/// window's `movable` flag, which turns the Window Server's title-bar drag on or off (see
/// [`Chrome::system_may_drag`]). Nothing elsewhere.
pub fn set_system_drag<T: Send + 'static>(id: window::Id, movable: bool) -> iced::Task<T> {
    #[cfg(target_os = "macos")]
    {
        window::run(id, move |w| {
            if let Some(ns_window) = ns_window(w) {
                ns_window.setMovable(movable);
            }
        })
        .discard()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (id, movable);
        iced::Task::none()
    }
}

/// The AppKit window behind `w`; `None` off the main thread or for a non-AppKit handle.
#[cfg(target_os = "macos")]
pub(crate) fn ns_window(
    w: &dyn window::Window,
) -> Option<objc2::rc::Retained<objc2_app_kit::NSWindow>> {
    use iced::window::raw_window_handle::RawWindowHandle;
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSView;
    // Window callbacks run on the main thread, as AppKit requires.
    MainThreadMarker::new()?;
    let handle = w.window_handle().ok()?;
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return None;
    };
    // SAFETY: the handle points at the window's live content view for the duration of
    // this callback, and we are on the main thread.
    let view: &NSView = unsafe { handle.ns_view.cast().as_ref() };
    view.window()
}

/// Whether a widget showing `interaction` under the pointer takes a press there (a tab or a
/// button shows the pointer hand); empty bar space shows none.
pub fn takes_press(interaction: mouse::Interaction) -> bool {
    !matches!(
        interaction,
        mouse::Interaction::None | mouse::Interaction::Idle
    )
}

/// The task for a bar action on window `id`. [`BarAction::Close`] is the app's to handle (it
/// may ask before closing), so it does nothing here.
pub fn perform<T: Send + 'static>(id: window::Id, action: BarAction) -> iced::Task<T> {
    match action {
        BarAction::Drag => window::drag(id),
        BarAction::ToggleMaximize => window::toggle_maximize(id),
        BarAction::Minimize => window::minimize(id, true),
        BarAction::ResizeFrom(direction) => window::drag_resize(id, direction),
        // The app's to handle: it keeps track of which windows it made not movable.
        BarAction::Close | BarAction::PointerOverWidget(_) => iced::Task::none(),
    }
}

/// Wraps a title bar drawn with `chrome`: left presses its children leave alone become
/// [`BarAction`]s. `modal`: the palette or a dialog covers the window, so presses leave the
/// window alone.
pub fn title_bar<'a, Message: 'a>(
    chrome: Chrome,
    content: impl Into<Element<'a, Message>>,
    modal: bool,
    on_action: impl Fn(BarAction) -> Message + 'a,
) -> Element<'a, Message> {
    Element::new(TitleBar {
        content: content.into(),
        on_action: Box::new(on_action),
        chrome,
        modal,
    })
}

/// Wraps a whole drawn-chrome window: a left press in the [`EDGE_BAND`] along its edges
/// becomes [`BarAction::ResizeFrom`] (and never reaches the content), and the pointer there
/// shows the resize cursor. `maximized` (or full screen): the edges do nothing.
pub fn edges<'a, Message: 'a>(
    content: impl Into<Element<'a, Message>>,
    maximized: bool,
    on_action: impl Fn(BarAction) -> Message + 'a,
) -> Element<'a, Message> {
    Element::new(Edges {
        content: content.into(),
        on_action: Box::new(on_action),
        maximized,
    })
}

struct Edges<'a, Message> {
    content: Element<'a, Message>,
    on_action: Box<dyn Fn(BarAction) -> Message + 'a>,
    maximized: bool,
}

impl<Message> Edges<'_, Message> {
    fn hit(&self, layout: Layout<'_>, cursor: mouse::Cursor) -> Option<Direction> {
        let bounds = layout.bounds();
        let p = cursor.position_over(bounds)?;
        let setup = setup();
        edge_hit(
            bounds.size(),
            Point::new(p.x - bounds.x, p.y - bounds.y),
            self.maximized,
            Some(controls_rect(bounds.size(), &setup.controls, setup.look)),
        )
    }
}

impl<Message> Widget<Message, iced::Theme, iced::Renderer> for Edges<'_, Message> {
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.content));
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &iced::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if let Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) = event
            && let Some(direction) = self.hit(layout, cursor)
        {
            shell.publish((self.on_action)(BarAction::ResizeFrom(direction)));
            shell.capture_event();
            return;
        }
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        if let Some(direction) = self.hit(layout, cursor) {
            return resize_cursor(direction);
        }
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        theme: &iced::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &iced::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, iced::Theme, iced::Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

struct TitleBar<'a, Message> {
    content: Element<'a, Message>,
    on_action: Box<dyn Fn(BarAction) -> Message + 'a>,
    chrome: Chrome,
    modal: bool,
}

#[derive(Default)]
struct State {
    previous: Option<mouse::Click>,
    /// What the bar last reported with [`BarAction::PointerOverWidget`].
    reported_over: Option<bool>,
}

impl<Message> Widget<Message, iced::Theme, iced::Renderer> for TitleBar<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.content));
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &iced::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        // Where the pointer is, when it can have changed: over a widget that takes a press or
        // not. The pointer gets there before it presses, so the report comes first.
        let over = match event {
            Event::Mouse(
                mouse::Event::CursorMoved { .. }
                | mouse::Event::CursorEntered
                | mouse::Event::ButtonReleased(_),
            ) => Some(
                cursor.is_over(layout.bounds())
                    && takes_press(self.content.as_widget().mouse_interaction(
                        &tree.children[0],
                        layout,
                        cursor,
                        viewport,
                        renderer,
                    )),
            ),
            Event::Mouse(mouse::Event::CursorLeft) => Some(false),
            Event::Window(window::Event::Focused | window::Event::Unfocused) => {
                // The app makes the window movable when it loses focus: report afresh.
                tree.state.downcast_mut::<State>().reported_over = None;
                None
            }
            _ => None,
        };
        if let Some(over) = over {
            let state = tree.state.downcast_mut::<State>();
            if let Some(report) = self.chrome.pointer_report(state.reported_over, over) {
                state.reported_over = Some(report);
                shell.publish((self.on_action)(BarAction::PointerOverWidget(report)));
            }
        }
        let Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) = event else {
            return;
        };
        let Some(position) = cursor.position_over(layout.bounds()) else {
            return;
        };
        let state = tree.state.downcast_mut::<State>();
        let captured = shell.is_event_captured();
        let click = mouse::Click::new(position, mouse::Button::Left, state.previous);
        // A press on a tab breaks a double click on empty space.
        state.previous = (!captured).then_some(click);
        if let Some(action) = self.chrome.bar_press(captured, self.modal, click.kind()) {
            shell.publish((self.on_action)(action));
            shell.capture_event();
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        theme: &iced::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &iced::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, iced::Theme, iced::Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fbterm_config::MacosBlurStyle;

    #[test]
    fn a_press_on_empty_bar_space_moves_the_window() {
        let c = Chrome::Unified;
        assert_eq!(
            c.bar_press(false, false, click::Kind::Single),
            Some(BarAction::Drag)
        );
        assert_eq!(
            c.bar_press(false, false, click::Kind::Double),
            Some(BarAction::ToggleMaximize)
        );
        assert_eq!(c.bar_press(false, false, click::Kind::Triple), None);
    }

    #[test]
    fn a_press_a_tab_or_button_took_leaves_the_window_alone() {
        let c = Chrome::Unified;
        for kind in [click::Kind::Single, click::Kind::Double] {
            assert_eq!(c.bar_press(true, false, kind), None);
        }
    }

    #[test]
    fn under_the_palette_or_a_dialog_the_bar_does_nothing() {
        let c = Chrome::Unified;
        for kind in [click::Kind::Single, click::Kind::Double] {
            assert_eq!(c.bar_press(false, true, kind), None);
        }
    }

    #[test]
    fn tab_bar_buttons_never_drag_or_zoom() {
        // The "+" and profiles buttons capture their press, so the bar sees `captured`.
        for kind in [
            click::Kind::Single,
            click::Kind::Double,
            click::Kind::Triple,
        ] {
            assert_eq!(Chrome::Unified.bar_press(true, false, kind), None);
        }
    }

    #[test]
    fn a_unified_window_is_held_still_only_over_a_widget() {
        assert!(!Chrome::Unified.system_may_drag(true));
        assert!(Chrome::Unified.system_may_drag(false));
        // Drawn bars are no title bar to the system; OS title bars are the system's own.
        for c in [Chrome::Drawn, Chrome::Native] {
            assert!(c.system_may_drag(true) && c.system_may_drag(false));
        }
    }

    #[test]
    fn the_unified_bar_reports_only_changes_of_the_pointers_place() {
        let c = Chrome::Unified;
        // The first place is always reported (also after focus changes reset it).
        assert_eq!(c.pointer_report(None, true), Some(true));
        assert_eq!(c.pointer_report(None, false), Some(false));
        // Onto a tab, along it, off it.
        assert_eq!(c.pointer_report(Some(false), true), Some(true));
        assert_eq!(c.pointer_report(Some(true), true), None);
        assert_eq!(c.pointer_report(Some(true), false), Some(false));
        assert_eq!(c.pointer_report(Some(false), false), None);
    }

    #[test]
    fn other_bars_never_report_the_pointer() {
        for c in [Chrome::Drawn, Chrome::Native] {
            for reported in [None, Some(false), Some(true)] {
                for over in [false, true] {
                    assert_eq!(c.pointer_report(reported, over), None);
                }
            }
        }
    }

    #[test]
    fn tabs_and_buttons_take_presses_empty_space_does_not() {
        assert!(takes_press(mouse::Interaction::Pointer));
        assert!(takes_press(mouse::Interaction::Grabbing));
        assert!(!takes_press(mouse::Interaction::None));
        assert!(!takes_press(mouse::Interaction::Idle));
    }

    #[test]
    fn os_title_bars_keep_moving_the_window_themselves() {
        let c = Chrome::Native;
        for captured in [false, true] {
            assert_eq!(c.bar_press(captured, false, click::Kind::Single), None);
            assert_eq!(c.bar_press(captured, false, click::Kind::Double), None);
        }
    }

    #[test]
    fn only_the_unified_bar_makes_room_for_the_window_buttons() {
        assert_eq!(
            Chrome::Unified.leading_inset(false),
            MACOS_TRAFFIC_LIGHTS_INSET
        );
        assert_eq!(Chrome::Unified.bar_height(), MACOS_TITLEBAR_HEIGHT);
        assert!(Chrome::Native.leading_inset(false) < MACOS_TRAFFIC_LIGHTS_INSET);
        assert!(!Chrome::Native.draws_title_bar());
        let expected = if cfg!(target_os = "macos") {
            Chrome::Unified
        } else {
            Chrome::Drawn
        };
        assert_eq!(Chrome::current(), expected);
    }

    #[test]
    fn full_screen_drops_the_room_for_the_window_buttons() {
        assert_eq!(Chrome::Unified.leading_inset(true), NATIVE_LEADING_INSET);
        assert_eq!(
            Chrome::Native.leading_inset(true),
            Chrome::Native.leading_inset(false)
        );
    }

    #[test]
    fn windows_are_transparent_when_translucent_and_always_on_macos() {
        let opaque = Backdrop {
            transparent: false,
            blur: false,
        };
        assert_eq!(Chrome::Native.backdrop(1.0, true), opaque);
        assert_eq!(
            Chrome::Native.backdrop(0.85, true),
            Backdrop {
                transparent: true,
                blur: true
            }
        );
        assert_eq!(
            Chrome::Native.backdrop(0.85, false),
            Backdrop {
                transparent: true,
                blur: false
            }
        );
        assert_eq!(
            Chrome::Unified.backdrop(1.0, true),
            Backdrop {
                transparent: true,
                blur: false
            }
        );
    }

    /// On macOS the window library's blur (a private window-server call) keeps the old window
    /// shape, so the window never asks for it there: fbterm's own system backdrop blurs instead.
    #[test]
    fn macos_windows_never_ask_the_window_library_for_blur() {
        let blurred = Backdrop {
            transparent: true,
            blur: true,
        };
        assert!(!Chrome::Unified.window_blur(blurred));
        assert!(
            Chrome::Native.window_blur(blurred),
            "the KDE blur protocol on Linux"
        );
        assert!(Chrome::Drawn.window_blur(blurred));
        let clear = Backdrop {
            transparent: true,
            blur: false,
        };
        for chrome in [Chrome::Unified, Chrome::Native, Chrome::Drawn] {
            assert!(!chrome.window_blur(clear));
        }
        // No blur style reaches this: `window_blur` takes no style, so neither style can bring
        // the library's blur back; both blur through the blur view only.
    }

    /// Native is exactly the blur view 0.8.3 shipped: under-window-background material,
    /// the window's own appearance, fully opaque view, its fill left as the system draws it.
    #[test]
    fn native_blur_is_the_shipped_blur_view() {
        let native = BlurLook {
            material: BlurMaterial::UNDER_WINDOW_BACKGROUND,
            appearance: BlurAppearance::Inherited,
            alpha: 1.0,
            clear: false,
        };
        assert_eq!(BlurMaterial::UNDER_WINDOW_BACKGROUND, BlurMaterial(21));
        assert_eq!(BlurLook::NATIVE, native);
        for dark in [true, false] {
            assert_eq!(blur_look(&MacosBlurStyle::Native, dark, None), native);
            // The debug override tunes classic only.
            let demo = DemoBlur {
                material: BlurMaterial::HUD_WINDOW,
                alpha: Some(0.5),
                fill: true,
            };
            assert_eq!(blur_look(&MacosBlurStyle::Native, dark, Some(demo)), native);
        }
        // An invalid value never survives loading; were it to reach here, it is native.
        assert_eq!(
            blur_look(&MacosBlurStyle::Invalid("x".into()), true, None),
            native
        );
    }

    /// Classic: the blur only, with the material's fill hidden, so the terminal background at
    /// its opacity is the only tint; the titlebar material, whose backdrop blurs without
    /// adding saturation; the scheme's appearance; the view fully shown.
    #[test]
    fn classic_blur_is_the_backdrop_without_its_fill() {
        assert_eq!(BlurMaterial::TITLEBAR, BlurMaterial(3));
        assert_eq!(BlurLook::CLASSIC_FALLBACK, BlurMaterial::HUD_WINDOW);
        for (dark, appearance) in [(true, BlurAppearance::Dark), (false, BlurAppearance::Light)] {
            assert_eq!(
                blur_look(&MacosBlurStyle::Classic, dark, None),
                BlurLook {
                    material: BlurMaterial::TITLEBAR,
                    appearance,
                    alpha: 1.0,
                    clear: true,
                }
            );
        }
        // The debug override replaces material and alpha, keeping the scheme's appearance
        // and the hidden fill unless it asks for the fill.
        let demo = DemoBlur {
            material: BlurMaterial::SIDEBAR,
            alpha: Some(0.6),
            fill: false,
        };
        assert_eq!(
            blur_look(&MacosBlurStyle::Classic, true, Some(demo)),
            BlurLook {
                material: BlurMaterial::SIDEBAR,
                appearance: BlurAppearance::Dark,
                alpha: 0.6,
                clear: true,
            }
        );
        let demo = DemoBlur {
            material: BlurMaterial::HUD_WINDOW,
            alpha: None,
            fill: true,
        };
        let look = blur_look(&MacosBlurStyle::Classic, false, Some(demo));
        assert_eq!((look.alpha, look.clear), (1.0, false));
    }

    #[test]
    fn the_demo_blur_override_parses() {
        let demo = |material, alpha, fill| {
            Some(DemoBlur {
                material,
                alpha,
                fill,
            })
        };
        assert_eq!(
            parse_demo_blur("sidebar"),
            demo(BlurMaterial::SIDEBAR, None, false)
        );
        assert_eq!(
            parse_demo_blur("full-screen-ui:0.75"),
            demo(BlurMaterial::FULL_SCREEN_UI, Some(0.75), false)
        );
        assert_eq!(
            parse_demo_blur("hud-window:1"),
            demo(BlurMaterial::HUD_WINDOW, Some(1.0), false)
        );
        // `+fill` keeps the material's fill, to compare with the system's own look.
        assert_eq!(
            parse_demo_blur("hud-window+fill"),
            demo(BlurMaterial::HUD_WINDOW, None, true)
        );
        assert_eq!(
            parse_demo_blur("titlebar+fill:0.9"),
            demo(BlurMaterial::TITLEBAR, Some(0.9), true)
        );
        // Every public material has a name, and each name reads back as its material.
        for (name, material) in BlurMaterial::NAMED {
            assert_eq!(
                parse_demo_blur(name).map(|d| d.material),
                Some(*material),
                "{name}"
            );
        }
        assert!(BlurMaterial::NAMED.len() >= 14);
        // Unknown materials, alphas outside (0, 1] or not numbers: no override.
        for bad in [
            "",
            "frosted",
            "Sidebar",
            "sidebar:",
            "sidebar:0",
            "sidebar:1.5",
            "sidebar:-0.2",
            "sidebar:nan",
            "sidebar:half",
            "sidebar:0.5:1",
            "sidebar+",
            "sidebar+tint",
            "+fill",
        ] {
            assert_eq!(parse_demo_blur(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn windows_controls_on_the_right() {
        let expected = ControlsLayout {
            side: Side::Right,
            order: vec![Control::Minimize, Control::Maximize, Control::Close],
        };
        // Windows ignores any desktop layout string.
        assert_eq!(controls_layout(Platform::Windows, None), expected);
        assert_eq!(
            controls_layout(Platform::Windows, Some("close,minimize,maximize:")),
            expected
        );
    }

    #[test]
    fn gnome_layout_parsed() {
        assert_eq!(
            controls_layout(Platform::Linux, Some("close,minimize,maximize:")),
            ControlsLayout {
                side: Side::Left,
                order: vec![Control::Close, Control::Minimize, Control::Maximize],
            }
        );
        // As `gsettings get` prints it: quoted, with a newline; unknown names are skipped.
        assert_eq!(
            controls_layout(Platform::Linux, Some("'appmenu:minimize,close'\n")),
            ControlsLayout {
                side: Side::Right,
                order: vec![Control::Minimize, Control::Close],
            }
        );
        // A layout without close still gets one, at the outer end.
        assert_eq!(
            controls_layout(Platform::Linux, Some("maximize:")),
            ControlsLayout {
                side: Side::Left,
                order: vec![Control::Close, Control::Maximize],
            }
        );
        assert_eq!(
            controls_layout(Platform::Linux, Some(":minimize")),
            ControlsLayout {
                side: Side::Right,
                order: vec![Control::Minimize, Control::Close],
            }
        );
    }

    #[test]
    fn kde_layout_becomes_a_desktop_layout() {
        let rc =
            "[Windows]\nFoo=1\n\n[org.kde.kdecoration2]\nButtonsOnLeft=XIA\nButtonsOnRight=H\n";
        let layout = kde_layout(rc).expect("keys present");
        assert_eq!(
            controls_layout(Platform::Linux, Some(&layout)),
            ControlsLayout {
                side: Side::Left,
                order: vec![Control::Close, Control::Minimize, Control::Maximize],
            }
        );
        assert_eq!(kde_layout("[Windows]\nButtonsOnLeft=X\n"), None);
    }

    #[test]
    fn unknown_layout_defaults_right() {
        let default = ControlsLayout {
            side: Side::Right,
            order: vec![Control::Minimize, Control::Maximize, Control::Close],
        };
        for desktop in [
            None,
            Some(""),
            Some("garbage"),
            Some("appmenu:"),
            Some("'menu:spacer'"),
        ] {
            assert_eq!(
                controls_layout(Platform::Linux, desktop),
                default,
                "{desktop:?}"
            );
        }
    }

    #[test]
    fn edge_hit_corners_and_edges() {
        let size = Size::new(800.0, 600.0);
        let hit = |x: f32, y: f32| edge_hit(size, Point::new(x, y), false, None);
        let is = |d: Option<Direction>, want: Direction| {
            d.is_some_and(|d| std::mem::discriminant(&d) == std::mem::discriminant(&want))
        };
        // Inside the window, away from the edges: nothing.
        assert!(hit(400.0, 300.0).is_none());
        assert!(hit(EDGE_BAND, 300.0).is_none());
        // The 4 px band on each edge; a scrollbar 5 px from an edge is clear of it.
        assert_eq!(EDGE_BAND, 4.0);
        assert!(is(hit(0.0, 300.0), Direction::West));
        assert!(is(hit(EDGE_BAND - 0.5, 300.0), Direction::West));
        assert!(is(hit(799.0, 300.0), Direction::East));
        assert!(is(hit(796.5, 300.0), Direction::East));
        assert!(is(hit(400.0, 0.0), Direction::North));
        assert!(is(hit(400.0, NORTH_BAND - 0.5), Direction::North));
        assert!(is(hit(400.0, 597.0), Direction::South));
        assert!(hit(5.0, 300.0).is_none());
        assert!(hit(795.0, 300.0).is_none());
        assert!(hit(400.0, 595.0).is_none());
        // Corners, reaching along both edges.
        assert!(is(hit(1.0, 1.0), Direction::NorthWest));
        assert!(is(hit(12.0, 2.0), Direction::NorthWest));
        assert!(is(hit(798.0, 2.0), Direction::NorthEast));
        assert!(is(hit(2.0, 590.0), Direction::SouthWest));
        assert!(is(hit(795.0, 598.0), Direction::SouthEast));
        assert!(is(hit(2.0, 586.0), Direction::SouthWest));
        assert!(is(hit(14.0, 598.0), Direction::SouthWest));
        assert!(is(hit(786.0, 598.0), Direction::SouthEast));
        assert!(is(hit(798.0, 14.0), Direction::NorthEast));
        // Outside the window: nothing.
        assert!(hit(-1.0, 300.0).is_none());
        assert!(hit(400.0, 600.5).is_none());
    }

    fn is_dir(d: Option<Direction>, want: Direction) -> bool {
        d.is_some_and(|d| std::mem::discriminant(&d) == std::mem::discriminant(&want))
    }

    #[test]
    fn the_top_band_stays_above_the_tabs() {
        let size = Size::new(800.0, 600.0);
        let hit = |x: f32, y: f32| edge_hit(size, Point::new(x, y), false, None);
        // The tabs start 4 px below the top: a press on them never resizes.
        assert!(hit(400.0, 5.0).is_none());
        assert!(hit(400.0, 4.0).is_none());
        assert!(is_dir(hit(400.0, 3.0), Direction::North));
        // The other edges and the corners keep their reach.
        assert!(is_dir(hit(2.0, 12.0), Direction::NorthWest));
        assert!(is_dir(hit(798.0, 12.0), Direction::NorthEast));
        assert!(is_dir(hit(3.0, 300.0), Direction::West));
        assert!(is_dir(hit(400.0, 597.0), Direction::South));
    }

    #[test]
    fn the_edges_stay_out_of_the_terminal() {
        let size = Size::new(800.0, 600.0);
        let hit = |x: f32, y: f32| edge_hit(size, Point::new(x, y), false, None);
        // The terminal sits inside its padding: a selection started in its last row or its
        // first or last column never resizes the window.
        let pad = crate::window::TERMINAL_PADDING;
        assert!(hit(400.0, size.height - pad.bottom - 0.5).is_none());
        assert!(hit(pad.left + 0.5, 300.0).is_none());
        assert!(hit(size.width - pad.right - 0.5, 300.0).is_none());
    }

    #[test]
    fn the_drawn_controls_are_not_an_edge() {
        let size = Size::new(800.0, 600.0);
        let windows = controls_rect(size, &ControlsLayout::standard(), Platform::Windows);
        assert_eq!(windows.width, 3.0 * WINDOWS_CONTROL_WIDTH);
        assert_eq!(windows.height, DRAWN_BAR_HEIGHT);
        assert_eq!(windows.x, 800.0 - windows.width);
        let hit = |x: f32, y: f32| edge_hit(size, Point::new(x, y), false, Some(windows));
        // The top of the caption buttons and the right of close are the buttons.
        assert!(hit(700.0, 2.0).is_none());
        assert!(hit(799.0, 20.0).is_none());
        assert!(hit(795.0, 10.0).is_none());
        // Only the outermost corner still resizes.
        assert!(is_dir(hit(799.5, 0.5), Direction::NorthEast));
        // Away from the controls the edges are as before.
        assert!(is_dir(hit(600.0, 2.0), Direction::North));
        assert!(is_dir(hit(799.0, 300.0), Direction::East));
        assert!(is_dir(hit(1.0, 1.0), Direction::NorthWest));

        // Linux controls on the left: the west edge beside them is theirs.
        let layout = controls_layout(Platform::Linux, Some("close,minimize,maximize:"));
        let linux = controls_rect(size, &layout, Platform::Linux);
        assert_eq!(linux.x, 0.0);
        assert_eq!(
            linux.width,
            3.0 * LINUX_CONTROL_SIZE + 4.0 * LINUX_CONTROL_GAP
        );
        let hit = |x: f32, y: f32| edge_hit(size, Point::new(x, y), false, Some(linux));
        assert!(hit(2.0, 20.0).is_none());
        assert!(hit(40.0, 1.0).is_none());
        assert!(is_dir(hit(0.5, 0.5), Direction::NorthWest));
        assert!(is_dir(hit(400.0, 1.0), Direction::North));
        assert!(is_dir(hit(799.0, 10.0), Direction::NorthEast));
    }

    #[test]
    fn gnome_default_and_canonical_layouts() {
        // GNOME's default: only a close button, on the right.
        assert_eq!(
            controls_layout(Platform::Linux, Some("appmenu:close")),
            ControlsLayout {
                side: Side::Right,
                order: vec![Control::Close],
            }
        );
        assert_eq!(
            controls_layout(Platform::Linux, Some(":minimize,maximize,close")),
            ControlsLayout::standard()
        );
    }

    #[test]
    fn kde_missing_key_takes_kdes_default() {
        // Only the left key: the right one is KDE's default (help, minimize, maximize, close).
        let layout = kde_layout("[org.kde.kdecoration2]\nButtonsOnLeft=X\n").expect("a key set");
        assert_eq!(layout, "close:minimize,maximize,close");
        assert_eq!(
            controls_layout(Platform::Linux, Some(&layout)),
            ControlsLayout {
                side: Side::Left,
                order: vec![Control::Close, Control::Minimize, Control::Maximize],
            }
        );
    }

    #[test]
    fn the_chrome_switches_between_drawn_and_system_while_running() {
        let a = window::Id::unique();
        let b = window::Id::unique();
        let cell = ChromeCell::starting(Chrome::Drawn);
        assert_eq!(cell.get(), Chrome::Drawn);
        // Falling back toggles the decorations of every open window once.
        let task: iced::Task<()> = fall_back_to_system(&cell, [a, b]).expect("was drawn");
        assert_eq!(task.units(), 2);
        assert_eq!(cell.get(), Chrome::Native);
        // Already the system's: nothing more to do.
        assert!(fall_back_to_system::<()>(&cell, [a, b]).is_none());
        // And back to drawn chrome.
        let task: iced::Task<()> = use_chrome(&cell, Chrome::Drawn, [a]).expect("was native");
        assert_eq!(task.units(), 1);
        assert_eq!(cell.get(), Chrome::Drawn);
        // macOS's unified bar never switches.
        let mac = ChromeCell::starting(Chrome::Unified);
        assert!(fall_back_to_system::<()>(&mac, [a]).is_none());
        assert!(use_chrome::<()>(&mac, Chrome::Drawn, [a]).is_none());
        assert_eq!(mac.get(), Chrome::Unified);
        // Nothing is ever switched to the unified bar.
        assert!(use_chrome::<()>(&cell, Chrome::Unified, [a]).is_none());
        assert_eq!(cell.get(), Chrome::Drawn);
    }

    #[test]
    fn system_setting_uses_native_chrome() {
        use fbterm_config::WindowDecorations::{Fbterm, System};
        let linux = |setting, fell_back| {
            chrome_for_setting(Platform::Linux, Chrome::Drawn, setting, fell_back)
        };
        assert_eq!(linux(System, false), Chrome::Native);
        assert_eq!(linux(Fbterm, false), Chrome::Drawn);
        // A desktop that refused drawn chrome keeps the system's for the session.
        assert_eq!(linux(Fbterm, true), Chrome::Native);
        assert!(
            linux(System, false)
                .window_settings(window::Settings::default())
                .decorations
        );
        // Other systems ignore the setting.
        assert_eq!(
            chrome_for_setting(Platform::Windows, Chrome::Drawn, System, true),
            Chrome::Drawn
        );
        assert_eq!(
            chrome_for_setting(Platform::MacOs, Chrome::Unified, System, true),
            Chrome::Unified
        );
    }

    #[test]
    fn maximized_disables_edge_resize() {
        let size = Size::new(800.0, 600.0);
        for p in [(0.0, 0.0), (0.0, 300.0), (799.0, 599.0), (400.0, 2.0)] {
            assert!(edge_hit(size, Point::new(p.0, p.1), true, None).is_none());
        }
    }

    #[test]
    fn drawn_chrome_has_its_own_bar_without_os_decorations() {
        let c = Chrome::Drawn;
        assert!(c.draws_title_bar());
        assert!(c.draws_controls());
        assert!(!Chrome::Unified.draws_controls());
        assert!(!Chrome::Native.draws_controls());
        assert_eq!(
            c.bar_press(false, false, click::Kind::Single),
            Some(BarAction::Drag)
        );
        assert_eq!(
            c.bar_press(false, false, click::Kind::Double),
            Some(BarAction::ToggleMaximize)
        );
        assert_eq!(c.bar_press(true, false, click::Kind::Single), None);
        let s = c.window_settings(window::Settings::default());
        assert!(!s.decorations);
        assert!(
            Chrome::Native
                .window_settings(window::Settings::default())
                .decorations
        );
        assert_eq!(c.leading_inset(false), NATIVE_LEADING_INSET);
        assert_eq!(c.backdrop(1.0, true), Chrome::Native.backdrop(1.0, true));
    }

    #[test]
    fn macos_chrome_unchanged() {
        let c = Chrome::Unified;
        assert_eq!(c.bar_height(), MACOS_TITLEBAR_HEIGHT);
        assert_eq!(c.leading_inset(false), MACOS_TRAFFIC_LIGHTS_INSET);
        assert!(c.draws_title_bar());
        assert!(!c.draws_controls());
        let s = c.window_settings(window::Settings::default());
        assert!(s.decorations, "the OS keeps drawing the window buttons");
        assert_eq!(Chrome::for_platform(Platform::MacOs), Chrome::Unified);
        assert_eq!(Chrome::for_platform(Platform::Windows), Chrome::Drawn);
        assert_eq!(Chrome::for_platform(Platform::Linux), Chrome::Drawn);
        if cfg!(target_os = "macos") {
            assert_eq!(Chrome::current(), Chrome::Unified);
        }
    }

    #[test]
    fn the_menus_quit_keeps_cmd_q_unless_transfers_run() {
        assert!(is_quit_item(Some("terminate:")));
        assert!(!is_quit_item(Some("hide:")));
        assert!(!is_quit_item(Some("performClose:")));
        assert!(!is_quit_item(None));
        // The menu keeps Cmd+Q unless a transfer runs.
        assert!(quit_key_wanted(0));
        assert!(!quit_key_wanted(1));
        assert!(!quit_key_wanted(3));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_windows_carry_the_desktop_entry_id() {
        for c in [Chrome::Drawn, Chrome::Native] {
            let s = c.window_settings(window::Settings::default());
            assert_eq!(s.platform_specific.application_id, "fbterm");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_windows_hide_the_title_strip() {
        let s = Chrome::Unified.window_settings(window::Settings::default());
        assert!(s.platform_specific.title_hidden);
        assert!(s.platform_specific.titlebar_transparent);
        assert!(s.platform_specific.fullsize_content_view);
        let n = Chrome::Native.window_settings(window::Settings::default());
        assert!(!n.platform_specific.fullsize_content_view);
    }
}
