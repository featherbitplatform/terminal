# Selection edge scroll - short design

Status: approved 2026-11-28.

## Problem
Dragging a selection past the top (or bottom) of a pane does not scroll the history, so a selection longer than the screen needs the mouse wheel mid-drag. Reported on Windows; fbterm has no edge scrolling on any platform.

## Owner's decisions
- Dragging past the top or bottom edge scrolls the history, faster the further out the pointer is, and the selection follows.
- While the left button is held for a local selection, new output does not move the view ("follow paused").

## Approaches
1. Scroll one step per pointer move (like the tab strip's drag edge-scroll): no timer, but holding the mouse still past the edge stops scrolling, which is not what a selection user expects.
2. Scroll on a short repeating redraw request while, and only while, the button is held with the pointer past the edge (chosen). This is input in progress, not an idle loop: it stops on release, on moving back inside, or at the history's end, so the redraw contract's "no loop without new input" holds.

## Design
- Widget input (`fbterm-term/src/widget/input.rs`): while a local selection drag is on and the pointer is above the pane's top or below its bottom, remember the edge and the distance. Each `window::Event::RedrawRequested(now)` while that holds scrolls the view by `edge_scroll_lines(distance, cell_height)` lines (at least 1, growing by one per cell height of distance, at most 10) towards the edge, extends the selection to the pointer's column on the first or last visible row, and asks for the next redraw `EDGE_SCROLL_TICK` (50 ms) later through `shell.request_redraw_at`. Nothing is requested once the drag ends, the pointer is back inside, or the view cannot scroll further.
- Follow paused: `Terminal::set_hold_view(bool)`, set when a local selection drag starts and cleared when it ends (release, a new press, or a drag the widget drops). While held and the normal screen is shown at the bottom (display offset 0), `feed` raises the display offset by the rows the output scrolled into history (capped by history), so the view stays on the same text. A view already scrolled back is kept by the emulator as today. Release leaves the view where it is.
- Programs with mouse reporting still get the drag as today; none of this applies to them. The alternate screen has no history: no edge scroll, no hold.
- Docs: one sentence in the selection section of the website docs.

## Verification
Unit tests in fbterm-term for the line count, the scroll plus selection on a redraw past the top and past the bottom, stopping on release and inside, and the held view under output. The owner checks on Windows and macOS.
