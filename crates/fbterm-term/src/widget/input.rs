//! Mouse and keyboard handling of the terminal widget.

use std::time::{Duration, Instant};

use feathercritty::grid::{Dimensions, Grid};
use feathercritty::index::{Boundary, Column, Line, Point};
use feathercritty::term::cell::{Cell, Hyperlink};
use iced::advanced::Clipboard;
use iced::advanced::clipboard::Kind;
use iced::keyboard::{self, Key, Modifiers};
use iced::{Event, Rectangle, mouse};

use super::geometry::{pixel_to_cell, pixel_to_point};
use super::scrollbar::{self, Bar};
use super::{RightClick, TerminalOutput};
use crate::search::StablePoint;
use crate::{
    GridSize, KeyAction, KeyInput, MouseButton, MouseKind, MouseReport, Selection, SharedTerminal,
    TermMode, Terminal, encode_key_input, encode_mouse, encode_paste,
};

/// Lines scrolled per wheel notch.
const LINES_PER_NOTCH: f32 = 3.0;
/// Maximum interval between clicks of a double or triple click.
const MULTI_CLICK: Duration = Duration::from_millis(400);

pub struct Context<'a> {
    pub term: &'a SharedTerminal,
    pub focused: bool,
    pub bounds: Rectangle,
    pub grid: GridSize,
    pub scrollbar_margin: Option<f32>,
    pub cursor: mouse::Cursor,
    /// What a right-click the program does not take does (see [`super::RIGHT_CLICK`]).
    pub right_click: RightClick,
}

/// What the widget should do after handling an event.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Effect {
    pub redraw: bool,
    pub capture: bool,
    /// Draw again at this instant (an edge-scroll step wants the next one: see [`Edge`]). The
    /// widget asks for it through `Shell::request_redraw_at`, which keeps whatever request is
    /// already pending - so a redraw wanted now stays now.
    pub redraw_at: Option<Instant>,
}

impl Effect {
    const NONE: Self = Self {
        redraw: false,
        capture: false,
        redraw_at: None,
    };
    const CAPTURE: Self = Self {
        redraw: false,
        capture: true,
        redraw_at: None,
    };
    const REDRAW: Self = Self {
        redraw: true,
        capture: true,
        redraw_at: None,
    };
}

/// How long an edge-scroll step waits for the next one. Nothing else wakes a pane whose pointer is
/// held over the edge without moving, so this interval is the cadence the drag scrolls at.
const EDGE_SCROLL_TICK: Duration = Duration::from_millis(50);

/// Which edge of the pane a held selection drag is past, and how far the pointer is beyond it
/// (logical pixels). While one is set the history scrolls under the pointer - a step every
/// [`EDGE_SCROLL_TICK`], bigger the farther out the pointer is (see [`edge_scroll_lines`]) - and
/// the terminal holds the view still so the rows under the selection do not move (see
/// [`Terminal::set_hold_view`]).
#[derive(Debug, Clone, Copy, PartialEq)]
enum Edge {
    Top { distance: f32 },
    Bottom { distance: f32 },
}

impl Edge {
    fn is_top(&self) -> bool {
        matches!(self, Self::Top { .. })
    }

    fn distance(&self) -> f32 {
        match self {
            Self::Top { distance } | Self::Bottom { distance } => *distance,
        }
    }
}

/// The edge `pos` (relative to the pane) is dragged past, if it is past one at all.
fn edge_at(bounds: Rectangle, pos: iced::Point) -> Option<Edge> {
    if pos.y < 0.0 {
        Some(Edge::Top { distance: -pos.y })
    } else if pos.y > bounds.height {
        Some(Edge::Bottom {
            distance: pos.y - bounds.height,
        })
    } else {
        None
    }
}

/// Lines one edge-scroll step moves: one for getting past the edge at all, one more for each
/// whole cell height of `distance`, and never more than ten - however far out the pointer goes, a
/// step must stay far short of a screenful. `distance` of nought (at the edge) or less (inside the
/// pane) scrolls nothing.
fn edge_scroll_lines(distance: f32, cell_height: f32) -> usize {
    if distance <= 0.0 {
        return 0;
    }
    let steps = 1.0 + (distance / cell_height.max(1.0)).floor();
    (steps as i64).clamp(1, 10) as usize
}

/// The grid point `point`, as a position that survives output and resize: [`StablePoint`] -
/// the same anchor the find path uses - numbers each line once for its whole life through
/// [`Terminal::stable_line`] (the fork documents `scrolled_lines + line` as invariant under
/// both). A selection drag needs exactly that from its anchor: the emulator rotates its own
/// selection under output, and rebuilding it at the next move must reach the text the press
/// landed on, not the line that slid into its number. The column is kept as it is; nothing
/// scrolls horizontally.
fn stable_at(term: &Terminal, point: Point) -> StablePoint {
    StablePoint {
        line: term.stable_line(point.line),
        col: u16::try_from(point.column.0).unwrap_or(u16::MAX),
    }
}

/// The grid point the drag anchor `anchor` shows now: [`Terminal::grid_line`]'s mapping,
/// clamped at both ends. A line outside the grid means its row left it - up out of the
/// scrollback, where a scrolled-away line is gone for good, or down through a shrink that cut
/// rows off the bottom - and [`Terminal::grid_line`]'s `None` cannot tell the two apart.
/// Reading every `None` as "above" anchors a vanished bottom row at the oldest history line
/// and selects the whole scrollback; each end of the grid is where its own lost line last
/// showed.
fn anchor_point(term: &Terminal, anchor: StablePoint) -> Point {
    let grid = term.term().grid();
    let line = (anchor.line - grid.scrolled_lines()).clamp(
        i64::from(grid.topmost_line().0),
        i64::from(grid.bottommost_line().0),
    ) as i32;
    Point::new(Line(line), Column(usize::from(anchor.col)))
}

#[derive(Default)]
pub struct InputState {
    modifiers: Modifiers,
    hover: Option<Hyperlink>,
    hover_cell: Option<Point>,
    /// Grab offset within the thumb while a scrollbar drag is held.
    thumb_drag: Option<f32>,
    /// Pointer hover state used to show and emphasise the scrollbar.
    over_pane: bool,
    over_bar: bool,
    /// Local selection drag in progress: an anchor pinned to the content the press landed on
    /// (see [`stable_at`]) and whether the mouse has moved yet.
    drag: Option<(StablePoint, bool)>,
    /// A selection drag held past the pane's top or bottom edge: the history scrolls under it
    /// while the view is held still (see [`Edge`]).
    edge: Option<Edge>,
    /// When the next edge-scroll step is due, always derived from a frame event's own instant
    /// (never `Instant::now()`, so the cadence times against the clock iced scheduled on). While
    /// an edge is set, `None` means the next frame steps at once.
    next_step: Option<Instant>,
    /// Whether the alternate screen showed when the local drag started: a [`StablePoint`] anchor
    /// counts lines of that grid, and the other screen has its own (see [`InputState::took_over`]).
    drag_alt: bool,
    /// Button held while it is being reported to the program (mouse mode).
    reported: Option<(MouseButton, (u16, u16))>,
    last_click: Option<(Instant, Point, u8)>,
    /// Fractional wheel lines not yet applied (trackpads scroll in pixels).
    scroll_acc: f32,
    /// Keys whose press reached the program: only their releases are reported (kitty keyboard
    /// protocol event types), never those of chords the app or widget handled itself.
    held: Vec<HeldKey>,
}

/// A key whose press was sent to the program, kept to encode its release.
struct HeldKey {
    physical: keyboard::key::Physical,
    key: Key,
    modified_key: Key,
    location: keyboard::Location,
}

/// Modifier and lock keys: pressing one alone must not disturb the selection or the view.
fn is_modifier_key(key: &Key) -> bool {
    use keyboard::key::Named;
    matches!(
        key,
        Key::Named(
            Named::Shift
                | Named::Control
                | Named::Alt
                | Named::AltGraph
                | Named::Super
                | Named::Meta
                | Named::Hyper
                | Named::CapsLock
                | Named::NumLock
                | Named::ScrollLock
        )
    )
}

/// The chord that opens links: Cmd on macOS, Ctrl elsewhere.
/// The grid point under `pos`, kept inside `grid`. The view can be larger than the terminal
/// until the terminal's resize lands, and reading a cell outside the grid panics.
fn point_in(grid: &Grid<Cell>, pos: iced::Point, view: GridSize) -> Point {
    pixel_to_point(pos, view, grid.display_offset()).grid_clamp(grid, Boundary::Grid)
}

fn link_modifier(m: Modifiers) -> bool {
    if cfg!(target_os = "macos") {
        m.logo()
    } else {
        m.control()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Chord {
    Copy,
    Paste,
}

fn clipboard_chord(key: &Key, m: Modifiers) -> Option<Chord> {
    let Key::Character(c) = key else { return None };
    let held = if cfg!(target_os = "macos") {
        m.logo() && !m.control() && !m.alt()
    } else {
        m.control() && m.shift() && !m.alt()
    };
    if !held {
        return None;
    }
    match c.to_lowercase().as_str() {
        "c" => Some(Chord::Copy),
        "v" => Some(Chord::Paste),
        _ => None,
    }
}

/// A keyboard chord that moves through the scrollback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScrollChord {
    PageUp,
    PageDown,
    Top,
    Bottom,
}

/// Shift+PageUp/PageDown/Home/End on every system; on macOS also Cmd+Home/End for top and
/// bottom. Any other modifier held makes it an ordinary key.
fn scroll_chord(key: &Key, m: Modifiers, is_macos: bool) -> Option<ScrollChord> {
    use keyboard::key::Named;
    let Key::Named(named) = key else { return None };
    let shift_only = m.shift() && !m.control() && !m.alt() && !m.logo();
    let cmd_only = is_macos && m.logo() && !m.shift() && !m.control() && !m.alt();
    match named {
        Named::PageUp if shift_only => Some(ScrollChord::PageUp),
        Named::PageDown if shift_only => Some(ScrollChord::PageDown),
        Named::Home if shift_only || cmd_only => Some(ScrollChord::Top),
        Named::End if shift_only || cmd_only => Some(ScrollChord::Bottom),
        _ => None,
    }
}

/// Scroll the view for a scrollback chord. On the alternate screen (editors, pagers) there is
/// no scrollback, so the chord is left for the program: returns whether it was consumed.
fn keyboard_scroll(term: &mut Terminal, key: &Key, m: Modifiers, is_macos: bool) -> bool {
    if term.mode().contains(TermMode::ALT_SCREEN) {
        return false;
    }
    let Some(chord) = scroll_chord(key, m, is_macos) else {
        return false;
    };
    // A page keeps one line of context.
    let page = i32::from(term.size().rows.saturating_sub(1).max(1));
    match chord {
        ScrollChord::PageUp => term.scroll(page),
        ScrollChord::PageDown => term.scroll(-page),
        ScrollChord::Top => term.scroll_to_top(),
        ScrollChord::Bottom => term.scroll_to_bottom(),
    }
    true
}

/// The bytes a paste of `text` sends to the program in `term`: bracketed when the program
/// asked for it. Like typing, it drops the selection and shows the newest output. Every paste
/// goes through here (the paste chord and the context menu's `Paste`).
pub fn paste_input(term: &mut Terminal, text: &str) -> Vec<u8> {
    let bytes = encode_paste(text, term.mode());
    reset_view(term);
    bytes
}

/// Typing or pasting: drop the selection and show the newest output.
fn reset_view(term: &mut Terminal) {
    if term.selection().is_some() {
        term.set_selection(None);
    }
    if term.term().grid().display_offset() != 0 {
        term.scroll_to_bottom();
    }
}

impl InputState {
    /// Forget per-terminal state (the widget slot now shows another terminal); keeps modifiers.
    pub fn reset(&mut self) {
        *self = Self {
            modifiers: self.modifiers,
            ..Self::default()
        };
    }

    pub fn hover(&self) -> Option<&Hyperlink> {
        self.hover.as_ref()
    }

    /// A link is under the pointer and the open-link modifier is held.
    pub fn link_armed(&self) -> bool {
        self.hover.is_some() && link_modifier(self.modifiers)
    }

    pub fn over_pane(&self) -> bool {
        self.over_pane
    }

    pub fn over_bar(&self) -> bool {
        self.over_bar
    }

    pub fn thumb_dragging(&self) -> bool {
        self.thumb_drag.is_some()
    }

    /// Update the pointer flags and return the current bar and whether it is shown. The terminal
    /// lock is released before the caller does any input handling.
    fn pointer_bar(&mut self, ctx: &Context<'_>, pos: iced::Point) -> (bool, Option<Bar>, bool) {
        // Keep the pointer position even without a bar, so output that adds history while the
        // pointer is still can show it on the next redraw. Without a bar these transitions do not
        // ask for a redraw and input keeps its old behaviour.
        let over_pane = ctx.cursor.is_over(ctx.bounds);
        if !over_pane && !self.over_pane && !self.over_bar && self.thumb_drag.is_none() {
            return (false, None, false);
        }
        if ctx.scrollbar_margin.is_none() {
            self.over_pane = over_pane;
            self.over_bar = false;
            return (false, None, false);
        }
        let size = ctx.bounds.size();
        let term = ctx.term.lock();
        let bar = scrollbar::bar_for(&term, size, ctx.scrollbar_margin);
        let Some(bar) = bar else {
            let changed = self.over_bar;
            self.over_pane = over_pane;
            self.over_bar = false;
            return (changed, None, false);
        };
        let shown =
            term.term().grid().display_offset() > 0 || over_pane || self.thumb_drag.is_some();
        let over_bar = shown && bar.hit(pos, size).is_some();
        let changed = self.over_pane != over_pane || self.over_bar != over_bar;
        self.over_pane = over_pane;
        self.over_bar = over_bar;
        (changed, Some(bar), shown)
    }

    pub fn handle(
        &mut self,
        ctx: &Context<'_>,
        event: &Event,
        clipboard: &mut dyn Clipboard,
        out: &mut Vec<TerminalOutput>,
    ) -> Effect {
        // Losing focus: the releases of keys still down would never arrive, so send them now.
        let unfocused = matches!(event, Event::Window(iced::window::Event::Unfocused));
        if (unfocused || !ctx.focused) && !self.held.is_empty() {
            self.release_all(ctx, out);
        }
        if unfocused && self.drag.is_some() {
            // The release of a selection drag this window was holding may never arrive either:
            // end the drag, the hold on the view, and the edge tick, or the history would keep
            // scrolling with nobody holding the button (see [`InputState::next_step`]).
            self.drag = None;
            self.edge = None;
            self.next_step = None;
            ctx.term.lock().set_hold_view(false);
        }
        let thumb_drag_ended = unfocused && self.thumb_drag.take().is_some();
        match event {
            Event::Keyboard(keyboard::Event::ModifiersChanged(m)) => {
                let was = self.link_armed();
                self.modifiers = *m;
                Effect {
                    redraw: was != self.link_armed(),
                    ..Effect::NONE
                }
            }
            Event::Keyboard(keyboard::Event::KeyPressed {
                key,
                modified_key,
                physical_key,
                location,
                modifiers,
                text,
                repeat,
            }) if ctx.focused => {
                self.modifiers = *modifiers;
                if let Some(chord) = clipboard_chord(key, *modifiers) {
                    return self.clipboard(ctx, chord, clipboard, out);
                }
                let mut term = ctx.term.lock();
                if keyboard_scroll(&mut term, key, *modifiers, cfg!(target_os = "macos")) {
                    return Effect::REDRAW;
                }
                let input = KeyInput {
                    key,
                    modified_key,
                    physical: *physical_key,
                    location: *location,
                    text: text.as_deref(),
                    mods: *modifiers,
                    action: if *repeat {
                        KeyAction::Repeat
                    } else {
                        KeyAction::Press
                    },
                };
                let Some(bytes) = encode_key_input(&input, term.mode()) else {
                    return Effect::NONE;
                };
                if !self.held.iter().any(|h| h.physical == *physical_key) {
                    self.held.push(HeldKey {
                        physical: *physical_key,
                        key: key.clone(),
                        modified_key: modified_key.clone(),
                        location: *location,
                    });
                }
                if !is_modifier_key(key) {
                    reset_view(&mut term);
                }
                out.push(TerminalOutput::Input(bytes));
                Effect::REDRAW
            }
            Event::Keyboard(keyboard::Event::KeyReleased {
                key,
                modified_key,
                physical_key,
                location,
                modifiers,
            }) => {
                let Some(i) = self.held.iter().position(|h| h.physical == *physical_key) else {
                    return Effect::NONE;
                };
                self.held.swap_remove(i);
                if !ctx.focused {
                    return Effect::NONE;
                }
                let input = KeyInput {
                    key,
                    modified_key,
                    physical: *physical_key,
                    location: *location,
                    text: None,
                    mods: *modifiers,
                    action: KeyAction::Release,
                };
                let mode = ctx.term.lock().mode();
                match encode_key_input(&input, mode) {
                    Some(bytes) => {
                        out.push(TerminalOutput::Input(bytes));
                        Effect::CAPTURE
                    }
                    None => Effect::NONE,
                }
            }
            Event::Mouse(mouse::Event::ButtonPressed(button)) => {
                self.press(ctx, *button, clipboard, out)
            }
            Event::Mouse(mouse::Event::ButtonReleased(button)) => self.release(ctx, *button, out),
            Event::Mouse(mouse::Event::CursorMoved { .. }) => self.moved(ctx, out),
            Event::Mouse(mouse::Event::CursorLeft) => {
                self.hover_cell = None;
                // The pointer left the pane: whatever edge it was over, nothing scrolls to now.
                self.edge = None;
                self.next_step = None;
                let bar_was_shown = if ctx.scrollbar_margin.is_some() {
                    let term = ctx.term.lock();
                    let bar = scrollbar::bar_for(&term, ctx.bounds.size(), ctx.scrollbar_margin);
                    bar.is_some()
                        && (term.term().grid().display_offset() > 0
                            || self.over_pane
                            || self.thumb_drag.is_some())
                } else {
                    false
                };
                let pointer_changed = bar_was_shown && (self.over_pane || self.over_bar);
                self.over_pane = false;
                self.over_bar = false;
                Effect {
                    redraw: pointer_changed || self.hover.take().is_some(),
                    ..Effect::NONE
                }
            }
            Event::Mouse(mouse::Event::WheelScrolled { delta }) => self.wheel(ctx, *delta, out),
            Event::Window(iced::window::Event::Unfocused) => Effect {
                redraw: thumb_drag_ended,
                ..Effect::NONE
            },
            Event::Window(iced::window::Event::RedrawRequested(now)) => self.edge_scroll(ctx, *now),
            _ => Effect::NONE,
        }
    }

    /// Report the release of every key whose press reached the program (only produces output
    /// when the program asked for event types).
    fn release_all(&mut self, ctx: &Context<'_>, out: &mut Vec<TerminalOutput>) {
        let mode = ctx.term.lock().mode();
        for h in std::mem::take(&mut self.held) {
            let input = KeyInput {
                key: &h.key,
                modified_key: &h.modified_key,
                physical: h.physical,
                location: h.location,
                text: None,
                mods: self.modifiers,
                action: KeyAction::Release,
            };
            if let Some(bytes) = encode_key_input(&input, mode) {
                out.push(TerminalOutput::Input(bytes));
            }
        }
    }

    fn clipboard(
        &mut self,
        ctx: &Context<'_>,
        chord: Chord,
        clipboard: &mut dyn Clipboard,
        out: &mut Vec<TerminalOutput>,
    ) -> Effect {
        match chord {
            Chord::Copy => {
                let text = {
                    let term = ctx.term.lock();
                    term.selection().map(|s| s.text(&term))
                };
                if let Some(text) = text.filter(|t| !t.is_empty()) {
                    clipboard.write(Kind::Standard, text.clone());
                    out.push(TerminalOutput::Copy(text));
                }
                Effect::CAPTURE
            }
            Chord::Paste => {
                if let Some(text) = clipboard.read(Kind::Standard).filter(|t| !t.is_empty()) {
                    let bytes = paste_input(&mut ctx.term.lock(), &text);
                    out.push(TerminalOutput::Input(bytes));
                }
                Effect::REDRAW
            }
        }
    }

    /// Whether mouse events go to the program rather than to local selection and scrolling.
    fn reporting(&self, mode: TermMode) -> bool {
        mode.intersects(TermMode::MOUSE_MODE) && !self.modifiers.shift()
    }

    /// Whether the program has taken the view away from a local drag: either mouse reporting now
    /// belongs to the program (it scrolls itself), or the screen showing is not the one the drag
    /// started on - the drag's anchor and hold belong to that grid, so the drag is over. Both
    /// the every-frame check in [`InputState::edge_scroll`] and the move check in
    /// [`InputState::moved`] end the drag on this.
    fn took_over(&self, mode: TermMode) -> bool {
        self.reporting(mode) || mode.contains(TermMode::ALT_SCREEN) != self.drag_alt
    }

    fn report(
        &self,
        button: MouseButton,
        kind: MouseKind,
        cell: (u16, u16),
        mode: TermMode,
        out: &mut Vec<TerminalOutput>,
    ) {
        let report = MouseReport {
            button,
            kind,
            col: cell.0,
            row: cell.1,
            mods: self.modifiers,
        };
        if let Some(bytes) = encode_mouse(report, mode) {
            out.push(TerminalOutput::Input(bytes));
        }
    }

    fn press(
        &mut self,
        ctx: &Context<'_>,
        button: mouse::Button,
        clipboard: &mut dyn Clipboard,
        out: &mut Vec<TerminalOutput>,
    ) -> Effect {
        let Some(pos) = ctx.cursor.position_in(ctx.bounds) else {
            return Effect::NONE;
        };
        if button == mouse::Button::Left {
            // A press derives the hover state too: a press in the right edge must not depend on a
            // preceding CursorMoved event. This check stays ahead of links, mouse reporting and
            // selection, and does not touch any of their state.
            let (_, bar, shown) = self.pointer_bar(ctx, pos);
            if shown && let Some(hit) = bar.as_ref().and_then(|bar| bar.hit(pos, ctx.bounds.size()))
            {
                self.hover = None;
                self.hover_cell = None;
                let mut term = ctx.term.lock();
                match hit {
                    scrollbar::Hit::Thumb { grab } => {
                        self.thumb_drag = Some(grab);
                    }
                    scrollbar::Hit::Above | scrollbar::Hit::Below => {
                        self.thumb_drag = None;
                        let rows = term.term().grid().screen_lines();
                        let page = i32::try_from(rows.saturating_sub(1)).unwrap_or(i32::MAX);
                        term.scroll(if matches!(hit, scrollbar::Hit::Above) {
                            page
                        } else {
                            -page
                        });
                    }
                }
                return Effect::REDRAW;
            }
        }
        let mut term = ctx.term.lock();
        let mode = term.mode();
        let cell = pixel_to_cell(pos, ctx.grid);
        let point = point_in(term.term().grid(), pos, ctx.grid);
        if button == mouse::Button::Left && link_modifier(self.modifiers) {
            // Read the link from the clicked cell: the content may have changed under a still
            // pointer since the hover was last computed.
            if let Some(link) = term.term().grid().cell(point).hyperlink() {
                out.push(TerminalOutput::OpenUrl(link.uri().to_owned()));
                return Effect::CAPTURE;
            }
        }
        if self.reporting(mode) {
            // The program has the mouse: it paints the alternate screen and scrolls itself, so the
            // view has nothing to hold still and no drag to scroll by an edge.
            self.drag = None;
            self.edge = None;
            self.next_step = None;
            self.drag_alt = false;
            term.set_hold_view(false);
            let b = match button {
                mouse::Button::Left => MouseButton::Left,
                mouse::Button::Middle => MouseButton::Middle,
                mouse::Button::Right => MouseButton::Right,
                _ => return Effect::NONE,
            };
            self.reported = Some((b, cell));
            self.report(b, MouseKind::Press, cell, mode, out);
            return Effect::CAPTURE;
        }
        if button == mouse::Button::Right {
            return self.right_click(&mut term, ctx, clipboard, out);
        }
        if button != mouse::Button::Left {
            return Effect::NONE;
        }
        let now = Instant::now();
        let count = match self.last_click {
            Some((at, p, n)) if p == point && now.duration_since(at) <= MULTI_CLICK => n % 3 + 1,
            _ => 1,
        };
        self.last_click = Some((now, point, count));
        self.drag = None;
        self.edge = None;
        self.next_step = None;
        self.drag_alt = mode.contains(TermMode::ALT_SCREEN);
        match count {
            1 if self.modifiers.shift() && term.selection().is_some() => {
                // Keep the end farther from the click fixed and move the other one.
                let (start, end) = term.selection().expect("checked").bounds();
                let anchor = if point >= start { start } else { end };
                let mut sel = Selection::start(anchor);
                sel.update(point);
                term.set_selection(Some(sel));
                self.drag = Some((stable_at(&term, anchor), true));
            }
            1 => {
                if term.selection().is_some() {
                    term.set_selection(None);
                }
                self.drag = Some((stable_at(&term, point), false));
            }
            2 => {
                let t = term.term();
                let (a, b) = (
                    t.semantic_search_left(point),
                    t.semantic_search_right(point),
                );
                let mut sel = Selection::start(a);
                sel.update(b);
                term.set_selection(Some(sel));
            }
            _ => {
                let t = term.term();
                let (a, b) = (t.line_search_left(point), t.line_search_right(point));
                let mut sel = Selection::start(Point::new(a.line, Column(0)));
                sel.update(b);
                term.set_selection(Some(sel));
            }
        }
        // A selection drag holds its view against new output while it is held (see [`Edge`],
        // [`Terminal::set_hold_view`]). The alternate screen has no scrollback to hold still, so a
        // press there never pins anything.
        term.set_hold_view(self.drag.is_some() && !mode.contains(TermMode::ALT_SCREEN));
        Effect::REDRAW
    }

    /// A right-click the program does not get. [`RightClick::CopyOrMenu`]: copy the selection
    /// to the clipboard (as the Copy chord does) and clear it; without one, ask the host for
    /// the context menu at the pointer. [`RightClick::Menu`]: ask for the menu, saying whether
    /// there is a selection to copy, and keep it. Only a press of the user's mouse gets here,
    /// never anything a program sends.
    fn right_click(
        &mut self,
        term: &mut Terminal,
        ctx: &Context<'_>,
        clipboard: &mut dyn Clipboard,
        out: &mut Vec<TerminalOutput>,
    ) -> Effect {
        self.drag = None;
        self.edge = None;
        // A right-click ends the drag the left button was holding: nothing keeps the view pinned.
        term.set_hold_view(false);
        let text = term
            .selection()
            .map(|s| s.text(term))
            .filter(|t| !t.is_empty());
        let can_copy = text.is_some();
        if let (RightClick::CopyOrMenu, Some(text)) = (ctx.right_click, text) {
            clipboard.write(Kind::Standard, text.clone());
            out.push(TerminalOutput::Copy(text));
            term.set_selection(None);
            return Effect::REDRAW;
        }
        if let Some(at) = ctx.cursor.position() {
            out.push(TerminalOutput::ContextMenu { at, can_copy });
        }
        Effect::CAPTURE
    }

    fn release(
        &mut self,
        ctx: &Context<'_>,
        button: mouse::Button,
        out: &mut Vec<TerminalOutput>,
    ) -> Effect {
        if button == mouse::Button::Left && self.thumb_drag.take().is_some() {
            if let Some(abs) = ctx.cursor.position() {
                let rel = abs - ctx.bounds.position();
                let _ = self.pointer_bar(ctx, iced::Point::new(rel.x, rel.y));
            } else {
                self.over_pane = false;
                self.over_bar = false;
            }
            return Effect::REDRAW;
        }
        let mut term = ctx.term.lock();
        if let Some((b, cell)) = self.reported.take() {
            // Letting go of a reported button ends whatever hold a mode switch left behind.
            self.edge = None;
            self.next_step = None;
            term.set_hold_view(false);
            let mode = term.mode();
            let at = ctx
                .cursor
                .position()
                .map(|p| {
                    let rel = p - ctx.bounds.position();
                    pixel_to_cell(iced::Point::new(rel.x, rel.y), ctx.grid)
                })
                .unwrap_or(cell);
            self.report(b, MouseKind::Release, at, mode, out);
            return Effect::CAPTURE;
        }
        if button == mouse::Button::Left && self.drag.take().is_some() {
            // Only the left release ends a selection drag: letting go of another button mid-drag
            // keeps the hold and the edge it is scrolling by.
            self.edge = None;
            self.next_step = None;
            term.set_hold_view(false);
            return Effect::CAPTURE;
        }
        Effect::NONE
    }

    fn moved(&mut self, ctx: &Context<'_>, out: &mut Vec<TerminalOutput>) -> Effect {
        let Some(abs) = ctx.cursor.position() else {
            return Effect::NONE;
        };
        let pos = abs - ctx.bounds.position();
        let pos = iced::Point::new(pos.x, pos.y);
        if let Some(grab) = self.thumb_drag {
            // A thumb drag uses the absolute pointer position, including outside the pane. Check
            // that the bar still exists on every move before applying the inverse geometry.
            let over_pane = ctx.cursor.is_over(ctx.bounds);
            let size = ctx.bounds.size();
            let mut term = ctx.term.lock();
            let bar = scrollbar::bar_for(&term, size, ctx.scrollbar_margin);
            let over_bar = bar.as_ref().is_some_and(|bar| bar.hit(pos, size).is_some());
            self.over_pane = over_pane;
            self.over_bar = over_bar;
            let Some(bar) = bar else {
                self.thumb_drag = None;
                self.hover = None;
                self.hover_cell = None;
                return Effect {
                    redraw: true,
                    capture: true,
                    ..Effect::NONE
                };
            };
            let history = term.term().grid().history_size();
            let target = bar.offset_for(pos.y - grab, history);
            let current = term.term().grid().display_offset();
            let changed = target != current;
            if changed {
                let delta = (target as i64 - current as i64)
                    .clamp(i64::from(i32::MIN), i64::from(i32::MAX))
                    as i32;
                term.scroll(delta);
            }
            self.hover = None;
            self.hover_cell = None;
            return Effect {
                redraw: changed,
                capture: true,
                ..Effect::NONE
            };
        }
        let (pointer_changed, _, shown) = self.pointer_bar(ctx, pos);
        let bar_hover = shown && self.over_bar;
        let hover_changed = if bar_hover {
            self.hover_cell = None;
            self.hover.take().is_some()
        } else {
            false
        };
        let redraw_hover = pointer_changed || hover_changed;
        if let Some((b, last)) = self.reported {
            let cell = pixel_to_cell(pos, ctx.grid);
            if cell != last {
                self.reported = Some((b, cell));
                let mode = ctx.term.lock().mode();
                self.report(b, MouseKind::Drag, cell, mode, out);
            }
            return Effect {
                redraw: redraw_hover,
                ..Effect::CAPTURE
            };
        }
        if let Some((anchor, started)) = self.drag {
            let mut term = ctx.term.lock();
            let mode = term.mode();
            if self.took_over(mode) {
                // Mouse reporting belongs to the program now, or the screen showing is not the
                // one this drag started on: its anchor and its hold name the old grid's lines
                // and rows, so the drag is over, the way a reporting press ends one. What was
                // selected stays selected.
                self.drag = None;
                self.edge = None;
                self.next_step = None;
                term.set_hold_view(false);
                return Effect {
                    redraw: redraw_hover,
                    ..Effect::CAPTURE
                };
            }
            // Decide the edge before the "nothing moved" return: the press cell is clamped to the
            // first row, so a press at the pane's top and a drag straight above it have the same
            // point, and that drag must still scroll (see [`Edge`]). The alternate screen has no
            // scrollback to edge-scroll against.
            let edge = if mode.contains(TermMode::ALT_SCREEN) {
                None
            } else {
                edge_at(ctx.bounds, pos)
            };
            // The distance follows the pointer on every move: a step scrolls by how far the
            // pointer is out *now*, not how far it was when the edge was crossed. Only changing
            // sides - entering an edge or coming back off one - re-arms or disarms the tick
            // chain (see [`InputState::next_step`]).
            let side_changed = edge.map(|e| e.is_top()) != self.edge.map(|e| e.is_top());
            self.edge = edge;
            if side_changed {
                // An entry lets the next frame step at once; leaving stops the chain at once.
                self.next_step = None;
                if edge.is_some() {
                    // Draw the extension at once: with the pointer held over the edge no further
                    // event arrives to drive it. The drag has moved, so coming back onto the
                    // anchor line must shrink the selection, not count as "no movement yet".
                    self.drag = Some((anchor, true));
                    return Effect::REDRAW;
                }
            }
            let point = point_in(term.term().grid(), pos, ctx.grid);
            let anchor_now = anchor_point(&term, anchor);
            if !started && point == anchor_now {
                return Effect {
                    redraw: redraw_hover,
                    ..Effect::CAPTURE
                };
            }
            let mut sel = Selection::start(anchor_now);
            sel.update(point);
            if term.selection().map(|s| s.bounds()) != Some(sel.bounds()) {
                term.set_selection(Some(sel));
            }
            self.drag = Some((anchor, true));
            return Effect::REDRAW;
        }
        if bar_hover {
            return Effect {
                redraw: redraw_hover,
                ..Effect::NONE
            };
        }
        let effect = self.update_hover(ctx, pos);
        Effect {
            redraw: effect.redraw || pointer_changed,
            ..effect
        }
    }

    /// One step of an edge drag (see [`Edge`]) at the instant `now` its [`frame`] event carries:
    /// scroll the history under the pointer held over the edge, reach the selection to the row
    /// that edge now shows at the pointer's column, and ask for the next step by time alone while
    /// the view still moves - never with the `redraw` flag, since the frame this arrives in draws
    /// the scrolled rows anyway and a next-frame request would outrun the tick. Frames that come
    /// too early scroll nothing and just re-ask for the pending instant; at the oldest line, or
    /// once the drag or the edge is gone, nothing moves and nothing is asked for, and the loop
    /// ends. Call with no lock held.
    fn edge_scroll(&mut self, ctx: &Context<'_>, now: Instant) -> Effect {
        if self.drag.is_none() && self.edge.is_none() {
            // Every frame of every pane arrives here; with no drag of ours in flight and no edge
            // armed there is nothing to step and nothing to let go of - a hold is only ever set
            // together with a drag - so answer without touching the terminal lock.
            return Effect::NONE;
        }
        let mut term = ctx.term.lock();
        let mode = term.mode();
        if self.took_over(mode) {
            // A program holding the mouse scrolls itself, and a screen switch strands the drag's
            // anchor and hold on the grid they started on: end the drag, let the view follow
            // output again, and stop. This runs before anything of the drag is consulted, so a
            // drag that never even reached an edge lets go as soon as the program takes over.
            self.drag = None;
            self.edge = None;
            self.next_step = None;
            term.set_hold_view(false);
            return Effect::NONE;
        }
        let Some((anchor, _)) = self.drag else {
            // A release, a lost focus, or a switched terminal ended the drag: make sure nothing
            // is left holding the view or armed to tick.
            self.edge = None;
            self.next_step = None;
            term.set_hold_view(false);
            return Effect::NONE;
        };
        let Some(edge) = self.edge else {
            // The drag sits inside the pane again: no step is owed.
            self.next_step = None;
            return Effect::NONE;
        };
        if self.next_step.is_some_and(|at| now < at) {
            // Frames come for their own reasons (output, other panes, several updates to one
            // frame): before the tick is due, scroll nothing and keep the request alive.
            return Effect {
                redraw_at: self.next_step,
                ..Effect::NONE
            };
        }
        let Some(abs) = ctx.cursor.position() else {
            self.edge = None;
            self.next_step = None;
            return Effect::NONE;
        };
        let pos = abs - ctx.bounds.position();
        let lines = edge_scroll_lines(edge.distance(), ctx.grid.cell_height);
        let before = term.term().grid().display_offset();
        term.scroll(if edge.is_top() {
            lines as i32
        } else {
            -(lines as i32)
        });
        let offset = term.term().grid().display_offset();
        // The row the dragged edge now shows, at the pointer's column: a position outside the pane
        // clamps to the first row when it is above and to the last when it is below (see
        // `pixel_to_cell`).
        let y = if edge.is_top() {
            -1.0
        } else {
            ctx.bounds.height
        };
        let edge_point = point_in(term.term().grid(), iced::Point::new(pos.x, y), ctx.grid);
        let mut sel = Selection::start(anchor_point(&term, anchor));
        sel.update(edge_point);
        term.set_selection(Some(sel));
        // The drag has moved, wherever its pointer went: coming back onto the anchor line must
        // shrink the selection.
        self.drag = Some((anchor, true));
        let advanced = if edge.is_top() {
            offset > before
        } else {
            offset < before
        };
        drop(term);
        if !advanced {
            return Effect::NONE;
        }
        let next = now + EDGE_SCROLL_TICK;
        self.next_step = Some(next);
        Effect {
            redraw_at: Some(next),
            ..Effect::NONE
        }
    }

    /// Track the OSC 8 hyperlink under the pointer.
    fn update_hover(&mut self, ctx: &Context<'_>, pos: iced::Point) -> Effect {
        if !ctx.cursor.is_over(ctx.bounds) {
            self.hover_cell = None;
            return Effect {
                redraw: self.hover.take().is_some(),
                ..Effect::NONE
            };
        }
        let term = ctx.term.lock();
        let grid = term.term().grid();
        let point = point_in(grid, pos, ctx.grid);
        if self.hover_cell == Some(point) {
            return Effect::NONE;
        }
        self.hover_cell = Some(point);
        let link = grid.cell(point).hyperlink();
        if link != self.hover {
            self.hover = link;
            return Effect {
                redraw: true,
                ..Effect::NONE
            };
        }
        Effect::NONE
    }

    fn wheel(
        &mut self,
        ctx: &Context<'_>,
        delta: mouse::ScrollDelta,
        out: &mut Vec<TerminalOutput>,
    ) -> Effect {
        let Some(pos) = ctx.cursor.position_in(ctx.bounds) else {
            return Effect::NONE;
        };
        self.scroll_acc += match delta {
            mouse::ScrollDelta::Lines { y, .. } => y * LINES_PER_NOTCH,
            mouse::ScrollDelta::Pixels { y, .. } => y / ctx.grid.cell_height.max(1.0),
        };
        let lines = self.scroll_acc.trunc() as i32;
        if lines == 0 {
            return Effect::CAPTURE;
        }
        self.scroll_acc -= lines as f32;
        let mut term = ctx.term.lock();
        let mode = term.mode();
        let up = lines > 0;
        let count = lines.unsigned_abs().min(1000) as usize;
        if self.reporting(mode) {
            let cell = pixel_to_cell(pos, ctx.grid);
            let b = if up {
                MouseButton::WheelUp
            } else {
                MouseButton::WheelDown
            };
            for _ in 0..count {
                self.report(b, MouseKind::Press, cell, mode, out);
            }
            return Effect::CAPTURE;
        }
        if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
            // Pagers and editors on the alternate screen scroll with the arrow keys.
            let key: &[u8] = match (mode.contains(TermMode::APP_CURSOR), up) {
                (true, true) => b"\x1bOA",
                (true, false) => b"\x1bOB",
                (false, true) => b"\x1b[A",
                (false, false) => b"\x1b[B",
            };
            out.push(TerminalOutput::Input(key.repeat(count)));
            return Effect::CAPTURE;
        }
        term.scroll(lines);
        Effect::REDRAW
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode_key;
    use feathercritty::index::Line;

    #[test]
    fn reset_forgets_terminal_state_but_keeps_modifiers() {
        let mut st = InputState {
            modifiers: Modifiers::SHIFT,
            hover: Some(Hyperlink::new(None::<String>, "https://example.com".into())),
            drag: Some((StablePoint { line: 0, col: 0 }, true)),
            reported: Some((MouseButton::Left, (1, 1))),
            last_click: Some((Instant::now(), Point::default(), 2)),
            thumb_drag: Some(4.0),
            over_pane: true,
            over_bar: true,
            ..InputState::default()
        };
        st.reset();
        assert_eq!(st.modifiers, Modifiers::SHIFT);
        assert!(st.hover.is_none() && st.drag.is_none() && st.reported.is_none());
        assert!(st.last_click.is_none());
        assert!(st.thumb_drag.is_none() && !st.over_pane && !st.over_bar);
    }

    fn filled(rows: u16) -> Terminal {
        let size = GridSize {
            cols: 40,
            rows,
            cell_width: 8.0,
            cell_height: 16.0,
            scale: 1.0,
        };
        let mut t = Terminal::new(size, 1000);
        for i in 0..200 {
            t.feed(format!("line {i}\r\n").as_bytes());
        }
        t
    }

    fn offset(t: &Terminal) -> usize {
        t.term().grid().display_offset()
    }

    const PAGE_UP: Key = Key::Named(keyboard::key::Named::PageUp);
    const PAGE_DOWN: Key = Key::Named(keyboard::key::Named::PageDown);
    const HOME: Key = Key::Named(keyboard::key::Named::Home);
    const END: Key = Key::Named(keyboard::key::Named::End);

    #[test]
    fn shift_page_keys_scroll_one_page_less_a_line() {
        let mut t = filled(24);
        assert!(keyboard_scroll(&mut t, &PAGE_UP, Modifiers::SHIFT, false));
        assert_eq!(offset(&t), 23);
        assert!(keyboard_scroll(&mut t, &PAGE_UP, Modifiers::SHIFT, true));
        assert_eq!(offset(&t), 46);
        assert!(keyboard_scroll(&mut t, &PAGE_DOWN, Modifiers::SHIFT, false));
        assert_eq!(offset(&t), 23);
        assert!(keyboard_scroll(&mut t, &PAGE_DOWN, Modifiers::SHIFT, false));
        assert!(keyboard_scroll(&mut t, &PAGE_DOWN, Modifiers::SHIFT, false));
        assert_eq!(offset(&t), 0, "never below the bottom");
    }

    #[test]
    fn top_and_bottom_chords() {
        let mut t = filled(24);
        let history = feathercritty::grid::Dimensions::history_size(t.term().grid());
        assert!(history > 100);
        assert!(keyboard_scroll(&mut t, &HOME, Modifiers::SHIFT, false));
        assert_eq!(offset(&t), history);
        assert!(keyboard_scroll(&mut t, &END, Modifiers::SHIFT, false));
        assert_eq!(offset(&t), 0);
        // macOS aliases.
        assert!(keyboard_scroll(&mut t, &HOME, Modifiers::LOGO, true));
        assert_eq!(offset(&t), history);
        assert!(keyboard_scroll(&mut t, &END, Modifiers::LOGO, true));
        assert_eq!(offset(&t), 0);
        // Cmd is not a scroll modifier elsewhere.
        assert_eq!(scroll_chord(&HOME, Modifiers::LOGO, false), None);
    }

    #[test]
    fn other_modifiers_and_keys_are_not_scroll_chords() {
        assert_eq!(scroll_chord(&PAGE_UP, Modifiers::empty(), false), None);
        assert_eq!(
            scroll_chord(&PAGE_UP, Modifiers::SHIFT | Modifiers::CTRL, false),
            None
        );
        assert_eq!(
            scroll_chord(&HOME, Modifiers::LOGO | Modifiers::SHIFT, true),
            None
        );
        assert_eq!(
            scroll_chord(&Key::Character("a".into()), Modifiers::SHIFT, false),
            None
        );
        let mut t = filled(24);
        assert!(!keyboard_scroll(
            &mut t,
            &PAGE_UP,
            Modifiers::empty(),
            false
        ));
        assert_eq!(offset(&t), 0);
    }

    #[test]
    fn alternate_screen_passes_scroll_chords_to_the_program() {
        let mut t = filled(24);
        t.feed(b"\x1b[?1049h");
        assert!(t.mode().contains(TermMode::ALT_SCREEN));
        for key in [&PAGE_UP, &PAGE_DOWN, &HOME, &END] {
            assert!(!keyboard_scroll(&mut t, key, Modifiers::SHIFT, false));
        }
        assert_eq!(offset(&t), 0);
        // ...which then gets the key's usual encoding.
        let physical =
            keyboard::key::Physical::Unidentified(keyboard::key::NativeCode::Unidentified);
        assert_eq!(
            encode_key(&PAGE_UP, physical, None, Modifiers::SHIFT, t.mode()),
            Some(b"\x1b[5;2~".to_vec())
        );
        assert_eq!(
            encode_key(&HOME, physical, None, Modifiers::SHIFT, t.mode()),
            Some(b"\x1b[1;2H".to_vec())
        );
    }

    #[test]
    fn copy_and_paste_chords_per_platform() {
        let c = Key::Character("c".into());
        let v = Key::Character("V".into());
        if cfg!(target_os = "macos") {
            assert_eq!(clipboard_chord(&c, Modifiers::LOGO), Some(Chord::Copy));
            assert_eq!(clipboard_chord(&v, Modifiers::LOGO), Some(Chord::Paste));
            assert_eq!(clipboard_chord(&c, Modifiers::CTRL), None);
        } else {
            let cs = Modifiers::CTRL | Modifiers::SHIFT;
            assert_eq!(clipboard_chord(&c, cs), Some(Chord::Copy));
            assert_eq!(clipboard_chord(&v, cs), Some(Chord::Paste));
            assert_eq!(clipboard_chord(&c, Modifiers::CTRL), None);
        }
        assert_eq!(
            clipboard_chord(&Key::Character("x".into()), Modifiers::all()),
            None
        );
    }

    /// A clipboard that remembers what was written and hands out `text` when read.
    #[derive(Default)]
    struct TestClipboard {
        text: Option<String>,
        written: Vec<String>,
    }

    impl Clipboard for TestClipboard {
        fn read(&self, _kind: Kind) -> Option<String> {
            self.text.clone()
        }
        fn write(&mut self, _kind: Kind, contents: String) {
            self.written.push(contents);
        }
    }

    fn shared(t: Terminal) -> SharedTerminal {
        std::sync::Arc::new(parking_lot::Mutex::new(t))
    }

    /// A context over a 40x24 terminal at (10, 20) in the window, the pointer at `at`.
    fn ctx_at(term: &SharedTerminal, at: iced::Point, right_click: RightClick) -> Context<'_> {
        let grid = term.lock().size();
        Context {
            term,
            focused: true,
            bounds: Rectangle::new(iced::Point::new(10.0, 20.0), iced::Size::new(320.0, 384.0)),
            grid,
            scrollbar_margin: Some(2.0),
            cursor: mouse::Cursor::Available(at),
            right_click,
        }
    }

    fn right_press() -> Event {
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right))
    }

    fn left_press() -> Event {
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
    }

    fn left_release() -> Event {
        Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
    }

    fn move_to(at: iced::Point) -> Event {
        Event::Mouse(mouse::Event::CursorMoved { position: at })
    }

    /// A frame at instant `now`, as iced delivers it when a widget asked for one
    /// (`shell.request_redraw_at`).
    fn frame_at(now: Instant) -> Event {
        Event::Window(iced::window::Event::RedrawRequested(now))
    }

    fn frame() -> Event {
        frame_at(Instant::now())
    }

    /// A point inside the pane, in the middle of column 0 of screen `row`.
    fn cell(row: f32) -> iced::Point {
        iced::Point::new(14.0, 20.0 + (row + 0.5) * 16.0)
    }

    /// A point `cells` cell heights above the pane's top edge, in column 5.
    fn above(cells: f32) -> iced::Point {
        iced::Point::new(10.0 + 5.0 * 8.0 + 4.0, 20.0 - cells * 16.0)
    }

    /// A point `cells` cell heights below the pane's bottom edge, in column 2.
    fn below(cells: f32) -> iced::Point {
        iced::Point::new(10.0 + 2.0 * 8.0 + 4.0, 20.0 + 24.0 * 16.0 + cells * 16.0)
    }

    /// A pointer over the pane at (10, 20), feeding events to one terminal's input state and
    /// reading back what the pane shows: a drag is a sequence of events at different points.
    struct Drag<'a> {
        term: &'a SharedTerminal,
        st: InputState,
        clip: TestClipboard,
    }

    impl<'a> Drag<'a> {
        fn new(term: &'a SharedTerminal) -> Self {
            Self {
                term,
                st: InputState::default(),
                clip: TestClipboard::default(),
            }
        }

        /// One event with the pointer at `at`, as the widget answers it. Nothing a selection
        /// drag does reaches the program, so the answer is only the effect.
        fn at(&mut self, at: iced::Point, event: &Event) -> Effect {
            let mut out = Vec::new();
            let effect = self.st.handle(
                &ctx_at(self.term, at, RightClick::CopyOrMenu),
                event,
                &mut self.clip,
                &mut out,
            );
            assert!(out.is_empty(), "selecting writes nothing to the program");
            effect
        }

        /// Lines the display is scrolled back from the bottom.
        fn offset(&self) -> usize {
            offset(&self.term.lock())
        }

        /// Whether the pane holds its view against new output (see `Terminal::set_hold_view`).
        fn holds(&self) -> bool {
            self.term.lock().hold_view()
        }

        /// First and last selected grid points.
        fn selection(&self) -> (Point, Point) {
            self.term
                .lock()
                .selection()
                .expect("the drag is still selecting")
                .bounds()
        }
    }

    fn select_first_word(term: &SharedTerminal) {
        let mut t = term.lock();
        let line = feathercritty::index::Line(0);
        let mut sel = Selection::start(Point::new(line, Column(0)));
        sel.update(Point::new(line, Column(3)));
        t.set_selection(Some(sel));
    }

    #[test]
    fn right_click_on_a_selection_copies_it_and_clears_it() {
        let mut t = filled(24);
        t.feed(b"\x1b[H\x1b[2Jword two\r\n");
        let term = shared(t);
        select_first_word(&term);
        let at = iced::Point::new(50.0, 40.0);
        let mut st = InputState::default();
        let mut clip = TestClipboard::default();
        let mut out = Vec::new();
        let effect = st.handle(
            &ctx_at(&term, at, RightClick::CopyOrMenu),
            &right_press(),
            &mut clip,
            &mut out,
        );
        assert_eq!(clip.written, vec!["word".to_owned()]);
        assert_eq!(out, vec![TerminalOutput::Copy("word".into())]);
        assert!(
            term.lock().selection().is_none(),
            "the selection is cleared"
        );
        assert!(effect.redraw && effect.capture);
    }

    #[test]
    fn right_click_without_a_selection_asks_for_the_menu_at_the_pointer() {
        let term = shared(filled(24));
        let at = iced::Point::new(50.0, 40.0);
        let mut st = InputState::default();
        let mut clip = TestClipboard::default();
        let mut out = Vec::new();
        let effect = st.handle(
            &ctx_at(&term, at, RightClick::CopyOrMenu),
            &right_press(),
            &mut clip,
            &mut out,
        );
        assert_eq!(
            out,
            vec![TerminalOutput::ContextMenu {
                at,
                can_copy: false
            }]
        );
        assert!(clip.written.is_empty());
        assert!(effect.capture);
        // Releasing the button does nothing more.
        let mut out = Vec::new();
        let release = Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right));
        st.handle(
            &ctx_at(&term, at, RightClick::CopyOrMenu),
            &release,
            &mut clip,
            &mut out,
        );
        assert!(out.is_empty());
    }

    #[test]
    fn right_click_on_macos_asks_for_the_menu_and_keeps_the_selection() {
        let mut t = filled(24);
        t.feed(b"\x1b[H\x1b[2Jword two\r\n");
        let term = shared(t);
        select_first_word(&term);
        let at = iced::Point::new(50.0, 40.0);
        let mut st = InputState::default();
        let mut clip = TestClipboard::default();
        let mut out = Vec::new();
        let effect = st.handle(
            &ctx_at(&term, at, RightClick::Menu),
            &right_press(),
            &mut clip,
            &mut out,
        );
        assert_eq!(
            out,
            vec![TerminalOutput::ContextMenu { at, can_copy: true }]
        );
        assert!(clip.written.is_empty(), "nothing is copied");
        assert!(term.lock().selection().is_some(), "the selection stays");
        assert!(effect.capture);
        // Without a selection there is nothing to copy.
        term.lock().set_selection(None);
        let mut out = Vec::new();
        st.handle(
            &ctx_at(&term, at, RightClick::Menu),
            &right_press(),
            &mut clip,
            &mut out,
        );
        assert_eq!(
            out,
            vec![TerminalOutput::ContextMenu {
                at,
                can_copy: false
            }]
        );
        assert!(clip.written.is_empty());
    }

    #[test]
    fn under_mouse_reporting_right_click_on_macos_is_the_programs_and_shift_opens_the_menu() {
        let mut t = filled(24);
        t.feed(b"\x1b[?1000h\x1b[?1006h");
        let term = shared(t);
        let at = iced::Point::new(50.0, 40.0);
        let mut st = InputState::default();
        let mut clip = TestClipboard::default();
        let mut out = Vec::new();
        st.handle(
            &ctx_at(&term, at, RightClick::Menu),
            &right_press(),
            &mut clip,
            &mut out,
        );
        assert_eq!(inputs(out), vec![b"\x1b[<2;6;2M".to_vec()]);
        let shift = Event::Keyboard(keyboard::Event::ModifiersChanged(Modifiers::SHIFT));
        let mut out = Vec::new();
        st.handle(
            &ctx_at(&term, at, RightClick::Menu),
            &shift,
            &mut clip,
            &mut out,
        );
        select_first_word(&term);
        st.handle(
            &ctx_at(&term, at, RightClick::Menu),
            &right_press(),
            &mut clip,
            &mut out,
        );
        assert_eq!(
            out,
            vec![TerminalOutput::ContextMenu { at, can_copy: true }]
        );
        assert!(clip.written.is_empty());
        assert!(term.lock().selection().is_some());
    }

    #[test]
    fn under_mouse_reporting_right_click_is_the_programs_and_shift_right_click_is_ours() {
        let mut t = filled(24);
        t.feed(b"\x1b[?1000h\x1b[?1006h");
        let term = shared(t);
        let at = iced::Point::new(50.0, 40.0);
        let mut st = InputState::default();
        let mut clip = TestClipboard::default();
        let mut out = Vec::new();
        st.handle(
            &ctx_at(&term, at, RightClick::CopyOrMenu),
            &right_press(),
            &mut clip,
            &mut out,
        );
        let release = Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right));
        st.handle(
            &ctx_at(&term, at, RightClick::CopyOrMenu),
            &release,
            &mut clip,
            &mut out,
        );
        assert_eq!(
            inputs(out),
            vec![b"\x1b[<2;6;2M".to_vec(), b"\x1b[<2;6;2m".to_vec()]
        );
        // With Shift held: the menu, and nothing reaches the program.
        let shift = Event::Keyboard(keyboard::Event::ModifiersChanged(Modifiers::SHIFT));
        let mut out = Vec::new();
        st.handle(
            &ctx_at(&term, at, RightClick::CopyOrMenu),
            &shift,
            &mut clip,
            &mut out,
        );
        st.handle(
            &ctx_at(&term, at, RightClick::CopyOrMenu),
            &right_press(),
            &mut clip,
            &mut out,
        );
        assert_eq!(
            out,
            vec![TerminalOutput::ContextMenu {
                at,
                can_copy: false
            }]
        );
        // ...and with a selection, the copy.
        select_first_word(&term);
        let mut out = Vec::new();
        st.handle(
            &ctx_at(&term, at, RightClick::CopyOrMenu),
            &right_press(),
            &mut clip,
            &mut out,
        );
        assert!(matches!(out.as_slice(), [TerminalOutput::Copy(_)]));
        assert!(term.lock().selection().is_none());
    }

    #[test]
    fn paste_input_brackets_when_asked_and_resets_the_view() {
        let mut t = filled(24);
        t.scroll(5);
        assert_eq!(offset(&t), 5);
        assert_eq!(paste_input(&mut t, "ls\n"), b"ls\r".to_vec());
        assert_eq!(offset(&t), 0, "a paste shows the newest output");
        t.feed(b"\x1b[?2004h");
        let line = feathercritty::index::Line(0);
        t.set_selection(Some(Selection::start(Point::new(line, Column(0)))));
        assert_eq!(paste_input(&mut t, "ls"), b"\x1b[200~ls\x1b[201~".to_vec());
        assert!(t.selection().is_none());
    }

    fn key_event(pressed: bool, named: keyboard::key::Named, code: keyboard::key::Code) -> Event {
        let key = Key::Named(named);
        let physical_key = keyboard::key::Physical::Code(code);
        Event::Keyboard(if pressed {
            keyboard::Event::KeyPressed {
                key: key.clone(),
                modified_key: key,
                physical_key,
                location: keyboard::Location::Standard,
                modifiers: Modifiers::empty(),
                text: None,
                repeat: false,
            }
        } else {
            keyboard::Event::KeyReleased {
                key: key.clone(),
                modified_key: key,
                physical_key,
                location: keyboard::Location::Standard,
                modifiers: Modifiers::empty(),
            }
        })
    }

    fn inputs(out: Vec<TerminalOutput>) -> Vec<Vec<u8>> {
        out.into_iter()
            .filter_map(|o| match o {
                TerminalOutput::Input(b) => Some(b),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn releases_reported_only_for_keys_sent_to_the_program() {
        use keyboard::key::{Code, Named};
        let mut t = filled(24);
        t.set_kitty_keyboard(true);
        // Disambiguate + event types.
        t.feed(b"\x1b[>3u");
        let grid = t.size();
        let term: SharedTerminal = std::sync::Arc::new(parking_lot::Mutex::new(t));
        let ctx = Context {
            term: &term,
            focused: true,
            bounds: Rectangle::new(iced::Point::ORIGIN, iced::Size::new(320.0, 384.0)),
            grid,
            scrollbar_margin: None,
            cursor: mouse::Cursor::Unavailable,
            right_click: RightClick::CopyOrMenu,
        };
        let mut st = InputState::default();
        let mut clip = iced::advanced::clipboard::Null;
        let mut out = Vec::new();
        st.handle(
            &ctx,
            &key_event(true, Named::Escape, Code::Escape),
            &mut clip,
            &mut out,
        );
        st.handle(
            &ctx,
            &key_event(false, Named::Escape, Code::Escape),
            &mut clip,
            &mut out,
        );
        // Released without a press reaching the program (a scroll chord, an app shortcut).
        st.handle(
            &ctx,
            &key_event(false, Named::F5, Code::F5),
            &mut clip,
            &mut out,
        );
        assert_eq!(
            inputs(out),
            vec![b"\x1b[27u".to_vec(), b"\x1b[27;1:3u".to_vec()]
        );
        assert!(st.held.is_empty());
    }

    #[test]
    fn losing_focus_releases_held_keys() {
        use keyboard::key::{Code, Named};
        let mut t = filled(24);
        t.set_kitty_keyboard(true);
        t.feed(b"\x1b[>3u");
        let grid = t.size();
        let term: SharedTerminal = std::sync::Arc::new(parking_lot::Mutex::new(t));
        let mut ctx = Context {
            term: &term,
            focused: true,
            bounds: Rectangle::new(iced::Point::ORIGIN, iced::Size::new(320.0, 384.0)),
            grid,
            scrollbar_margin: None,
            cursor: mouse::Cursor::Unavailable,
            right_click: RightClick::CopyOrMenu,
        };
        let mut clip = iced::advanced::clipboard::Null;
        let mut out = Vec::new();
        let mut st = InputState::default();
        st.handle(
            &ctx,
            &key_event(true, Named::Escape, Code::Escape),
            &mut clip,
            &mut out,
        );
        st.handle(
            &ctx,
            &key_event(true, Named::F5, Code::F5),
            &mut clip,
            &mut out,
        );
        let unfocus = Event::Window(iced::window::Event::Unfocused);
        st.handle(&ctx, &unfocus, &mut clip, &mut out);
        assert!(st.held.is_empty());
        let mut got = inputs(out);
        got.sort();
        assert_eq!(
            got,
            vec![
                b"\x1b[15;1:3~".to_vec(),
                b"\x1b[15~".to_vec(),
                b"\x1b[27;1:3u".to_vec(),
                b"\x1b[27u".to_vec(),
            ]
        );
        // The pane losing focus (no window event) flushes too; the late release is dropped.
        let mut out = Vec::new();
        st.handle(
            &ctx,
            &key_event(true, Named::Escape, Code::Escape),
            &mut clip,
            &mut out,
        );
        ctx.focused = false;
        st.handle(
            &ctx,
            &key_event(false, Named::Escape, Code::Escape),
            &mut clip,
            &mut out,
        );
        assert_eq!(
            inputs(out),
            vec![b"\x1b[27u".to_vec(), b"\x1b[27;1:3u".to_vec()]
        );
    }

    /// A view larger than its terminal (a terminal whose resize has not landed yet): hovering,
    /// link clicks, double and triple clicks and drags past its last column and line read
    /// clamped cells instead of panicking.
    #[test]
    fn pointer_past_a_smaller_terminal_stays_inside_its_grid() {
        let term = shared(filled(24));
        let view = GridSize {
            cols: 60,
            rows: 30,
            cell_width: 8.0,
            cell_height: 16.0,
            scale: 1.0,
        };
        // Column 50 of the view, past the terminal's 40 (lines outside the grid read as empty
        // cells, columns are not checked), on a line inside it.
        let at = iced::Point::new(10.0 + 8.0 * 50.0 + 4.0, 20.0 + 16.0 * 5.0 + 8.0);
        let ctx = Context {
            term: &term,
            focused: true,
            bounds: Rectangle::new(iced::Point::new(10.0, 20.0), iced::Size::new(480.0, 480.0)),
            grid: view,
            scrollbar_margin: None,
            cursor: mouse::Cursor::Available(at),
            right_click: RightClick::CopyOrMenu,
        };
        let mut st = InputState::default();
        let mut clip = TestClipboard::default();
        let mut out = Vec::new();
        let moved = Event::Mouse(mouse::Event::CursorMoved { position: at });
        let press = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
        let release = Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));
        st.handle(&ctx, &moved, &mut clip, &mut out);
        for _ in 0..3 {
            st.handle(&ctx, &press, &mut clip, &mut out);
            st.handle(&ctx, &release, &mut clip, &mut out);
        }
        st.handle(&ctx, &press, &mut clip, &mut out);
        st.handle(&ctx, &moved, &mut clip, &mut out);
        st.handle(&ctx, &release, &mut clip, &mut out);
        let link = if cfg!(target_os = "macos") {
            Modifiers::LOGO
        } else {
            Modifiers::CTRL
        };
        let mods = Event::Keyboard(keyboard::Event::ModifiersChanged(link));
        st.handle(&ctx, &mods, &mut clip, &mut out);
        st.handle(&ctx, &press, &mut clip, &mut out);
        st.handle(&ctx, &moved, &mut clip, &mut out);
    }

    /// How far a drag past an edge scrolls: one line for going past it at all, one more per cell
    /// height of distance, and never a screenful in a step (see `edge_scroll_lines`).
    #[test]
    fn edge_scroll_lines_grow_with_distance() {
        assert_eq!(edge_scroll_lines(0.0, 16.0), 0, "at the edge: no scroll");
        assert_eq!(
            edge_scroll_lines(-20.0, 16.0),
            0,
            "inside the pane: no scroll"
        );
        assert_eq!(
            edge_scroll_lines(4.0, 16.0),
            1,
            "a few pixels past the edge is one line"
        );
        assert_eq!(
            edge_scroll_lines(16.0, 16.0),
            2,
            "one cell height past the edge is two lines"
        );
        assert_eq!(
            edge_scroll_lines(2.5 * 16.0, 16.0),
            3,
            "two and a half cell heights past the edge is three lines"
        );
        assert_eq!(
            edge_scroll_lines(1e9, 16.0),
            10,
            "however far out the pointer goes, a step is at most ten lines"
        );
    }

    #[test]
    fn dragging_above_the_pane_scrolls_history_and_extends_the_selection() {
        let term = shared(filled(24));
        let mut d = Drag::new(&term);
        d.at(cell(10.0), &left_press());
        assert_eq!(d.offset(), 0, "pressing inside the pane scrolls nothing");
        let at = above(2.0);
        d.at(at, &move_to(at));
        let effect = d.at(at, &frame());
        assert_eq!(
            d.offset(),
            3,
            "a pointer two cells above the pane's top shows three more history lines"
        );
        assert_eq!(
            d.selection().0,
            Point::new(Line(-3), Column(5)),
            "the selection's first line is the history line the pane's top edge now shows, at the pointer's column"
        );
        assert!(
            effect.redraw_at.is_some(),
            "still held past the top edge: the next step is asked for"
        );
    }

    #[test]
    fn dragging_below_the_pane_scrolls_back_towards_the_bottom() {
        let mut t = filled(24);
        t.scroll(10);
        let term = shared(t);
        let mut d = Drag::new(&term);
        d.at(cell(3.0), &left_press());
        let at = below(1.0);
        d.at(at, &move_to(at));
        let effect = d.at(at, &frame());
        assert_eq!(
            d.offset(),
            8,
            "a pointer one cell below the pane's bottom gives back two of the ten scrolled lines"
        );
        assert_eq!(
            d.selection().1,
            Point::new(Line(15), Column(2)),
            "the selection's last line is the row the pane's bottom edge shows, at the pointer's column"
        );
        assert!(
            effect.redraw_at.is_some(),
            "still held past the bottom edge: the next step is asked for"
        );
    }

    #[test]
    fn releasing_stops_edge_scrolling() {
        let term = shared(filled(24));
        let mut d = Drag::new(&term);
        d.at(cell(10.0), &left_press());
        assert!(
            d.holds(),
            "a selection drag holds the view against new output"
        );
        let at = above(2.0);
        d.at(at, &move_to(at));
        d.at(at, &frame());
        let scrolled = d.offset();
        assert!(
            scrolled > 0,
            "the drag scrolled the history before it let go"
        );
        d.at(at, &left_release());
        let effect = d.at(at, &frame());
        assert_eq!(
            d.offset(),
            scrolled,
            "a frame after the release moves the view nowhere"
        );
        assert_eq!(
            effect,
            Effect::NONE,
            "and asks for no redraw: with the button let go there is no edge to scroll to"
        );
        assert!(!d.holds(), "and the view follows output again");
    }

    /// Letting go ends the hold the moment the release arrives - not merely by the time the next
    /// frame would have noticed (see [`Terminal::set_hold_view`]).
    #[test]
    fn releasing_ends_the_hold() {
        let term = shared(filled(24));
        let mut d = Drag::new(&term);
        d.at(cell(10.0), &left_press());
        assert!(
            d.holds(),
            "a selection drag holds the view against new output"
        );
        let at = above(2.0);
        d.at(at, &move_to(at));
        d.at(at, &frame());
        d.at(at, &left_release());
        assert!(
            !d.holds(),
            "the release itself ends the hold, before any frame is asked to"
        );
    }

    /// A step asks for its next tick by time only: the frame that carries the step draws the
    /// scrolled rows, and a next-frame request would merge ahead of the timed one and run the
    /// chain at the display's frame rate instead of every [`EDGE_SCROLL_TICK`] (see
    /// [`Effect::redraw_at`]).
    #[test]
    fn an_edge_step_asks_for_a_timed_redraw_not_the_next_frame() {
        let term = shared(filled(24));
        let mut d = Drag::new(&term);
        d.at(cell(10.0), &left_press());
        let at = above(2.0);
        d.at(at, &move_to(at));
        let now = Instant::now();
        let effect = d.at(at, &frame_at(now));
        assert!(
            !effect.redraw,
            "an edge step asks only for its next tick: the frame it arrives in already draws what scrolled"
        );
        assert_eq!(
            effect.redraw_at,
            Some(now + EDGE_SCROLL_TICK),
            "and asks for it exactly one tick after this frame"
        );
    }

    /// Frames arrive for their own reasons - output, other panes, several updates sharing one
    /// frame - so a step is taken only once the frame's instant reaches the one that scheduled
    /// it (see [`InputState::next_step`]); every other frame re-asks for that instant and moves
    /// nothing.
    #[test]
    fn edge_scroll_steps_at_most_once_per_tick() {
        let term = shared(filled(24));
        let mut d = Drag::new(&term);
        d.at(cell(10.0), &left_press());
        let at = above(2.0);
        d.at(at, &move_to(at));
        let now = Instant::now();
        d.at(at, &frame_at(now));
        let early = d.at(at, &frame_at(now));
        assert_eq!(
            d.offset(),
            3,
            "two frames at one instant scroll one step, not two"
        );
        assert_eq!(
            early,
            Effect {
                redraw_at: Some(now + EDGE_SCROLL_TICK),
                ..Effect::NONE
            },
            "the frame that came before the tick is due scrolls nothing and re-asks for that tick"
        );
        let later = d.at(at, &frame_at(now + EDGE_SCROLL_TICK));
        assert_eq!(
            d.offset(),
            6,
            "the frame at the due instant scrolls the next step"
        );
        assert!(
            later.redraw_at.is_some(),
            "and the chain goes on while the pointer is still past the edge"
        );
    }

    /// Output moves text under a still pointer, and the emulator rotates its own selection with
    /// it - the widget's local anchor has to rotate too, or rebuilding the selection at the next
    /// move starts from someone else's line (see [`StablePoint`]).
    #[test]
    fn the_selection_anchor_stays_on_its_text_while_output_arrives() {
        let term = shared(filled(24));
        let mut d = Drag::new(&term);
        // The press lands three rows into the screen buffer: `line 180` of the filled grid.
        d.at(cell(3.0), &left_press());
        assert!(
            d.holds(),
            "the press holds the view, so the rows in view keep their text"
        );
        term.lock()
            .feed(b"line 200\r\nline 201\r\nline 202\r\nline 203\r\nline 204\r\n");
        d.at(cell(6.0), &move_to(cell(6.0)));
        let t = term.lock();
        let selected = t.selection().expect("the drag is still selecting").text(&t);
        assert!(
            selected.starts_with("line 180"),
            "the selection still starts on the line the press landed on, not the line output slid under it: {selected:?}"
        );
    }

    /// A window that stops being focused may never see the release of the button it was holding:
    /// the drag, its hold, and the tick it armed must all end there (see [`InputState::next_step`]).
    #[test]
    fn losing_focus_mid_drag_ends_the_hold_and_the_edge_scroll() {
        let term = shared(filled(24));
        let mut d = Drag::new(&term);
        d.at(cell(10.0), &left_press());
        let at = above(2.0);
        d.at(at, &move_to(at));
        d.at(at, &frame());
        let scrolled = d.offset();
        assert!(scrolled > 0, "the drag was scrolling when focus was lost");
        assert!(d.holds(), "and the view was pinned under it");
        d.at(at, &Event::Window(iced::window::Event::Unfocused));
        assert!(
            !d.holds(),
            "losing the window lets go of the view the moment it loses focus"
        );
        let effect = d.at(at, &frame());
        assert_eq!(
            d.offset(),
            scrolled,
            "a frame after the lost focus scrolls nothing"
        );
        assert_eq!(
            effect,
            Effect::NONE,
            "and asks for no further step: nobody is holding the button"
        );
    }

    /// The spec's stop condition "the pointer comes back inside": the tick chain ends with the
    /// edge, even though the drag (and its hold) goes on.
    #[test]
    fn moving_back_inside_stops_edge_scrolling() {
        let term = shared(filled(24));
        let mut d = Drag::new(&term);
        d.at(cell(10.0), &left_press());
        let at = above(2.0);
        d.at(at, &move_to(at));
        d.at(at, &frame());
        let scrolled = d.offset();
        assert!(
            scrolled > 0,
            "the drag past the top edge had started scrolling"
        );
        let inside = cell(8.0);
        d.at(inside, &move_to(inside));
        let effect = d.at(inside, &frame());
        assert_eq!(
            d.offset(),
            scrolled,
            "moving back inside the pane stops the history from scrolling"
        );
        assert_eq!(effect, Effect::NONE, "and no further step is asked for");
        assert!(
            d.holds(),
            "the drag still holds the view while the button is down"
        );
    }

    /// A press on the alternate screen selects (programs there want copy too) but can pin nothing:
    /// there is no scrollback to hold still (see [`Terminal::set_hold_view`]).
    #[test]
    fn a_press_on_the_alternate_screen_sets_no_hold() {
        let mut t = filled(24);
        t.feed(b"\x1b[?1049h");
        let term = shared(t);
        let mut d = Drag::new(&term);
        d.at(cell(10.0), &left_press());
        assert!(
            !d.holds(),
            "a screen without scrollback has nothing a press could hold still"
        );
    }

    /// A step scrolls by how far the pointer is out when it runs, not when the edge was crossed:
    /// the edge follows the pointer the way the selection does (see [`Edge`]).
    #[test]
    fn edge_scroll_speeds_up_as_the_pointer_moves_further_out() {
        let term = shared(filled(24));
        let mut d = Drag::new(&term);
        d.at(cell(10.0), &left_press());
        // A hair past the top edge: one line a step.
        let at = above(0.1);
        d.at(at, &move_to(at));
        let now = Instant::now();
        d.at(at, &frame_at(now));
        assert_eq!(
            d.offset(),
            1,
            "a pointer one cell height's fraction past the edge scrolls one line a step"
        );
        // Five cell heights out: six lines for the next step, however timid the start was.
        let far = above(5.0);
        d.at(far, &move_to(far));
        d.at(far, &frame_at(now + EDGE_SCROLL_TICK));
        assert_eq!(
            d.offset(),
            7,
            "the step after the pointer moves five cells further out scrolls six lines, not the step the crossing distance started at"
        );
    }

    /// A stable anchor names a line of the grid the drag started on, and the hold pins that
    /// grid's rows: when a program swaps the screen under a drag, the drag ends - at the move
    /// that notices, and at the next frame if no move comes first (see [`InputState::took_over`],
    /// [`stable_at`]).
    #[test]
    fn switching_screens_mid_drag_ends_the_drag() {
        let term = shared(filled(24));
        let mut d = Drag::new(&term);
        d.at(cell(10.0), &left_press());
        let from = cell(12.0);
        d.at(from, &move_to(from));
        assert!(
            d.st.drag.is_some() && d.holds(),
            "the drag inside the pane is live and holds its view against new output"
        );
        // A program takes the alternate screen. The anchor's line numbers and the pinned rows
        // belong to the grid that was replaced, so the drag is over. The move that follows is
        // the only witness: no frame runs between it and the switch.
        term.lock().feed(b"\x1b[?1049h");
        let to = cell(14.0);
        d.at(to, &move_to(to));
        assert!(
            d.st.drag.is_none(),
            "a move after the screen switch finds no drag: the switch ended it"
        );
        assert!(
            !d.holds() && d.st.edge.is_none() && d.st.next_step.is_none(),
            "and the switch let go of the view and disarmed the edge chain with it"
        );
        let effect = d.at(to, &frame());
        assert_eq!(
            effect,
            Effect::NONE,
            "a frame after the drag the switch ended asks for no step"
        );

        // The frame alone, with no move in between: a drag whose pointer holds still over the
        // pane must end at the next frame of its own accord.
        let term = shared(filled(24));
        let mut d = Drag::new(&term);
        d.at(cell(10.0), &left_press());
        let at = cell(12.0);
        d.at(at, &move_to(at));
        term.lock().feed(b"\x1b[?1049h");
        let effect = d.at(at, &frame());
        assert_eq!(
            effect,
            Effect::NONE,
            "a frame right after a screen switch asks for no step"
        );
        assert!(
            d.st.drag.is_none() && !d.holds(),
            "and the frame ends the drag the switch stranded, letting go of the view"
        );
    }

    /// A shrink cuts rows off the bottom (when the program's cursor sits above the cut): a drag
    /// anchored below it names a line no longer in the grid, and [`Terminal::grid_line`] reports
    /// that with the same `None` a line scrolled out of the top gets. The selection must stop at
    /// the last row, not swing to the oldest history line (see [`anchor_point`]).
    #[test]
    fn a_lost_anchor_below_the_screen_clamps_to_the_bottom() {
        let mut t = filled(24);
        // The emulator drops rows the program's cursor has passed; at the very bottom it keeps
        // the newest rows instead and rotates the top ones into history, so park the cursor up
        // the screen first, as any program redrawing itself does.
        t.feed(b"\x1b[H");
        let term = shared(t);
        let mut d = Drag::new(&term);
        // Press on the last row - the blank one a filled pane ends with - then the pane shrinks
        // mid-drag: its four bottom rows, the anchor's among them, are cut.
        d.at(cell(23.0), &left_press());
        term.lock().resize(GridSize {
            cols: 40,
            rows: 20,
            cell_width: 8.0,
            cell_height: 16.0,
            scale: 1.0,
        });
        let at = cell(10.0);
        d.at(at, &move_to(at));
        assert_eq!(
            d.selection(),
            (
                Point::new(Line(10), Column(0)),
                Point::new(Line(19), Column(0))
            ),
            "the anchor whose row shrank away reaches to the last row the pane shows, not down into the whole history"
        );
    }

    #[test]
    fn edge_scroll_stops_at_the_oldest_line() {
        // A 40x24 pane whose scrollback holds exactly two lines.
        let size = GridSize {
            cols: 40,
            rows: 24,
            cell_width: 8.0,
            cell_height: 16.0,
            scale: 1.0,
        };
        let mut t = Terminal::new(size, 2);
        for i in 0..200 {
            t.feed(format!("line {i}\r\n").as_bytes());
        }
        assert_eq!(t.history_len(), 2, "the pane holds two history lines");
        let term = shared(t);
        let mut d = Drag::new(&term);
        d.at(cell(10.0), &left_press());
        let at = above(2.0);
        d.at(at, &move_to(at));
        // The pointer is far enough out to want three lines, but only two exist.
        let now = Instant::now();
        let effect = d.at(at, &frame_at(now));
        assert_eq!(
            d.offset(),
            2,
            "the drag scrolled to the oldest line the pane holds, and no further"
        );
        assert!(
            effect.redraw_at.is_some(),
            "the view moved, so one more step is asked for"
        );
        let stuck = d.at(at, &frame_at(now + EDGE_SCROLL_TICK));
        assert_eq!(
            stuck,
            Effect::NONE,
            "the step that cannot move anything asks for no further redraw: the loop ends at the top of the history"
        );
    }

    #[test]
    fn mouse_reporting_drags_never_edge_scroll() {
        // A program asked for the mouse from the start: it paints the alternate screen and scrolls
        // itself, so its press is reported, its drags are reported, and the pane neither scrolls
        // nor holds its view.
        let mut t = filled(24);
        t.feed(b"\x1b[?1000h\x1b[?1003h\x1b[?1006h");
        let term = shared(t);
        // A hold from a drag made before the program asked for the mouse: the reporting press
        // must clear it, not just decline to set one.
        term.lock().set_hold_view(true);
        let mut st = InputState::default();
        let mut clip = TestClipboard::default();
        let mut out = Vec::new();
        let inside = cell(10.0);
        let press = st.handle(
            &ctx_at(&term, inside, RightClick::CopyOrMenu),
            &left_press(),
            &mut clip,
            &mut out,
        );
        assert!(
            !term.lock().hold_view(),
            "a press the program asked for never holds the view"
        );
        assert!(
            !press.redraw,
            "a press the program takes does not redraw the pane"
        );
        let at = above(2.0);
        st.handle(
            &ctx_at(&term, at, RightClick::CopyOrMenu),
            &move_to(at),
            &mut clip,
            &mut out,
        );
        let effect = st.handle(
            &ctx_at(&term, at, RightClick::CopyOrMenu),
            &frame(),
            &mut clip,
            &mut out,
        );
        assert_eq!(
            inputs(out),
            vec![b"\x1b[<0;1;11M".to_vec(), b"\x1b[<32;6;1M".to_vec()],
            "the program gets the press and the drag it asked for"
        );
        assert_eq!(
            offset(&term.lock()),
            0,
            "a drag the program asked for never scrolls the history"
        );
        assert_eq!(
            effect,
            Effect::NONE,
            "and a frame during it asks for nothing"
        );

        // The program asks for the mouse while a local drag is already held over the top edge: the
        // frame now reports nothing, scrolls nothing, and lets the view follow output again.
        let term = shared(filled(24));
        let mut d = Drag::new(&term);
        d.at(cell(10.0), &left_press());
        let at = above(2.0);
        d.at(at, &move_to(at));
        d.at(at, &frame());
        assert!(
            d.offset() > 0 && d.holds(),
            "the drag scrolled and held while the program still did not have the mouse"
        );
        term.lock().feed(b"\x1b[?1000h\x1b[?1006h");
        let stuck = d.at(at, &frame());
        assert_eq!(
            stuck,
            Effect::NONE,
            "a frame after the program took the mouse asks for nothing"
        );
        assert_eq!(
            d.offset(),
            3,
            "and scrolls nothing more: the program scrolls itself"
        );
        assert!(
            !d.holds(),
            "a program holding the mouse gets the view: new output moves it again"
        );

        // A drag inside the pane, no edge ever set: the frame notices the mode change too, or
        // the view would stay pinned under a program that now scrolls itself.
        let term = shared(filled(24));
        let mut d = Drag::new(&term);
        d.at(cell(10.0), &left_press());
        let inside = cell(12.0);
        d.at(inside, &move_to(inside));
        assert!(
            d.holds(),
            "the drag inside the pane holds its view against new output"
        );
        term.lock().feed(b"\x1b[?1000h\x1b[?1006h");
        let effect = d.at(inside, &frame());
        assert_eq!(
            effect,
            Effect::NONE,
            "a frame after a drag inside the pane hands the mouse over asks for nothing"
        );
        assert!(
            !d.holds(),
            "a program taking the mouse mid-drag gets the view back even when the drag never crossed an edge"
        );
    }

    fn thumb_point() -> iced::Point {
        iced::Point::new(325.0, 380.0)
    }

    fn track_top() -> iced::Point {
        iced::Point::new(325.0, 22.0)
    }

    fn track_bottom() -> iced::Point {
        iced::Point::new(325.0, 400.0)
    }

    #[test]
    fn dragging_the_thumb_scrolls_the_history() {
        let term = shared(filled(24));
        let mut d = Drag::new(&term);
        let thumb = thumb_point();
        d.at(thumb, &move_to(thumb));
        d.at(thumb, &left_press());
        let top = track_top();
        d.at(top, &move_to(top));
        let history = feathercritty::grid::Dimensions::history_size(term.lock().term().grid());
        assert_eq!(d.offset(), history);
        let bottom = track_bottom();
        d.at(bottom, &move_to(bottom));
        assert_eq!(d.offset(), 0);
    }

    #[test]
    fn releasing_the_thumb_ends_the_drag() {
        let term = shared(filled(24));
        let mut d = Drag::new(&term);
        let thumb = thumb_point();
        d.at(thumb, &move_to(thumb));
        d.at(thumb, &left_press());
        let top = track_top();
        d.at(top, &move_to(top));
        let scrolled = d.offset();
        d.at(top, &left_release());
        let bottom = track_bottom();
        d.at(bottom, &move_to(bottom));
        assert_eq!(d.offset(), scrolled);
    }

    #[test]
    fn a_thumb_drag_follows_the_pointer_outside_the_pane() {
        let term = shared(filled(24));
        let mut d = Drag::new(&term);
        let thumb = thumb_point();
        d.at(thumb, &move_to(thumb));
        d.at(thumb, &left_press());
        let outside = iced::Point::new(500.0, -100.0);
        d.at(outside, &move_to(outside));
        let history = feathercritty::grid::Dimensions::history_size(term.lock().term().grid());
        assert_eq!(d.offset(), history);
        let outside = iced::Point::new(500.0, 500.0);
        d.at(outside, &move_to(outside));
        assert_eq!(d.offset(), 0);
    }

    #[test]
    fn a_press_on_the_track_pages_towards_the_pointer() {
        let term = shared(filled(24));
        let mut d = Drag::new(&term);
        let above = iced::Point::new(325.0, 120.0);
        d.at(above, &move_to(above));
        d.at(above, &left_press());
        assert_eq!(d.offset(), 23);
        let below = iced::Point::new(325.0, 390.0);
        d.at(below, &move_to(below));
        d.at(below, &left_press());
        assert_eq!(d.offset(), 0);
    }

    #[test]
    fn a_bar_press_selects_nothing_and_reports_nothing() {
        fn check(reporting: bool) {
            let mut t = filled(24);
            if reporting {
                t.feed(b"\x1b[?1000h");
            }
            let term = shared(t);
            select_first_word(&term);
            let before = term.lock().selection().unwrap().bounds();
            let mut st = InputState::default();
            let mut clip = TestClipboard::default();
            let mut out = Vec::new();
            let at = thumb_point();
            let effect = st.handle(
                &ctx_at(&term, at, RightClick::CopyOrMenu),
                &left_press(),
                &mut clip,
                &mut out,
            );
            assert_eq!(effect, Effect::REDRAW);
            assert!(out.is_empty());
            assert_eq!(term.lock().selection().unwrap().bounds(), before);
            assert!(!term.lock().hold_view());
            assert!(st.last_click.is_none());
        }
        check(false);
        check(true);
    }

    #[test]
    fn no_bar_on_the_alternate_screen() {
        let mut t = filled(24);
        t.feed(b"\x1b[?1049h");
        let term = shared(t);
        let mut d = Drag::new(&term);
        let at = thumb_point();
        d.at(at, &left_press());
        assert!(d.st.drag.is_some());
        assert_eq!(d.offset(), 0);
    }

    #[test]
    fn a_pane_without_history_gives_the_press_to_selection() {
        let term = shared(Terminal::new(
            GridSize {
                cols: 40,
                rows: 24,
                cell_width: 8.0,
                cell_height: 16.0,
                scale: 1.0,
            },
            1000,
        ));
        let mut d = Drag::new(&term);
        let at = thumb_point();
        d.at(at, &left_press());
        assert!(d.st.drag.is_some());
        assert_eq!(d.offset(), 0);
    }

    #[test]
    fn losing_focus_ends_a_thumb_drag() {
        let term = shared(filled(24));
        let mut d = Drag::new(&term);
        let thumb = thumb_point();
        d.at(thumb, &move_to(thumb));
        d.at(thumb, &left_press());
        let top = track_top();
        d.at(top, &move_to(top));
        let scrolled = d.offset();
        d.at(top, &Event::Window(iced::window::Event::Unfocused));
        let bottom = track_bottom();
        d.at(bottom, &move_to(bottom));
        assert_eq!(d.offset(), scrolled);
    }

    #[test]
    fn releasing_the_thumb_redraws() {
        let term = shared(filled(24));
        let mut d = Drag::new(&term);
        let thumb = thumb_point();
        d.at(thumb, &move_to(thumb));
        d.at(thumb, &left_press());
        let outside = iced::Point::new(500.0, 500.0);
        let effect = d.at(outside, &left_release());
        assert!(effect.redraw && effect.capture);
        assert!(!d.st.over_pane());
        assert!(!d.st.over_bar());
        assert_eq!(d.offset(), 0);
    }

    #[test]
    fn a_pointer_elsewhere_changes_nothing() {
        let term = shared(filled(24));
        let mut d = Drag::new(&term);
        let outside = iced::Point::new(500.0, 500.0);
        let effect = d.at(outside, &move_to(outside));
        assert_eq!(effect, Effect::NONE);
        assert!(!d.st.over_pane() && !d.st.over_bar());

        let inside = cell(10.0);
        let effect = d.at(inside, &move_to(inside));
        assert!(effect.redraw);
        let inside = cell(11.0);
        let effect = d.at(inside, &move_to(inside));
        assert_eq!(effect, Effect::NONE);
        let effect = d.at(outside, &move_to(outside));
        assert!(effect.redraw);
    }

    #[test]
    fn pressing_the_thumb_does_not_move_it() {
        let probe = filled(24);
        let history = feathercritty::grid::Dimensions::history_size(probe.term().grid());
        let bar = scrollbar::layout(iced::Size::new(320.0, 384.0), 24, history, 0, 2.0).unwrap();
        let scroll_from_grab = |grab: f32| {
            let term = shared(filled(24));
            let at = iced::Point::new(
                10.0 + bar.thumb.x + bar.thumb.width / 2.0,
                20.0 + bar.thumb.y + grab,
            );
            let mut d = Drag::new(&term);
            d.at(at, &move_to(at));
            d.at(at, &left_press());
            d.at(at, &move_to(at));
            assert_eq!(d.offset(), 0);
            let up = iced::Point::new(at.x, at.y - 10.0);
            d.at(up, &move_to(up));
            d.offset()
        };
        let near_top = scroll_from_grab(1.0);
        let near_bottom = scroll_from_grab(bar.thumb.height - 1.0);
        assert!(near_top > 0);
        assert_eq!(near_top, near_bottom);
    }

    #[test]
    fn a_thumb_drag_ends_when_the_bar_goes_away() {
        let term = shared(filled(24));
        let mut d = Drag::new(&term);
        let thumb = thumb_point();
        d.at(thumb, &move_to(thumb));
        d.at(thumb, &left_press());
        term.lock().feed(b"\x1b[?1049h");
        let at = track_top();
        let effect = d.at(at, &move_to(at));
        assert!(!d.st.thumb_dragging());
        assert!(effect.redraw);
        let before = d.offset();
        let bottom = track_bottom();
        d.at(bottom, &move_to(bottom));
        assert_eq!(d.offset(), before);
    }

    #[test]
    fn without_a_margin_the_right_edge_selects() {
        let term = shared(filled(24));
        let at = thumb_point();
        let mut ctx = ctx_at(&term, at, RightClick::CopyOrMenu);
        ctx.scrollbar_margin = None;
        let mut st = InputState::default();
        let mut clip = TestClipboard::default();
        let mut out = Vec::new();
        st.handle(&ctx, &left_press(), &mut clip, &mut out);
        assert!(st.drag.is_some());
        assert!(!st.thumb_dragging());
        assert!(out.is_empty());
    }
}
