# Close from the pane's right-click menu - short design

Status: approved 2026-11-28.

## Problem
A user asked to close a tab with the mouse from the terminal itself, next to Copy and Paste. The tab menu and the tab's close button already close tabs, but the right-click menu over a terminal only offers Copy and Paste.

## Approaches
1. Add a close item to the pane menu (chosen): it is where the user looked, and it reuses the existing close path.
2. A hover close button in the pane's corner: draws over terminal output and duplicates the tab's close button. Dropped.

## Design
- The pane menu (`ContextMenu::for_pane`) lists `Copy`, `Paste`, then `Close tab` when the pane's tab has one pane, or `Close pane` when it has more.
- Choosing it closes the right-clicked pane through the same path as the `Close tab or pane` action (running transfers are asked about first; the last pane closes the tab).
- It shows that action's chord, like the tab menu, since opening the menu focuses the right-clicked pane and the key then does the same thing.
- Docs: the pane menu's items in the website docs.
