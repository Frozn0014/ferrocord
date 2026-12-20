---
type: guide
title: Overlay panels, input routing and docked buttons
description: The egui menu, messages panel and edit-history windows, how pointer events are split between the overlay and the app, the Ctrl+Shift+F12 hotkey, and how UI Automation anchors and dock geometry place buttons beside Discord's own controls.
tags: [overlay, egui, input, routing, ui-automation, dock]
verified:
  - by: openwiki/0.10.1
    at: 2026-12-20T01:26:21.182Z
sources:
  - id: openwiki-source-2470fab6c3357b283372c562
    resource: repo://crates/ferrocord-ui/src/anchor.rs
  - id: openwiki-source-e93ec7792efe1f76e0786ff7
    resource: repo://crates/ferrocord-ui/src/dock.rs
  - id: openwiki-source-2dbb8f3ca7b0ad5e553c84e9
    resource: repo://crates/ferrocord-ui/src/gui.rs
  - id: openwiki-source-7c32effd5c0786cc86ccf590
    resource: repo://crates/ferrocord-ui/src/history.rs
  - id: openwiki-source-63c7483e6101b6ec51b64b6a
    resource: repo://crates/ferrocord-ui/src/input.rs
  - id: openwiki-source-15bfa4e9141a4f805fc8fc2d
    resource: repo://crates/ferrocord-ui/src/routing.rs
generated: { by: "claude-code", at: "2026-12-20T01:26:21.182Z" }
---

# Overlay panels, input routing and docked buttons

This page covers what the overlay shows and how it shares the mouse with Discord. How it gets onto the screen is in [Overlay architecture](architecture.md); the data it shows arrives over the [proxy link](proxy-link.md); colours are in [Themes and tinting](themes-and-tinting.md).

## The egui UI

Each attached window owns a `Gui` that is fed pointer events routed to the overlay and run every time the overlay is drawn. It keeps a CPU copy of every egui texture, because a renderer can be rebuilt after the app's device is lost and uploads from that copy when its own is out of date.

The pieces of UI:

| Piece | What it is |
|---|---|
| **Menu** | A panel window with two tabs, *Plugins* (switches for the proxy's plugins, written to the shared `config.toml`) and *Theme* (the colour editor, see [Themes and tinting](themes-and-tinting.md)). Open by default. |
| **Messages panel** | Deleted and edited messages for the current channel, or a channel you pick, or all. The filter is `Current` (follows you), `Channel(id)` or `All`. |
| **Edit history window** | Opened from the pencil beside an "(edited)" label; lists that message's versions oldest first, stays open as the message scrolls away, and scrolls if long. |
| **Message marks** | A gold bar and faint wash on messages with your keywords, and the pencil on edited messages. |
| **Typing button** | Shows whether SilentTyping is on and toggles it; the proxy picks the change up from its config within its reload interval (see [Configuration](../configuration.md)). |
| **Clear controls** | A bin button beside a deleted message's toolbar and a "Clear deleted message" row joined to the right-click menu. Both ask the proxy to drop that ghost. |

`History` holds what the proxy sent: up to 1000 logged messages (the same cap as the proxy), the channel you are on, the deleted messages still kept on screen and the keyword hits. It has no Windows calls and is tested on any platform.

## Pointer routing

`routing.rs` is plain logic with no Windows calls. It decides, for each pointer event, whether the overlay or the app gets it:

- A press belongs to whoever it started on until every button is up. A drag started on the overlay stays with the overlay outside it, and one started in the app stays with the app when it crosses the overlay.
- With no button down, events over the overlay go to the overlay and the rest to the app.
- A button release whose press the overlay never saw always goes to the app, so the app never misses the end of its own press.
- Each side is told when the pointer leaves it for the other. The outcome says whether to send the app a `WM_MOUSELEAVE`, tell the overlay the pointer is gone, and whether to set or release mouse capture.

`input.rs` turns window messages into these events. GPUI 0.3 reads the classic `WM_MOUSEMOVE` and `WM_*BUTTON*` messages; `WM_POINTER*` is handled too for builds that enable `EnableMouseInPointer`. Beyond pointer events it also:

- handles the repaint message and the repaint timer;
- answers `WM_NCHITTEST` with client area over the overlay, so a click on a custom title bar does not drag the window;
- sets the cursor egui asks for over the overlay and during its presses;
- on `WM_RBUTTONDOWN`, tells `anchor` where the right-click landed before the app opens its menu, which is how the menu's Clear row learns which message it is for.

Keyboard input is not routed to the overlay: it has nothing to type into. The only key it handles is the hotkey **Ctrl+Shift+F12**, which `window`'s message hook sees as the key leaves the queue (GPUI handles keys before dispatching them). It toggles overlay visibility, ignores auto-repeat, and swallows the matching key-up. Showing the overlay also reopens the menu.

## Docked buttons

The overlay places buttons next to Discord's own controls. `dock.rs` is pure geometry, `anchor.rs` finds the controls, and `gui.rs` draws.

| Dock | Anchor found by | Placement | Size / gap (points) |
|---|---|---|---|
| `Menu` | the title bar's right-hand buttons (no `AutomationId`) | beside, left of the row | 24 / 12 |
| `Messages` | `AutomationId` `tb-pins` (Pinned Messages) | beside | 32 / 8 |
| `Clear` | the "Message Actions" toolbar over the message under the pointer | beside | 34 / 4 |
| `MenuClear` | the right-click context menu | a row below the menu, or above if there is no room | 52 / 4 |
| `Typing` | `chat-composer` (the message box) | inside the anchor's right end | 32 / 4 |

`place_left` walks left along the anchor's row of similar controls (same line, similar height, each within twice the gap of the next) and puts the button one gap before the first. It returns `None`, so the button is left out, if the spot covers an obstacle or leaves the allowed bounds. The title-bar anchor is the rightmost button near the top of the `workspace` pane, within 48 px.

### UI Automation anchors

GPUI exposes its UI to UI Automation through AccessKit, and Phoenix gives many controls a stable `AutomationId`. AccessKit builds its tree only after a client asks and then per frame, so a first look may find nothing. `anchor` therefore runs on its own thread, because a UI Automation client must not run on the UI thread of the window it reads. That thread:

- works only while the overlay is shown;
- looks soon after the app presents a frame, at most every 200 ms, and every 1 s otherwise;
- bounds each UIA call to 1 s;
- keeps results in screen pixels, so moving the window needs no new look, and asks the window to redraw when the result changes;
- holds no lock during a UIA call, so the UI thread, which answers those calls, never waits on it.

It also looks for up to 200 of each kind of marked message (deleted, keyword, edited), newest first, using ids derived from the message id (`chat-messages-<channel>-<message>`). `MESSAGE_ACTIONS` matches the English name "Message Actions", which the code marks as a known shortcut, since names are translated.
