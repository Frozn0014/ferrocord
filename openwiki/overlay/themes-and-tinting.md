---
type: guide
title: Themes, recolouring and text tinting
description: The [ui.theme] palette format, how the GPU recolour mapping works, the file-watch thread that keeps the theme in step with config.toml, the mirror copy of Phoenix's composition surface, and the red and gold tinting of ghost and keyword text.
tags: [overlay, theme, recolor, tint, mirror, config-toml, gpu]
verified:
  - by: openwiki/0.10.1
    at: 2026-12-20T01:26:21.182Z
sources:
  - id: openwiki-source-8178615180671e0228e5b752
    resource: repo://crates/ferrocord-ui/src/config.rs
  - id: openwiki-source-e93ec7792efe1f76e0786ff7
    resource: repo://crates/ferrocord-ui/src/dock.rs
  - id: openwiki-source-38a213a20997a8f42c7704c0
    resource: repo://crates/ferrocord-ui/src/mirror.rs
  - id: openwiki-source-ce49f1eb01333cfbdfd0be1c
    resource: repo://crates/ferrocord-ui/src/overlay.rs
  - id: openwiki-source-84c0d16a9ed1f1ec0984f82b
    resource: repo://crates/ferrocord-ui/src/recolor.rs
  - id: openwiki-source-f5411d911ea1b6571e836dc7
    resource: repo://crates/ferrocord-ui/src/theme.rs
  - id: openwiki-source-6ed02380b85bb64c66263ca1
    resource: repo://crates/ferrocord-ui/src/tint.rs
generated: { by: "claude-code", at: "2026-12-20T01:26:21.182Z" }
---

# Themes, recolouring and text tinting

Two separate features change how Discord's own pixels look. A **theme** recolours the whole frame from a palette. **Tinting** redraws individual messages' text in red (deleted messages kept on screen) or gold (keyword hits). Where these run is described in [Overlay architecture](architecture.md); the data that drives tinting arrives over the [proxy link](proxy-link.md); the editor UI is part of the menu in [Panel, input and docking](panel-input-and-docking.md).

## Palette themes

A theme lives in `config.toml` under `[ui.theme]` (the file is shared with the proxy, see [Configuration](../configuration.md)):

```toml
[ui.theme]
enabled = true
reach = 0.1
colors = [
    { from = "#121214", to = "#1e1e2e" },
    { from = "#dbdee1", to = "#cdd6f4" },
]
```

Parsing (`theme.rs`, no Windows calls) is forgiving:

- `enabled` defaults to true. A theme is `active` only if enabled **and** at least one pair has `from != to`.
- `reach` is a distance in the RGB cube (each channel 0 to 1), default 0.1, clamped to 0.02 to 0.4.
- At most 16 colour pairs are used; extras are dropped and reported.
- Colours accept `#rrggbb`, `rrggbb`, `#rgb` or `rgb` in either case. A bad entry is skipped and reported while the rest still apply; the problem string is shown in the panel.
- Writing keeps everything else under `[ui]` and `[ui.theme]`, and rounds `reach` to three decimals.

### The mapping

The design recolours by palette instead of shifting every hue, so images and unlisted colours stay as they are. Anti-aliased edges are blends of two colours, so moving only the listed colours would leave a fringe of the old ones. Therefore every pair of listed colours also defines a line through colour space: a colour on the line between two listed colours moves to the same blend of their targets. GPUI blends in the swap chain's non-sRGB values, so those blends are straight lines in plain RGB. Colours near a listed colour or line move with it, less the further away they are, out to `reach`; beyond that nothing moves.

The mapping is evaluated per pixel on the GPU rather than baked into a 3D lookup table, because the UI's greys are a few levels apart and map to targets further apart than any table of sensible size could follow. `theme::pack` produces the shader constants (up to `MAX_COLORS * (MAX_COLORS + 1) / 2` lines, 6 floats each). The Rust `Field::map` is the reference, and the HLSL in `recolor.rs` follows it step for step, so a change to one needs the same change to the other. Unit tests cover listed colours, blends, nearby colours, the identity theme and ClearType edges.

### Keeping the theme live

`recolor.rs` keeps a process-wide store with the current theme, a generation counter and the packed constants. A thread of its own wakes every 500 ms:

- if the panel has edited the theme (`dirty`), it writes it back to the file, so dragging a colour picker does not rewrite the file every frame;
- otherwise, if the file's modification time changed, it reloads and redraws every window when the theme actually changed.

The panel's `set` applies an edit at once and the file follows within half a second. Writes go through the same `config::update` as the plugin switches, which holds a lock around read-modify-write and writes a temp file then renames it, so the proxy never reads a half-written file (it would read that as every plugin on). A file that does not parse is left alone and the problem is shown. The watcher stops itself if it panics.

### Applying it

In `overlay.rs`, `recolor_frame` runs the full-window recolour pass when a theme is active. It reads the saved copy of the app's untouched frame and writes every pixel of the back buffer, and the overlay UI is drawn on top. A redraw of the overlay alone therefore recolours the same untouched frame again, and since GPUI presents only when its UI changes, the pass runs rarely. In the source, that pass is called from the swap-chain `Present` path and from the swap-chain repaint; the DirectComposition layer path (`repaint_layer`) does not call it.

## Mirror and tinting

Ghost text cannot be recoloured by the proxy because markdown has no colour. Instead the overlay redraws it.

### The mirror

`mirror.rs` keeps a copy of everything the app has drawn, so parts can be redrawn changed. Phoenix draws into one composition virtual surface the size of its window. For each update, `BeginDraw` hands the app a texture from DirectComposition's atlas and the offset of the updated rectangle. Just before the matching `EndDraw` reaches DirectComposition, the hook copies that rectangle from the atlas into the mirror at the same place, so the mirror always holds the whole window as it last looked, lined up with the client area.

The mirror lives on the app's device, where the atlas is, and is shared with the overlay's device through a keyed mutex: whichever side holds key 0 may use it. The app's side waits at most 20 ms and skips a copy rather than stall the app; a repaint waits up to 4 ms for the app to finish copying. Only the first virtual surface the app makes (its main window's) is copied, so a pop-out window is not mirrored. The code marks this as a known shortcut.

### Tint pass

`anchor` finds each marked message's text through UI Automation (see [Panel, input and docking](panel-input-and-docking.md)), tagging each area with a tone: `Deleted` (red) or `Keyword` (gold). On the overlay's layer, over each text area, `tint.rs` draws the mirror again with the text turned to the tone colour. Each pixel that is part text is replaced whole and opaque with the same pixel with its text part (per colour channel, for ClearType) moved from the text colour to the tone, so none of the original white shows through. The rest stays clear so the app shows through, and coloured parts such as links, mentions and emoji keep their colour. At most 64 rectangles are drawn per pass, and areas are clipped to the message list and kept out from under message toolbars.

Known limits stated in the source: the text and background colours it assumes are the dark theme's, and UI Automation lags the app slightly, so a scrolling ghost's red can trail behind it for up to about a fifth of a second until the next look.

The red is Discord's own danger colour and the gold is the colour Discord uses for mentions of you. The messages themselves get a gold bar and wash from the egui UI, while the text tint comes from this pass.
