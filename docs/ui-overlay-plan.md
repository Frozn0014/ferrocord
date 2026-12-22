# In-process UI mods: plan

Ferrocord's plugins work on network traffic, so they can't add UI. This plan
adds a second, opt-in part: a DLL loaded into Discord Phoenix that draws its own
UI on top of the client's frames and can recolour them.

## What it rests on

Checked against Phoenix 2.0.101989 and the current GPUI source
(`zed-industries/gpui`, crates `gpui_platform_windows` and `gpui_renderer_d3d11`):

- Phoenix's desktop UI is GPUI. The main window's class is `Zed::Window`.
- GPUI renders with D3D11. It creates the swap chain with
  `CreateSwapChainForComposition` and shows it through a DirectComposition
  visual (`CreateTargetForHwnd`, `SetContent`). The window has
  `WS_EX_NOREDIRECTIONBITMAP`.
- Swap chain: `DXGI_FORMAT_B8G8R8A8_UNORM`, `DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL`,
  `DXGI_ALPHA_MODE_PREMULTIPLIED`, no MSAA. Frames go out with `Present(0, 0)`;
  window resizes call `ResizeBuffers`. After a device-lost error GPUI rebuilds
  its device and swap chain.
- `GPUI_DISABLE_DIRECT_COMPOSITION` switches GPUI to a plain HWND swap chain
  (`DXGI_ALPHA_MODE_IGNORE`).
- GPUI 0.3 reads the mouse through the classic `WM_MOUSEMOVE` and
  `WM_*BUTTON*` messages, and handles `WM_KEYDOWN` in its message loop before
  dispatching it, so a window procedure doesn't reliably see key presses.
- GPUI only presents when its UI changes, and draws from inside its window
  procedure (`WM_PAINT` and its own `WM_USER` messages).
- GPUI exposes a UI Automation tree through AccessKit.
- The Phoenix process doesn't require signed modules or forbid dynamic code,
  and CFG isn't strict.

The hooks sit on DXGI's COM interfaces, not on Discord's code, so Phoenix
updates don't move them. They only break if GPUI stops using D3D11.

Out of scope: if Discord adds integrity checks that reject the module, the
overlay stops there. Ferrocord won't try to get around them.

## Architecture

```
ferrocord.exe (proxy + launcher) ──named pipe── ferrocord_ui.dll (inside Discord)
   plugin state, logs, config                     Present/ResizeBuffers hooks
                                                  WndProc subclass (input)
                                                  egui renderer + theme pass
                                                  UiPlugin registry
```

- `crates/ferrocord-ui`: a `cdylib` for Windows and Linux; on other targets
  it builds to an empty library so the workspace still checks everywhere.
- `tools/gpui-testbed`: a small GPUI app, outside the workspace, used as the
  development target so the hooks are built and tested without Discord.
- UI plugins get their own trait, next to the network `Plugin`:

  ```rust
  trait UiPlugin {
      fn name(&self) -> &'static str;
      fn ui(&mut self, ctx: &egui::Context, client: &ClientState) {}
      fn theme(&self) -> Option<Palette> { None }
  }
  ```

  `ClientState` joins what the proxy knows (current guild and channel, the
  message log) with the window title and UI Automation control positions.

## Phases

0. **Test target.** `tools/gpui-testbed` opens a GPUI window and, when
   `FERROCORD_UI_DLL` is set, loads that DLL at startup.
1. **Hook and draw a box.** Make a throwaway composition swap chain to find the
   `Present` and `ResizeBuffers` vtable slots and hook them. Each frame, clear a
   rectangle of the back buffer before forwarding `Present`. Drop cached views
   before forwarding `ResizeBuffers`. Every hook body runs under
   `catch_unwind`; after a panic the hooks only forward.
2. **Input.** Subclass the window procedure. Pointer events over an overlay
   panel go to the overlay, everything else passes through; a press belongs to
   whoever it started on until every button is up. The panel can be dragged.
   Ctrl+Shift+F12 shows and hides the overlay, caught by a `WH_GETMESSAGE`
   hook because GPUI takes key presses before dispatch. Because GPUI doesn't
   present when only the overlay changed, each frame is copied aside before we
   draw on it, and the overlay redraws by copying it back and presenting
   again from the UI thread, never in the middle of one of GPUI's frames.
   Swap chains are matched to windows by which window procedure is running
   when they present, checked against the client size.
3. **egui.** Render egui with premultiplied output. First panel: turn plugins
   on and off live. Drawing happens inside a device context state object of
   our own (`SwapDeviceContextState`), so GPUI's pipeline state is restored
   whole. Shaders are compiled at load with `D3DCompile`. Colours stay in
   premultiplied sRGB and blend `ONE, INV_SRC_ALPHA` straight into the
   non-sRGB back buffer. Each window keeps a CPU copy of egui's textures, so
   the renderer made for a new swap chain (after device loss, or when GPUI
   recreates it on resize) can upload them again. Pointer events over one of
   egui's windows, found with egui's hit test on its last frame and leaving
   out its full-screen background layer, go to the overlay. egui's requests
   to run again later (animations, tooltips) become a window timer. The
   panel writes `[plugins]` in the proxy's `config.toml`, which the proxy
   already rereads every two seconds, so this needs no proxy link yet;
   `FERROCORD_UI_CONFIG` points it elsewhere for the testbed. The plugin
   list lives in `ferrocord-core`, shared with the installer. Key presses go
   to the app except while a text field of the overlay's (the plugin search)
   has the keyboard; the message hook takes them then.
4. **Proxy link.** A named pipe carrying JSON between the DLL and the proxy.
   First feature: browse deleted and edited messages for the current channel.
   The pipe is `\\.\pipe\ferrocord-ui`, one JSON object per line, with the
   message types in `ferrocord_core::link` so both ends share them. Its
   DACL lets in only the user running the proxy, since it carries message
   text. The overlay says hello with a protocol version; the proxy answers
   with its own, a backlog (the last thousand deletes and edits it saw, and
   the current channel), then pushes each change. An overlay that falls
   behind is sent the backlog again. The proxy works out the current channel
   from REST requests that only happen in the open channel (loading its
   messages, typing, sending, marking read) and learns channel names from
   `READY`, `GUILD_CREATE` and channel events, before any plugin runs. The
   DLL's link thread retries every two seconds while the proxy is away and
   posts a repaint to each window when something changes. The panel gets a
   second tab listing deletes and edits for the open channel, any channel
   that has some, or all of them. Plugin switches still go through
   `config.toml`, so they work without the link.
5. **Themes.** A full-window post-process pass that remaps colours through a
   palette or lookup table. GPUI only presents on change, so it's cheap. Tune
   against target colours rather than shifting all hues, because DirectWrite
   text edges carry blended colours. A theme is a list of up to 16 colour
   pairs (`from` → `to`) under `[ui.theme]` in `config.toml`. Every pair of
   listed colours is also a line through RGB: a blend of two listed colours
   moves to the same blend of their targets, so anti-aliased edges follow.
   GPUI's text is ClearType, which blends each channel by its own amount, so
   near a line each channel follows its own blend, and inside the box two
   colours span the distance from their line counts for a tenth. A line that
   passes within two levels of a third listed colour is dropped in favour of
   its halves through that colour, which keeps nearly collinear greys from
   fighting over the pixels around them. Everything else fades out with
   distance up to `reach`. A 3D lookup table doesn't work: Discord's greys
   are a few levels apart with targets further apart than that, more than an
   interpolated table of any sensible size resolves. So the shader evaluates
   the mapping per pixel from a constant buffer of lines (at most 136), and
   `theme.rs` keeps a Rust copy that the tests check, plus a copy of the
   shader's loop over the packed buffer. The pass reads the saved copy of the
   app's frame, now bound as a shader resource, and writes every pixel of the
   back buffer, both when the app presents and when the overlay redraws.
   Composition swap chains are unpremultiplied first. A watcher thread reloads
   the theme when the file changes and saves the panel's edits within half a
   second. Both it and the plugin switches write the file through one locked
   read-modify-write. The panel's Theme tab edits the list with colour
   pickers and can list the colours covering most of the window, read back
   from the untouched frame, to add with a click. Images change too where
   their colours fall near the listed ones; muted colours inside the box
   from the darkest to the lightest listed colour move a little.
6. **Anchoring.** Use UI Automation control bounds to dock overlay buttons next
   to Discord's own controls. `ferrocord-ui` looks up Phoenix's stable
   automation IDs on a background MTA thread, only while the overlay is
   visible. It refreshes shortly after a Discord frame and once a second while
   idle; UI Automation calls have a one-second timeout and never run under the
   overlay state lock. When an anchor or its neighbouring controls move, the
   overlay redraws. Bounds are kept in screen pixels and converted to client
   egui points at draw time. The message-history button sits 8 points before
   the row containing `tb-pins`, centred on that row; controls in other rows
   (such as the channel title) don't block it, and it is omitted if there is
   no room. It draws a line-based bin icon and a red count badge, and opens the
   current-channel history tab below the button. The Ferrocord menu
   (plugins and theme) has its own button in the title bar, 12 points left
   of Inbox and Help. Those have no `AutomationId`, so the anchor is the
   rightmost button among the `workspace` pane's children near its top.
   Deleted and edited messages open in a separate window from the menu.
   Panels sit above the docked buttons. The GPUI testbed now models
   Phoenix's header and a member-list toggle that moves its controls.

   The placement and anchor logic is covered by 40 passing `ferrocord-ui`
   tests, and Clippy passes with warnings denied. The handoff reported that
   the testbed found the anchor and placed the button correctly. In this
   continuation, the testbed process loaded the DLL but did not expose a
   window to the desktop, so the icon, hover, click, panel placement, and
   moving-header behavior could not be rechecked visually. The count badge
   also still needs a live proxy or pipe stand-in. Direct Discord runtime
   verification remains outstanding. UI Automation makes GPUI build its
   accessibility tree on every frame after the first query; queries stop when
   the overlay is hidden, but the tree itself may keep a small ongoing cost.
7. **Ship.** `ferrocord launch` loads the DLL when `[ui] enabled = true`;
   holding Shift while launching skips it. Install and uninstall cover it,
   the README's "can't add UI" line changes, and CI builds the crate.

## Linux

The panels, anchoring rules, tinting and proxy protocol are shared. What
Windows does through D3D11, the window procedure and UI Automation lives in
`crates/ferrocord-ui/src/linux/` and `anchor/atspi.rs`:

- **Loading.** The launcher puts `libferrocord_ui.so` in `LD_PRELOAD`. It
  wakes only in `discord-phoenix`, takes itself out of the environment, and
  replaces that executable's own `dlsym` and `getenv` imports.
- **Drawing.** Phoenix finds Vulkan through `dlsym`, so `vkQueuePresentKHR` is
  ours: each frame is copied, then redrawn with the tints and the overlay.
  Phoenix presents nothing while its own picture stays the same, so to redraw
  on its own the overlay sends the window an `Expose` event, takes it back on
  the drawing thread, and presents the copied frame again itself.
- **Input.** The two libxcb calls that hand over events. Phoenix gets keys and
  the pointer as XInput 2 events. Pointer moves over the overlay reach the app
  at a point outside the window, so its hover ends and its wheel stays in
  step. `WAYLAND_DISPLAY` is hidden from it, which keeps it on X11.
- **Controls.** AT-SPI, with the same ids as UI Automation. Phoenix only
  registers while the desktop's accessibility switch is on. That switch is
  desktop-wide and saved, so the overlay doesn't touch it. A relay in the
  process (`linux/bus.rs`) answers that one question for Discord alone.
- **Proxy link.** A Unix socket, `$XDG_RUNTIME_DIR/ferrocord-ui.sock`, for the
  user's own programs only.

## Risks

- Code inside the process is far easier for Discord to see than a proxy. The
  overlay stays opt-in and separate from the proxy-only install.
- Antivirus may flag the unsigned DLL and the launcher that loads it.
- A GPUI move to D3D12 (Phoenix already imports `d3d12.dll`) would need new
  hooks. The testbed catches that early.
