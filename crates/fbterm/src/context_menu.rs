//! The terminal's right-click menu: `Copy`, `Paste` and a close item at the pointer; and,
//! with the same layer, placement and keys, the tab menu (`tab_menu.rs`): `Copy password`
//! and `Close tab`.
//!
//! On macOS every right-click asks for this menu ([`TerminalOutput::ContextMenu`]) and keeps
//! the selection; `Copy` is enabled when there is one and copies it as the copy chord does,
//! leaving it selected. On Windows and Linux a right-click on a selection copies it without a
//! menu (the terminal widget does that, see [`fbterm_term::RightClick`]); with nothing
//! selected the widget asks for the menu, so `Copy` is shown disabled. `Paste` is the paste
//! chord's: the same clipboard read and the same bracketed-paste handling
//! ([`fbterm_term::paste_input`]). The menu closes on a choice,
//! Escape, a click outside it, the window losing focus or being resized. Only the user's own
//! right-click opens it; nothing a program in the terminal sends can.

use fbterm_config::keys::fixed_shortcuts;
use fbterm_term::TerminalOutput;
use iced::advanced::layout::{self, Layout};
use iced::advanced::widget::{Operation, Tree, Widget};
use iced::advanced::{Clipboard, Shell, overlay, renderer};
use iced::widget::{Space, button, column, container, opaque, row, text};
use iced::{
    Alignment, Border, Color, Element, Event, Length, Padding, Point, Rectangle, Shadow, Size,
    Task, Vector,
};
use iced::{keyboard, mouse, window};

use crate::app::{App, Message};
use crate::keys::Action;
use crate::layout::PaneId;
use crate::reconnect::Revive;
use crate::tabs::TabId;
use crate::theme::{Tokens, UI_FONT};
use crate::ui::MONO;

/// One entry of the menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MenuItem {
    Copy,
    Paste,
    /// The tab menu: put the rename field on the tab (terminal tabs only).
    RenameTab,
    /// The tab menu: the saved password of the tab's password SSH profile to the clipboard.
    CopyPassword,
    /// The tab menu: write the tab's focused pane's output to a file.
    LogOutput,
    /// The tab menu: end that log, shown instead of `LogOutput` while the pane is logging.
    StopLog,
    /// What the tab's close button does: the tab menu's item, and the terminal's menu's when the
    /// right-clicked pane is its tab's only one, because closing it closes the tab.
    CloseTab,
    /// The terminal's menu: close the right-clicked pane, keeping the tab and its other panes.
    ClosePane,
    /// The tab menu: dial the tab's dropped SSH panes again (and restart any exited local
    /// program beside them).
    Reconnect,
    /// The tab menu: start the tab's exited local programs again (no SSH pane dropped).
    Restart,
}

impl MenuItem {
    /// The tab menu's item for `revive`.
    pub(crate) fn revive(revive: Revive) -> Self {
        match revive {
            Revive::Reconnect => MenuItem::Reconnect,
            Revive::Restart => MenuItem::Restart,
        }
    }

    /// The item that closes a pane of a tab with `panes` panes: `Close tab` when it is the only
    /// one, because closing it closes the tab, `Close pane` while the tab has others.
    fn close_for(panes: usize) -> Self {
        if panes > 1 {
            MenuItem::ClosePane
        } else {
            MenuItem::CloseTab
        }
    }

    pub(crate) fn title(self) -> &'static str {
        match self {
            MenuItem::Copy => "Copy",
            MenuItem::Paste => "Paste",
            MenuItem::RenameTab => "Rename tab",
            MenuItem::CopyPassword => "Copy password",
            MenuItem::LogOutput => "Log output to file\u{2026}",
            MenuItem::StopLog => crate::output_log::STOP_LABEL,
            MenuItem::CloseTab => "Close tab",
            MenuItem::ClosePane => "Close pane",
            MenuItem::Reconnect => Revive::Reconnect.title(),
            MenuItem::Restart => Revive::Restart.title(),
        }
    }

    /// The chord of `Copy` and `Paste`, from the fixed shortcuts (never a hardcoded label).
    fn fixed_chord_label(self) -> Option<String> {
        if !matches!(self, MenuItem::Copy | MenuItem::Paste) {
            return None;
        }
        let mac = cfg!(target_os = "macos");
        fixed_shortcuts(mac)
            .into_iter()
            .find(|f| f.title == self.title())
            .map(|f| f.chord.label(mac))
    }
}

/// What a menu acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MenuTarget {
    /// The terminal's menu, over this pane.
    Pane(PaneId),
    /// The tab menu, for this tab.
    Tab(TabId),
}

/// The open menu: over which window, acting on what, where the right-click was, its items
/// with whether each can be chosen, and which item the keyboard is on.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ContextMenu {
    pub window: window::Id,
    pub target: MenuTarget,
    /// The pointer when the menu opened, in the window's logical pixels.
    pub at: Point,
    /// The items in order, each with whether it can be chosen.
    pub items: Vec<(MenuItem, bool)>,
    pub selected: MenuItem,
    /// The chord shown beside an item: given by the opener, for the items whose action the key
    /// would do on this very target (the tab menu's chords act on the active tab, the pane
    /// menu's on the pane it focused).
    chords: Vec<(MenuItem, String)>,
}

impl ContextMenu {
    /// The terminal's menu over `pane`: `Copy` (enabled with a selection, `can_copy`), `Paste`,
    /// then `close`, what the opener picked for that pane's tab ([`MenuItem::close_for`]);
    /// `chords` are shown beside those items (see [`App::open_context_menu`] for which one).
    /// The keyboard starts on `Copy` when it is enabled, else `Paste`.
    pub fn for_pane(
        window: window::Id,
        pane: PaneId,
        at: Point,
        can_copy: bool,
        close: MenuItem,
        chords: Vec<(MenuItem, String)>,
    ) -> Self {
        let mut menu = Self::build(
            window,
            MenuTarget::Pane(pane),
            at,
            vec![
                (MenuItem::Copy, can_copy),
                (MenuItem::Paste, true),
                (close, true),
            ],
        );
        menu.chords = chords;
        menu
    }

    /// The tab menu for `tab`: `Reconnect` or `Restart` when a pane's session ended
    /// (`revive`), `Rename tab` for a terminal tab (`rename`), `Copy password` when the tab
    /// is a password SSH profile's (`password`), the log item when it has a pane that could
    /// log (`log`: the stop when the focused one is logging; `None` for a page tab), then
    /// `Close tab`; `chords` are shown beside those items (see [`App::open_tab_menu`] for
    /// which ones).
    #[allow(clippy::too_many_arguments)] // everything the opener worked out about the tab
    pub fn for_tab(
        window: window::Id,
        tab: TabId,
        at: Point,
        revive: Option<Revive>,
        rename: bool,
        password: bool,
        log: Option<bool>,
        chords: Vec<(MenuItem, String)>,
    ) -> Self {
        let mut items = Vec::new();
        if let Some(revive) = revive {
            items.push((MenuItem::revive(revive), true));
        }
        if rename {
            items.push((MenuItem::RenameTab, true));
        }
        if password {
            items.push((MenuItem::CopyPassword, true));
        }
        if let Some(log) = log {
            items.push((
                if log {
                    MenuItem::StopLog
                } else {
                    MenuItem::LogOutput
                },
                true,
            ));
        }
        items.push((MenuItem::CloseTab, true));
        let mut menu = Self::build(window, MenuTarget::Tab(tab), at, items);
        menu.chords = chords;
        menu
    }

    /// The chord label shown beside `item`: the fixed one for `Copy` and `Paste`, else the
    /// one the opener gave.
    pub fn chord_label(&self, item: MenuItem) -> Option<String> {
        item.fixed_chord_label().or_else(|| {
            self.chords
                .iter()
                .find(|(i, _)| *i == item)
                .map(|(_, label)| label.clone())
        })
    }

    fn build(
        window: window::Id,
        target: MenuTarget,
        at: Point,
        items: Vec<(MenuItem, bool)>,
    ) -> Self {
        let selected = items
            .iter()
            .find(|(_, enabled)| *enabled)
            .or(items.first())
            .map(|(item, _)| *item)
            .expect("a menu has at least one item");
        Self {
            window,
            target,
            at,
            items,
            selected,
            chords: Vec::new(),
        }
    }

    /// Whether `item` is in the menu and can be chosen.
    pub fn enabled(&self, item: MenuItem) -> bool {
        self.items.iter().any(|(i, e)| *i == item && *e)
    }

    /// Move the keyboard's item by `step` over the enabled items, wrapping around.
    fn step(&mut self, step: isize) {
        let enabled: Vec<MenuItem> = self
            .items
            .iter()
            .filter(|(_, e)| *e)
            .map(|(i, _)| *i)
            .collect();
        let Some(here) = enabled.iter().position(|i| *i == self.selected) else {
            return;
        };
        let n = enabled.len() as isize;
        self.selected = enabled[(here as isize + step).rem_euclid(n) as usize];
    }
}

#[derive(Debug, Clone)]
pub(crate) enum MenuMsg {
    Up,
    Down,
    /// Enter: the keyboard's item.
    Submit,
    Choose(MenuItem),
    Close,
    /// The clipboard was read for the menu's `Paste` into this pane.
    Pasted(PaneId, Option<String>),
}

/// The menu message a key means while the menu is up (other keys do nothing).
pub(crate) fn menu_key(key: &keyboard::Key) -> Option<MenuMsg> {
    use keyboard::key::Named;
    match key {
        keyboard::Key::Named(Named::ArrowUp) => Some(MenuMsg::Up),
        keyboard::Key::Named(Named::ArrowDown) => Some(MenuMsg::Down),
        keyboard::Key::Named(Named::Enter) => Some(MenuMsg::Submit),
        keyboard::Key::Named(Named::Escape) => Some(MenuMsg::Close),
        _ => None,
    }
}

/// Width of the menu.
const MENU_WIDTH: f32 = 196.0;
/// Height of one item.
const ITEM_HEIGHT: f32 = 28.0;
/// Space between the menu's edge and its items.
const MENU_PADDING: f32 = 4.0;

fn menu_size(items: usize) -> Size {
    Size::new(MENU_WIDTH, ITEM_HEIGHT * items as f32 + 2.0 * MENU_PADDING)
}

/// Where a menu of `size` opened at `at` goes in a window of `window` (if known): its top-left
/// corner at the pointer, flipped to the pointer's other side where it would leave the window,
/// and never above or left of the window's edge.
pub(crate) fn menu_origin(at: Point, size: Size, window: Option<Size>) -> Point {
    let fit = |at: f32, len: f32, room: Option<f32>| -> f32 {
        let pos = match room {
            Some(room) if at + len > room => at - len,
            _ => at,
        };
        pos.max(0.0)
    };
    Point::new(
        fit(at.x, size.width, window.map(|w| w.width)),
        fit(at.y, size.height, window.map(|w| w.height)),
    )
}

impl App {
    /// The widget asked for the menu: open it at the pointer (again, at the new point, when
    /// it was already open), `Copy` enabled when `can_copy`, and focus the right-clicked pane, so the menu's Paste and the
    /// paste chord go to the same pane. Not while the palette, the find-in-all-tabs box or a
    /// dialog is up in that window: their backdrops let a right-click through to the terminal.
    ///
    /// The close item shows the close action's chord: the menu focused the pane, so the key
    /// closes the same pane (and the tab with it when it was the tab's last pane).
    pub(crate) fn open_context_menu(
        &mut self,
        wid: window::Id,
        pane: PaneId,
        at: Point,
        can_copy: bool,
    ) -> Task<Message> {
        if self.menu_covered(wid) {
            return Task::none();
        }
        let panes = self
            .windows
            .get(&wid)
            .map(|w| w.locate(pane).map_or(1, |(t, _)| w.tabs[t].panes.len()))
            .unwrap_or(1);
        let close = MenuItem::close_for(panes);
        let chords = self
            .bindings
            .label(Action::CloseTab)
            .into_iter()
            .map(|label| (close, label))
            .collect();
        self.context_menu = Some(ContextMenu::for_pane(
            wid, pane, at, can_copy, close, chords,
        ));
        self.focus_pane(wid, pane)
    }

    /// No menu opens over `wid` while the palette, the find-in-all-tabs box, a dialog or the
    /// main password dialog covers it (their backdrops let a right-click through), or when
    /// it is no terminal window.
    pub(crate) fn menu_covered(&self, wid: window::Id) -> bool {
        self.palettes.contains_key(&wid)
            || self.find_box.as_ref().is_some_and(|f| f.window == wid)
            || self.prompts.front(wid).is_some()
            || self.vault.dialog.as_ref().is_some_and(|d| d.window == wid)
            || !self.windows.contains_key(&wid)
    }

    /// Close the menu once its target is gone: the terminal's menu when its pane is no longer
    /// shown (closed, its tab closed or another tab selected), so its Paste never has nowhere
    /// to go; the tab menu when its tab left the window.
    pub(crate) fn sync_context_menu(&mut self) {
        let Some(menu) = &self.context_menu else {
            return;
        };
        let w = self.windows.get(&menu.window);
        let shown = match menu.target {
            MenuTarget::Pane(pane) => w
                .and_then(|w| w.active_tab())
                .is_some_and(|t| t.visible_panes().contains(&pane)),
            MenuTarget::Tab(tab) => w.is_some_and(|w| w.tabs.iter().any(|t| t.id == tab)),
        };
        if !shown {
            self.context_menu = None;
        }
    }

    /// Close the menu if it is open over `wid`.
    pub(crate) fn close_context_menu(&mut self, wid: window::Id) {
        if self.context_menu.as_ref().is_some_and(|m| m.window == wid) {
            self.context_menu = None;
        }
    }

    pub(crate) fn context_menu_msg(&mut self, wid: window::Id, msg: MenuMsg) -> Task<Message> {
        if let MenuMsg::Pasted(pane, text) = msg {
            return self.menu_paste(wid, pane, text);
        }
        let Some(menu) = self.context_menu.as_mut().filter(|m| m.window == wid) else {
            return Task::none();
        };
        let item = match msg {
            MenuMsg::Up => {
                menu.step(-1);
                return Task::none();
            }
            MenuMsg::Down => {
                menu.step(1);
                return Task::none();
            }
            MenuMsg::Submit => menu.selected,
            MenuMsg::Choose(item) => item,
            MenuMsg::Close | MenuMsg::Pasted(..) => {
                self.context_menu = None;
                return Task::none();
            }
        };
        let (target, enabled) = (menu.target, menu.enabled(item));
        self.context_menu = None;
        if !enabled {
            return Task::none();
        }
        match (item, target) {
            (MenuItem::Paste, MenuTarget::Pane(pane)) => iced::clipboard::read()
                .map(move |text| Message::ContextMenu(wid, MenuMsg::Pasted(pane, text))),
            (MenuItem::Copy, MenuTarget::Pane(pane)) => self.menu_copy(wid, pane),
            (MenuItem::CloseTab | MenuItem::ClosePane, MenuTarget::Pane(pane)) => {
                self.close_pane_asking(wid, pane)
            }
            (MenuItem::CloseTab, MenuTarget::Tab(tab)) => {
                let index = self
                    .windows
                    .get(&wid)
                    .and_then(|w| w.tabs.iter().position(|t| t.id == tab));
                match index {
                    Some(index) => self.close_tab_asking(wid, index),
                    None => Task::none(),
                }
            }
            (MenuItem::CopyPassword, MenuTarget::Tab(tab)) => self.copy_password(wid, tab),
            (MenuItem::LogOutput | MenuItem::StopLog, MenuTarget::Tab(tab)) => {
                // The menu acts on its own tab, which may be a background one: the item
                // toggles that tab's focused pane.
                let Some(pane) = self
                    .windows
                    .get(&wid)
                    .and_then(|w| w.tabs.iter().find(|t| t.id == tab))
                    .map(|t| t.focused_pane().id)
                else {
                    return Task::none();
                };
                self.toggle_log(Some(wid), Some(pane))
            }
            (MenuItem::RenameTab, MenuTarget::Tab(tab)) => self.start_rename(wid, tab),
            (MenuItem::Reconnect | MenuItem::Restart, MenuTarget::Tab(tab)) => {
                self.revive_tab(wid, tab)
            }
            _ => Task::none(),
        }
    }

    /// The text selected in `pane`, if any (what the copy chord would copy).
    fn selected_text(&self, wid: window::Id, pane: PaneId) -> Option<String> {
        let w = self.windows.get(&wid)?;
        let (t, p) = w.locate(pane)?;
        let terminal = w.tabs[t].panes.get(p)?.terminal()?;
        let term = terminal.lock();
        term.selection()
            .map(|s| s.text(&term))
            .filter(|t| !t.is_empty())
    }

    /// The menu's `Copy`: what the copy chord does, the selection put on the clipboard and
    /// reported as the widget reports it ([`TerminalOutput::Copy`]). The selection stays.
    fn menu_copy(&mut self, wid: window::Id, pane: PaneId) -> Task<Message> {
        let Some(text) = self.selected_text(wid, pane) else {
            return Task::none();
        };
        let copied = self.terminal_output(wid, pane, TerminalOutput::Copy(text.clone()));
        Task::batch([iced::clipboard::write(text), copied])
    }

    /// The menu's `Paste`: what the paste chord sends, sent the way typing is.
    fn menu_paste(&mut self, wid: window::Id, pane: PaneId, text: Option<String>) -> Task<Message> {
        let Some(text) = text.filter(|t| !t.is_empty()) else {
            return Task::none();
        };
        let terminal = self.windows.get(&wid).and_then(|w| {
            let (t, p) = w.locate(pane)?;
            w.tabs[t].panes.get(p)?.terminal().cloned()
        });
        let Some(terminal) = terminal else {
            return Task::none();
        };
        let bytes = fbterm_term::paste_input(&mut terminal.lock(), &text);
        self.terminal_output(wid, pane, TerminalOutput::Input(bytes))
    }
}

/// The menu over window `window`, which is `size` (logical pixels) when known: a clear layer
/// over the whole window (a click on it closes the menu) holding the menu at the pointer.
pub(crate) fn view<'a>(
    t: &'static Tokens,
    window: window::Id,
    menu: &ContextMenu,
    size: Option<Size>,
) -> Element<'a, Message> {
    let msg = move |m| Message::ContextMenu(window, m);
    let mut items = column![];
    for &(item, enabled) in &menu.items {
        let chord = menu.chord_label(item);
        items = items.push(item_view(
            t,
            window,
            item,
            enabled,
            item == menu.selected,
            chord,
        ));
    }
    let card = container(items)
        .width(MENU_WIDTH)
        .padding(MENU_PADDING)
        .style(move |_| container::Style {
            background: Some(t.raised.into()),
            border: Border {
                color: t.border,
                width: 1.0,
                radius: 8.0.into(),
            },
            shadow: Shadow {
                color: Color::from_rgba(0.0, 0.0, 0.0, 0.35),
                offset: Vector::new(0.0, 6.0),
                blur_radius: 16.0,
            },
            ..container::Style::default()
        });
    let origin = menu_origin(menu.at, menu_size(menu.items.len()), size);
    let layer = container(opaque(card))
        .width(Length::Fill)
        .height(Length::Fill)
        .padding(Padding {
            top: origin.y,
            left: origin.x,
            ..Padding::ZERO
        });
    Element::new(Layer {
        content: layer.into(),
        close: msg(MenuMsg::Close),
    })
}

/// The clear layer over the window while the menu is open. Outside the menu a press closes
/// it, and only a right-click goes on to the terminal beneath, which then copies a selection
/// there (Windows and Linux) or opens the menu again at the new point (the same right-click
/// rules). The wheel,
/// pointer moves and other presses stop here, so the terminal neither scrolls, hovers nor
/// reports them to its program while the menu is up.
struct Layer<'a> {
    content: Element<'a, Message>,
    close: Message,
}

impl Widget<Message, iced::Theme, iced::Renderer> for Layer<'_> {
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
        if shell.is_event_captured() {
            return;
        }
        match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)) => {
                shell.publish(self.close.clone());
            }
            Event::Mouse(mouse::Event::ButtonPressed(_)) => {
                shell.publish(self.close.clone());
                shell.capture_event();
            }
            Event::Mouse(_) | Event::Touch(_) => shell.capture_event(),
            _ => {}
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

fn item_view<'a>(
    t: &'static Tokens,
    window: window::Id,
    item: MenuItem,
    enabled: bool,
    selected: bool,
    chord: Option<String>,
) -> Element<'a, Message> {
    let color = if enabled { t.text } else { t.text_muted };
    let mut line = row![
        text(item.title()).font(UI_FONT).size(13).color(color),
        Space::new().width(Length::Fill),
    ]
    .height(Length::Fill)
    .align_y(Alignment::Center);
    if let Some(chord) = chord {
        line = line.push(text(chord).font(MONO).size(11.5).color(t.text_muted));
    }
    button(line)
        .on_press_maybe(enabled.then(|| Message::ContextMenu(window, MenuMsg::Choose(item))))
        .width(Length::Fill)
        .height(ITEM_HEIGHT)
        .padding(Padding::from([0.0, 10.0]))
        .style(move |_, status| {
            let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
            button::Style {
                background: ((hovered || selected) && enabled).then(|| t.hover.into()),
                text_color: color,
                border: Border {
                    radius: 6.0.into(),
                    ..Border::default()
                },
                ..button::Style::default()
            }
        })
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use fbterm_config::{Paths, ProfileId};

    use crate::tabs::{Pane, Tab, WindowState};

    #[test]
    fn the_menu_opens_at_the_pointer_and_stays_inside_the_window() {
        let size = Size::new(196.0, 64.0);
        let window = Some(Size::new(800.0, 600.0));
        let at = |x, y| menu_origin(Point::new(x, y), size, window);
        assert_eq!(at(100.0, 200.0), Point::new(100.0, 200.0));
        // Near the right or bottom edge it opens to the pointer's other side.
        assert_eq!(at(700.0, 200.0), Point::new(504.0, 200.0));
        assert_eq!(at(100.0, 580.0), Point::new(100.0, 516.0));
        // A window smaller than the menu: pinned to its top-left corner.
        let tiny = Some(Size::new(150.0, 50.0));
        assert_eq!(
            menu_origin(Point::new(100.0, 40.0), size, tiny),
            Point::ORIGIN
        );
        // Size not known yet: at the pointer.
        assert_eq!(
            menu_origin(Point::new(700.0, 580.0), size, None),
            Point::new(700.0, 580.0)
        );
    }

    #[test]
    fn the_menu_keys() {
        use keyboard::key::Named;
        let k = |n| menu_key(&keyboard::Key::Named(n));
        assert!(matches!(k(Named::ArrowUp), Some(MenuMsg::Up)));
        assert!(matches!(k(Named::ArrowDown), Some(MenuMsg::Down)));
        assert!(matches!(k(Named::Enter), Some(MenuMsg::Submit)));
        assert!(matches!(k(Named::Escape), Some(MenuMsg::Close)));
        assert!(menu_key(&keyboard::Key::Character("c".into())).is_none());
    }

    #[test]
    fn copy_needs_a_selection_and_paste_shows_the_paste_chord() {
        let (w, p) = (window::Id::unique(), PaneId::next());
        let m = ContextMenu::for_pane(w, p, Point::ORIGIN, false, MenuItem::CloseTab, Vec::new());
        assert!(!m.enabled(MenuItem::Copy) && m.enabled(MenuItem::Paste));
        assert_eq!(m.selected, MenuItem::Paste);
        let m = ContextMenu::for_pane(w, p, Point::ORIGIN, true, MenuItem::CloseTab, Vec::new());
        assert!(m.enabled(MenuItem::Copy) && m.enabled(MenuItem::Paste));
        assert_eq!(m.selected, MenuItem::Copy);
        assert_eq!(MenuItem::CopyPassword.title(), "Copy password");
        let mac = cfg!(target_os = "macos");
        let paste = if mac { "\u{2318}V" } else { "Ctrl+Shift+V" };
        assert_eq!(m.chord_label(MenuItem::Paste).as_deref(), Some(paste));
        assert!(m.chord_label(MenuItem::Copy).is_some());
    }

    /// A tab menu shows the chords it was opened with and no other: the close and copy
    /// chords act on the active tab, so the opener decides where they belong.
    #[test]
    fn a_tab_menu_shows_only_the_chords_it_was_given() {
        let (w, tab) = (window::Id::unique(), TabId::next());
        let chords = vec![(MenuItem::CloseTab, "\u{2318}W".to_string())];
        let m = ContextMenu::for_tab(w, tab, Point::ORIGIN, None, false, true, None, chords);
        assert_eq!(
            m.chord_label(MenuItem::CloseTab).as_deref(),
            Some("\u{2318}W")
        );
        assert!(m.chord_label(MenuItem::CopyPassword).is_none());
        let m = ContextMenu::for_tab(w, tab, Point::ORIGIN, None, false, false, None, vec![]);
        assert!(m.chord_label(MenuItem::CloseTab).is_none());
        assert_eq!(m.items, vec![(MenuItem::CloseTab, true)]);
    }

    fn app_with_pane() -> (App, window::Id, PaneId) {
        let dir = std::env::temp_dir().join(format!("fbterm-menu-test-{}", ProfileId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let (mut app, _) = App::build(Paths { config_dir: dir }, true);
        app.state_saving_enabled = false;
        let pane = Pane::new(ProfileId::new(), "one", None);
        let id = pane.id;
        let wid = window::Id::unique();
        let mut w = WindowState::new();
        w.push(Tab::single(pane));
        app.windows.clear();
        app.windows.insert(wid, w);
        (app, wid, id)
    }

    /// The menu the opener should build for a right-click over `pane` of `wid`: `Copy` as
    /// `can_copy`, `Paste`, then the close item of the pane's tab with the chord of the close
    /// action beside it, because opening the menu focused the pane and the key does the same.
    fn expected_menu(
        app: &App,
        wid: window::Id,
        pane: PaneId,
        at: Point,
        can_copy: bool,
    ) -> ContextMenu {
        let w = &app.windows[&wid];
        let (t, _) = w.locate(pane).expect("the pane is in the window");
        let panes = w.tabs[t].panes.len();
        let close = MenuItem::close_for(panes);
        let chords = app
            .bindings
            .label(Action::CloseTab)
            .into_iter()
            .map(|label| (close, label))
            .collect();
        ContextMenu::for_pane(wid, pane, at, can_copy, close, chords)
    }

    fn right_click(app: &mut App, wid: window::Id, pane: PaneId) {
        let at = Point::new(120.0, 80.0);
        let _ = app.update(Message::Terminal(
            wid,
            pane,
            TerminalOutput::ContextMenu {
                at,
                can_copy: false,
            },
        ));
        assert_eq!(
            app.context_menu,
            Some(expected_menu(app, wid, pane, at, false))
        );
    }

    #[test]
    fn a_right_click_opens_the_menu_and_escape_focus_loss_or_a_resize_close_it() {
        let (mut app, wid, pane) = app_with_pane();
        assert_eq!(app.context_menu, None);
        right_click(&mut app, wid, pane);
        // The keyboard stays on Paste: Copy cannot be chosen.
        let _ = app.update(Message::ContextMenu(wid, MenuMsg::Up));
        let _ = app.update(Message::ContextMenu(wid, MenuMsg::Down));
        assert_eq!(app.context_menu.as_ref().unwrap().selected, MenuItem::Paste);
        let _ = app.update(Message::ContextMenu(wid, MenuMsg::Close));
        assert_eq!(app.context_menu, None);

        right_click(&mut app, wid, pane);
        let _ = app.update(Message::WindowUnfocused(wid));
        assert_eq!(app.context_menu, None);

        right_click(&mut app, wid, pane);
        let _ = app.update(Message::WindowResized(wid, Size::new(900.0, 700.0)));
        assert_eq!(app.context_menu, None);

        right_click(&mut app, wid, pane);
        let _ = app.update(Message::WindowClosed(wid));
        assert_eq!(app.context_menu, None);
    }

    #[test]
    fn choosing_paste_closes_the_menu() {
        let (mut app, wid, pane) = app_with_pane();
        right_click(&mut app, wid, pane);
        let _ = app.update(Message::ContextMenu(wid, MenuMsg::Submit));
        assert_eq!(app.context_menu, None);
        right_click(&mut app, wid, pane);
        let _ = app.update(Message::ContextMenu(wid, MenuMsg::Choose(MenuItem::Paste)));
        assert_eq!(app.context_menu, None);
    }

    #[cfg(unix)]
    #[test]
    fn the_menus_paste_sends_what_the_paste_chord_sends() {
        use crate::sessions::pane_tests::unix::{connected, shell, wait_for};
        let (mut app, _, _) = app_with_pane();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let pane = connected("cat", shell("stty -echo; echo ready; cat -v", tx));
        let term = pane.terminal().unwrap().clone();
        let id = pane.id;
        let wid = window::Id::unique();
        let mut w = WindowState::new();
        w.push(Tab::single(pane));
        app.windows.clear();
        app.windows.insert(wid, w);
        wait_for(&term, "ready");
        // A program that asked for bracketed paste gets the paste bracketed.
        term.lock().feed(b"\x1b[?2004h");
        let _ = app.update(Message::ContextMenu(
            wid,
            MenuMsg::Pasted(id, Some("pasted\n".into())),
        ));
        wait_for(&term, "^[[200~pasted");
        // Nothing (or nothing but an empty text) on the clipboard sends nothing: the next
        // paste follows the first one's closing bracket directly.
        let _ = app.update(Message::ContextMenu(wid, MenuMsg::Pasted(id, None)));
        let _ = app.update(Message::ContextMenu(
            wid,
            MenuMsg::Pasted(id, Some(String::new())),
        ));
        let _ = app.update(Message::ContextMenu(
            wid,
            MenuMsg::Pasted(id, Some("next\n".into())),
        ));
        wait_for(&term, "^[[201~^[[200~next");
    }

    /// Gives `pane` a terminal showing `word two` with `word` selected.
    fn select_word(app: &mut App, wid: window::Id, pane: PaneId) -> fbterm_term::SharedTerminal {
        let mut term = fbterm_term::Terminal::new(crate::app::DEFAULT_GRID, 100);
        term.feed(b"word two");
        term.set_selection(Some(fbterm_term::Selection::on_line(0, 0, 3)));
        let term = std::sync::Arc::new(parking_lot::Mutex::new(term));
        let w = app.windows.get_mut(&wid).unwrap();
        let (t, p) = w.locate(pane).unwrap();
        w.tabs[t].panes[p].placeholder = Some(term.clone());
        term
    }

    /// The widget asks for the menu with `can_copy` (as on macOS, whatever the host).
    fn open_menu(app: &mut App, wid: window::Id, pane: PaneId, can_copy: bool) {
        let at = Point::new(120.0, 80.0);
        let _ = app.update(Message::Terminal(
            wid,
            pane,
            TerminalOutput::ContextMenu { at, can_copy },
        ));
        assert_eq!(
            app.context_menu,
            Some(expected_menu(app, wid, pane, at, can_copy))
        );
    }

    #[test]
    fn with_a_selection_copy_is_enabled_and_copies_it_keeping_it_selected() {
        let (mut app, wid, pane) = app_with_pane();
        let term = select_word(&mut app, wid, pane);
        open_menu(&mut app, wid, pane, true);
        // The keyboard starts on Copy and moves between both items.
        let selected = |app: &App| app.context_menu.as_ref().unwrap().selected;
        assert_eq!(selected(&app), MenuItem::Copy);
        let _ = app.update(Message::ContextMenu(wid, MenuMsg::Down));
        assert_eq!(selected(&app), MenuItem::Paste);
        let _ = app.update(Message::ContextMenu(wid, MenuMsg::Up));
        assert_eq!(selected(&app), MenuItem::Copy);
        assert_eq!(app.selected_text(wid, pane).as_deref(), Some("word"));
        let task = app.update(Message::ContextMenu(wid, MenuMsg::Submit));
        // The clipboard write (the widget's Copy report needs no work of the app).
        assert_eq!(task.units(), 1);
        assert_eq!(app.context_menu, None);
        assert!(term.lock().selection().is_some(), "the selection stays");
        // Chosen with the pointer, the same.
        open_menu(&mut app, wid, pane, true);
        let task = app.update(Message::ContextMenu(wid, MenuMsg::Choose(MenuItem::Copy)));
        assert_eq!(task.units(), 1);
        assert!(term.lock().selection().is_some());
    }

    #[test]
    fn without_a_selection_copy_is_disabled() {
        let (mut app, wid, pane) = app_with_pane();
        open_menu(&mut app, wid, pane, false);
        assert_eq!(app.context_menu.as_ref().unwrap().selected, MenuItem::Paste);
        // `Up` wraps onto the close item, skipping the disabled Copy, and on again back to Paste.
        let _ = app.update(Message::ContextMenu(wid, MenuMsg::Up));
        assert_eq!(
            app.context_menu.as_ref().unwrap().selected,
            MenuItem::CloseTab
        );
        let _ = app.update(Message::ContextMenu(wid, MenuMsg::Up));
        assert_eq!(app.context_menu.as_ref().unwrap().selected, MenuItem::Paste);
        let task = app.update(Message::ContextMenu(wid, MenuMsg::Choose(MenuItem::Copy)));
        assert_eq!(task.units(), 0, "a disabled Copy does nothing");
        assert_eq!(app.context_menu, None);
    }

    /// An app with one window whose tab is split into two panes; the first is focused.
    fn app_with_split() -> (App, window::Id, PaneId, PaneId) {
        let (mut app, wid, a) = app_with_pane();
        let second = Pane::new(ProfileId::new(), "two", None);
        let b = second.id;
        let tab = &mut app.windows.get_mut(&wid).unwrap().tabs[0];
        tab.layout.split(a, crate::layout::Side::Right, b);
        tab.panes.push(second);
        assert_eq!(tab.focused, a);
        (app, wid, a, b)
    }

    #[test]
    fn the_menu_focuses_the_right_clicked_pane() {
        let (mut app, wid, _, b) = app_with_split();
        right_click(&mut app, wid, b);
        assert_eq!(app.windows[&wid].tabs[0].focused, b);
    }

    #[test]
    fn the_menu_closes_with_its_pane_or_tab() {
        let (mut app, wid, a, b) = app_with_split();
        right_click(&mut app, wid, b);
        // Closing the right-clicked (now focused) pane.
        let _ = app.update(Message::Shortcut(wid, crate::keys::Action::CloseTab));
        assert!(app.windows[&wid].tabs[0].pane(b).is_none());
        assert_eq!(app.context_menu, None);
        // A tab that goes away with the menu's pane in it (the window keeps another tab).
        app.windows
            .get_mut(&wid)
            .unwrap()
            .push(Tab::single(Pane::new(ProfileId::new(), "three", None)));
        let _ = app.update(Message::TabBar(wid, crate::app::TabBarMsg::Select(0)));
        right_click(&mut app, wid, a);
        let _ = app.update(Message::TabBar(wid, crate::app::TabBarMsg::Close(0)));
        assert_eq!(app.windows[&wid].tabs.len(), 1);
        assert_eq!(app.context_menu, None);
    }

    #[test]
    fn a_right_click_while_the_menu_is_open_moves_it() {
        let (mut app, wid, a, b) = app_with_split();
        right_click(&mut app, wid, a);
        let at = Point::new(400.0, 300.0);
        let menu = TerminalOutput::ContextMenu {
            at,
            can_copy: false,
        };
        let _ = app.update(Message::Terminal(wid, b, menu));
        assert_eq!(
            app.context_menu,
            Some(expected_menu(&app, wid, b, at, false))
        );
    }

    #[test]
    fn the_menu_does_not_open_over_the_palette_or_the_find_box() {
        use crate::keys::Action;
        let (mut app, wid, pane) = app_with_pane();
        let at = Point::new(120.0, 80.0);
        let menu = TerminalOutput::ContextMenu {
            at,
            can_copy: false,
        };
        let _ = app.update(Message::Shortcut(wid, Action::Palette));
        assert!(app.palettes.contains_key(&wid));
        let _ = app.update(Message::Terminal(wid, pane, menu.clone()));
        assert_eq!(app.context_menu, None);
        let _ = app.update(Message::Shortcut(wid, Action::Palette));
        assert!(!app.palettes.contains_key(&wid));
        let _ = app.update(Message::Shortcut(wid, Action::FindAll));
        assert!(app.find_box.is_some());
        let _ = app.update(Message::Terminal(wid, pane, menu));
        assert_eq!(app.context_menu, None);
    }

    /// The pane menu closes what the right-click was over: `Close tab` when that pane is its
    /// tab's only one, with the close chord beside it (the menu focused the pane, so the key
    /// does the same thing).
    #[test]
    fn the_pane_menu_offers_close_tab_for_a_single_pane() {
        let (mut app, wid, pane) = app_with_pane();
        right_click(&mut app, wid, pane);
        let menu = app.context_menu.clone().expect("the menu is open");
        assert_eq!(
            menu.items,
            vec![
                (MenuItem::Copy, false),
                (MenuItem::Paste, true),
                (MenuItem::CloseTab, true),
            ],
            "the pane menu of a single-pane tab"
        );
        let close = app.bindings.label(Action::CloseTab).unwrap();
        assert_eq!(
            menu.chord_label(MenuItem::CloseTab).as_deref(),
            Some(close.as_str()),
            "the pane menu shows the close chord"
        );
        assert_eq!(MenuItem::CloseTab.title(), "Close tab");
    }

    /// In a split the same menu closes one pane and keeps the tab's others.
    #[test]
    fn the_pane_menu_offers_close_pane_in_a_split() {
        let (mut app, wid, _, b) = app_with_split();
        right_click(&mut app, wid, b);
        let menu = app.context_menu.clone().expect("the menu is open");
        assert_eq!(
            menu.items,
            vec![
                (MenuItem::Copy, false),
                (MenuItem::Paste, true),
                (MenuItem::ClosePane, true),
            ],
            "the pane menu of a split tab"
        );
        let close = app.bindings.label(Action::CloseTab).unwrap();
        assert_eq!(
            menu.chord_label(MenuItem::ClosePane).as_deref(),
            Some(close.as_str()),
            "the pane menu of a split tab shows the close chord"
        );
        assert_eq!(MenuItem::ClosePane.title(), "Close pane");
    }

    /// Choosing it closes the pane the menu was opened over, not whichever pane is focused when
    /// the choice lands, and the tab with it when it was the tab's only pane.
    #[test]
    fn choosing_close_in_the_pane_menu_closes_that_pane() {
        let (mut app, wid, a, b) = app_with_split();
        right_click(&mut app, wid, b);
        // The other pane takes focus while the menu is up: the item still closes what it was
        // opened over.
        let _ = app.focus_pane(wid, a);
        assert_eq!(
            app.windows[&wid].tabs[0].focused, a,
            "another pane is focused when the choice lands"
        );
        let _ = app.update(Message::ContextMenu(
            wid,
            MenuMsg::Choose(MenuItem::ClosePane),
        ));
        let w = &app.windows[&wid];
        assert!(w.tabs[0].pane(b).is_none(), "the right-clicked pane closes");
        assert!(w.tabs[0].pane(a).is_some(), "the focused pane stays");
        assert_eq!(w.tabs.len(), 1, "the tab keeps its other pane");
        assert_eq!(w.tabs[0].focused, a, "the pane that stays keeps focus");
        assert!(app.context_menu.is_none(), "a choice closes the menu");

        // A tab's only pane: the same item closes the tab.
        let (mut app, wid, pane) = app_with_pane();
        right_click(&mut app, wid, pane);
        let _ = app.update(Message::ContextMenu(
            wid,
            MenuMsg::Choose(MenuItem::CloseTab),
        ));
        assert!(
            app.windows[&wid].tabs.is_empty(),
            "the last pane closes the tab"
        );
    }

    /// A transfer running on the clicked pane's connection: the menu asks about it first and
    /// closes nothing until the user answers.
    #[test]
    fn closing_from_the_pane_menu_asks_about_running_transfers() {
        use crate::file_panel::state::{ProfilePanel, TransferRow};
        use crate::prompts::{Closing, Dialog};
        use fbterm_session::ssh::transfer::TransferId;
        use std::sync::Arc;

        let (mut app, wid, _, b) = app_with_split();
        // Its own profile, so closing it would leave that connection with no pane.
        let profile = app.windows[&wid].tabs[0].pane(b).unwrap().profile;
        let mut panel = ProfilePanel::new();
        panel.transfers.push(TransferRow::upload(
            TransferId::next(),
            "app.log".into(),
            Arc::new(|| {}),
        ));
        app.file_panels.by_profile.insert(profile, panel);
        right_click(&mut app, wid, b);
        let _ = app.update(Message::ContextMenu(
            wid,
            MenuMsg::Choose(MenuItem::ClosePane),
        ));
        let asked = match app.prompts.front(wid) {
            Some(Dialog::Transfers {
                count,
                in_place,
                then,
            }) => Some((*count, *in_place, *then)),
            _ => None,
        };
        assert_eq!(
            asked,
            Some((1, false, Closing::Pane(b))),
            "the transfers question opens first, about the clicked pane"
        );
        let w = &app.windows[&wid];
        assert_eq!(w.tabs[0].panes.len(), 2, "no pane closes first");
        assert_eq!(w.tabs.len(), 1, "no tab closes first");
        assert!(app.context_menu.is_none(), "a choice closes the menu");
    }

    /// What the menu's full-window layer does with `event` with the pointer at `at`:
    /// the messages it publishes and whether it keeps the event from the layers beneath.
    fn layer_takes(event: iced::Event, at: Point) -> (Vec<Message>, bool) {
        use iced::advanced::layout::{self, Layout};
        use iced::advanced::widget::Tree;
        use iced::advanced::{Shell, clipboard};
        use iced::{Pixels, Rectangle, mouse};
        let t = crate::theme::graphite_tokens();
        let renderer = iced::Renderer::Secondary(iced_tiny_skia::Renderer::new(
            iced::Font::DEFAULT,
            Pixels(16.0),
        ));
        let size = Size::new(800.0, 600.0);
        let wid = window::Id::unique();
        let menu = ContextMenu::for_pane(
            wid,
            PaneId::next(),
            Point::new(100.0, 100.0),
            false,
            MenuItem::close_for(2),
            Vec::new(),
        );
        let mut element = view(t, wid, &menu, Some(size));
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, size),
        );
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Available(at),
            &renderer,
            &mut clipboard::Null,
            &mut shell,
            &Rectangle::with_size(size),
        );
        let captured = shell.is_event_captured();
        (messages, captured)
    }

    /// Every item's title sits on the item's vertical middle, not along its top.
    #[test]
    fn an_items_title_is_centered_on_its_height() {
        use iced::Pixels;
        use iced::advanced::layout::{self, Layout};
        use iced::advanced::widget::Tree;
        let t = crate::theme::graphite_tokens();
        let renderer = iced::Renderer::Secondary(iced_tiny_skia::Renderer::new(
            iced::Font::DEFAULT,
            Pixels(16.0),
        ));
        let size = Size::new(800.0, 600.0);
        let wid = window::Id::unique();
        let menu = ContextMenu::for_tab(
            wid,
            TabId::next(),
            Point::new(100.0, 100.0),
            None,
            false,
            true,
            None,
            vec![],
        );
        let mut element = view(t, wid, &menu, Some(size));
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, size),
        );
        // The items (nodes one item high) and the texts inside each (its leaf nodes with
        // a width: the filling space is a leaf too, but the only one spanning the item).
        fn items(layout: Layout<'_>, out: &mut Vec<(Rectangle, Vec<Rectangle>)>) {
            if layout.bounds().height == ITEM_HEIGHT {
                let mut texts = Vec::new();
                leaves(layout, &mut texts);
                out.push((layout.bounds(), texts));
            } else {
                for child in layout.children() {
                    items(child, out);
                }
            }
        }
        fn leaves(layout: Layout<'_>, out: &mut Vec<Rectangle>) {
            let mut children = layout.children().peekable();
            if children.peek().is_none() {
                let b = layout.bounds();
                if b.width > 0.0 && b.height > 0.0 && b.height < ITEM_HEIGHT {
                    out.push(b);
                }
            }
            for child in children {
                leaves(child, out);
            }
        }
        let mut found = Vec::new();
        items(Layout::new(&node), &mut found);
        assert_eq!(found.len(), 2, "Copy password and Close tab");
        for (item, texts) in found {
            assert!(!texts.is_empty());
            for text in texts {
                assert!(
                    (text.center_y() - item.center_y()).abs() < 1.0,
                    "text {text:?} is not centered in item {item:?}"
                );
            }
        }
    }

    #[test]
    fn under_the_menu_only_a_right_click_reaches_the_terminal() {
        use iced::{Event, mouse};
        let outside = Point::new(500.0, 400.0);
        let press = |b| Event::Mouse(mouse::Event::ButtonPressed(b));
        let closes = |m: &[Message]| matches!(m, [Message::ContextMenu(_, MenuMsg::Close)]);
        // A left click outside closes the menu and goes no further.
        let (m, captured) = layer_takes(press(mouse::Button::Left), outside);
        assert!(closes(&m) && captured);
        // A right-click outside closes it and goes on to the terminal, which copies or
        // opens the menu again at the new point.
        let (m, captured) = layer_takes(press(mouse::Button::Right), outside);
        assert!(closes(&m) && !captured);
        // The wheel and pointer moves stop at the menu.
        let wheel = Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Lines { x: 0.0, y: 1.0 },
        });
        let (m, captured) = layer_takes(wheel, outside);
        assert!(m.is_empty() && captured);
        let moved = Event::Mouse(mouse::Event::CursorMoved { position: outside });
        let (m, captured) = layer_takes(moved, outside);
        assert!(m.is_empty() && captured);
        // A right-click on the menu itself does nothing.
        let (m, captured) = layer_takes(press(mouse::Button::Right), Point::new(150.0, 115.0));
        assert!(m.is_empty() && captured);
    }
}
