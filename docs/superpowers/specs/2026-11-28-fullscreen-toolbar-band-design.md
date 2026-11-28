# Fullscreen toolbar band (macOS) - short design

Status: approved 2026-11-28.

## Problem
On macOS 26 and later, a window in native fullscreen (green button) shows a grey/black band across its top all the time; moving the pointer to the screen's top still slides the system title bar and menu in as usual.

## Cause (from code reading)
`chrome::attach_corner_toolbar` (chrome.rs, called through `system_corners` on `AnyWindowOpened`) gives every titled window on macOS 26+ an empty `NSToolbar("fbterm.corners")` with the Expanded style, only so the system draws the current corner radius. Windowed, the transparent full-size title strip hides it over the tab bar. In native fullscreen AppKit moves the title bar and toolbar into its own fullscreen strip, and since the proposed presentation options do not auto-hide the toolbar (winit passes them through), that strip stays visible: the band.

## Approaches
1. Hide the corner toolbar while the window is fullscreen and show it again when it leaves (chosen): corners do not matter in fullscreen, and the change stays in fbterm's chrome code.
2. Add `NSApplicationPresentationAutoHideToolbar` in the winit fork's `willUseFullScreenPresentationOptions`: the toolbar would slide in with the menu bar. Needs a fork change and a rev bump; kept as the fallback if approach 1 shows a visible flash.

## Design
- `chrome::set_corner_toolbar_shown(id, shown) -> Task` (macOS: `window::run`, the window's toolbar, only when its identifier is `fbterm.corners`, `setVisible(shown)`; elsewhere `Task::none()`).
- `App` calls it from `Message::WindowMode` when the window's fullscreen state changes (entering: hidden; leaving: shown), not on every mode report.
- No setting, no docs page change (a bug fix). CHANGELOG is written by the release branch.

## Verification
Unit test for the "only on a change" decision. The owner checks on a macOS 26+ machine: enter fullscreen, no band; leave, corners as before.
