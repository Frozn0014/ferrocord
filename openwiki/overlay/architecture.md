---
type: architecture
title: UI overlay architecture
description: How ferrocord-ui is injected into Discord Phoenix, the two ways it draws (swap-chain Present hooks and a DirectComposition layer), window subclassing, the repaint model, rendering isolation, the panic guard, ui.log and the diagnostic import hooks.
tags: [overlay, ferrocord-ui, directcomposition, dxgi, hooks, egui]
verified:
  - by: openwiki/0.10.1
    at: 2026-12-20T01:26:21.182Z
sources:
  - id: openwiki-source-93691d7629800d469045df11
    resource: repo://crates/ferrocord-ui/src/guard.rs
  - id: openwiki-source-bf70faca712d93e3cc5c9bc8
    resource: repo://crates/ferrocord-ui/src/hooks.rs
  - id: openwiki-source-5582fc4e81546bd60360cc14
    resource: repo://crates/ferrocord-ui/src/imports.rs
  - id: openwiki-source-ff4d67a021bf196cdae4b02d
    resource: repo://crates/ferrocord-ui/src/layer.rs
  - id: openwiki-source-6c5089df04b7756665c945c1
    resource: repo://crates/ferrocord-ui/src/lib.rs
  - id: openwiki-source-e86bb3ca81f5bffa2eaafc77
    resource: repo://crates/ferrocord-ui/src/log.rs
  - id: openwiki-source-ce49f1eb01333cfbdfd0be1c
    resource: repo://crates/ferrocord-ui/src/overlay.rs
  - id: openwiki-source-6293d1a49bbe414387ab8639
    resource: repo://crates/ferrocord-ui/src/render.rs
  - id: openwiki-source-283d5cc74ee39ea13deb12e6
    resource: repo://crates/ferrocord-ui/src/window.rs
generated: { by: "claude-code", at: "2026-12-20T01:26:21.182Z" }
---

# UI overlay architecture

`ferrocord-ui` is a Windows-only `cdylib`, `ferrocord_ui.dll`, that the launcher loads into the Discord process (see [Install and launch](../operations/install-and-launch.md)). It draws an egui UI on top of the app's window. On other targets the crate builds to an empty library so the workspace still checks. Subsystems have their own pages: [proxy link](proxy-link.md), [panel, input and docking](panel-input-and-docking.md) and [themes and tinting](themes-and-tinting.md).

## Startup

`DllMain` runs only on `DLL_PROCESS_ATTACH` and does very little under the loader lock: it disables thread-library calls, pins the module so it can never unload (the patched vtables point into it), and starts the threads for hook installation (`hooks::install`), the proxy link, the theme watcher (`recolor`) and the UI Automation anchor search (`anchor`).

`hooks::install` patches the graphics vtables, logs diagnostics, installs the import hooks, then signals the launcher's named event from `FERROCORD_UI_READY_EVENT` so the suspended Phoenix thread can resume only after the hooks exist. If the variable is absent (not launched suspended) it logs that and continues. A watchdog thread is started afterwards.

## Two ways of drawing

Which path is used depends on how the host app presents frames.

### Swap-chain hooks (GPUI testbed)

`hooks` makes a throwaway composition swap chain, reads its vtable, and points the `Present`, `Present1` and `ResizeBuffers` slots at the overlay's functions. Because every swap chain made with `CreateSwapChainForComposition` shares one vtable in `dxgi.dll`, this covers the app's own chain whether it was created before or after. The factory methods (HWND, core window, composition, surface handle, and the media factory) are hooked too, so chains from other creation paths get patched as they appear.

On each `Present` the hook calls `overlay::before_present`, which copies the app's untouched back buffer aside, runs egui and draws into the back buffer, then lets the original `Present` go. `Present` calls flagged as tests are skipped. On `DEVICE_REMOVED` or `DEVICE_RESET` the overlay forgets that swap chain. `ResizeBuffers` first drops the overlay's views, since resizing fails while anyone holds the old buffers.

A swap chain is matched to a window by the window whose procedure is currently running (GPUI draws inside its window procedure) provided the client size matches, falling back to the single unclaimed window of that size.

### DirectComposition layer (Phoenix)

Phoenix renders into `IDCompositionVirtualSurface` objects and never calls `Present` or any `CreateSwapChain*` method, so the swap-chain hooks never see a frame. `docs/ui-overlay-handoff.md` records how this was established with the diagnostic hooks. The `layer` module therefore adds its own layer in the app's composition tree:

```text
target (the app's, on its window)
└── wrapper visual (ours)
    ├── the app's root visual
    └── our visual, above it, showing our own composition swap chain
```

The flow:

1. The import hooks see the app call `CreateTargetForHwnd` and pass the target to `layer::on_target`, which patches the `IDCompositionTarget` vtable's `SetRoot` slot (once; a different vtable is refused).
2. When the app calls `SetRoot`, the hook creates the wrapper visual, adds the app's root and then ours above it, and gives the target the wrapper instead. This happens inside the app's own call, so the app's commit carries the change and the overlay never commits on the app's device. If setting the wrapper fails, the app's own root is given back.
3. The layer's swap chain is created on the overlay's own D3D11 device (hardware, falling back to WARP) and sized to the client area. It is cleared and presented so it is transparent until the overlay first draws. Passing a null root drops the layer with it.
4. If the app has two targets for one window, the overlay is hosted in the topmost target's tree when that one gets a root.
5. After `SetRoot`, `window::adopt` subclasses the window.

The overlay presents its own swap chain whenever its content changes, independent of the app's frames. After each of the app's `EndDraw` calls, `layer::app_drew` refreshes the docked-button anchors.

## Windows

The `window` module finds GPUI's `Zed::Window` top-level windows, subclasses their window procedure and installs a `WH_GETMESSAGE` hook that catches the hotkey, because GPUI handles key presses before dispatching them. All window state is thread-local to the UI thread, so there are no locks and a `Present` from another thread finds no windows.

- **Adoption.** The swap-chain path attaches from the `Present` hook. The layer path calls `adopt`, which attaches immediately if on the window's thread, otherwise queues the handle and posts `WM_NULL` so the window's message hook attaches it.
- **Procedure.** The subclass procedure passes messages to `input::handle` under the panic guard, calls the original procedure unless the overlay consumed the message, and runs any deferred repaint once no app procedure is on the stack. `WM_NCDESTROY` restores the original procedure (only if nobody subclassed after) and forgets the window.
- **Visibility.** One flag shows or hides the overlay in every window. Showing it also opens the panel.

## Repaint model

GPUI only presents when its own UI changes, so the overlay cannot wait for a frame to show a hover or click. Redraws are requested through a registered window message (`ferrocord-ui.repaint`) which several requests coalesce into one. It can be posted from any thread, and the proxy link uses it when the data changed. If one of the app's procedures is running, the redraw is deferred until it returns, so the overlay never re-presents in the middle of an app frame. egui's requests to run again later become a window timer, never sooner than about one frame (16 ms).

In swap-chain mode a repaint copies the saved image back into the buffer, draws and calls the original `Present`. In layer mode it clears the layer's own swap chain, resizes it if the client area changed, draws, and presents.

## Rendering isolation

`render` draws egui meshes with D3D11 without touching the app's pipeline state: drawing happens inside a device-context state object of the overlay's own, swapped in and out, which restores every binding the app had. egui colours and textures are premultiplied, and the swap chain is premultiplied `B8G8R8A8_UNORM`, so blending is `ONE, INV_SRC_ALPHA` with no colour conversion. Theme recolouring and deleted-message tinting happen in the same frame; see [Themes and tinting](themes-and-tinting.md).

## Failure containment and logging

`guard::guarded` wraps every hook body in `catch_unwind`. After the first panic a global flag turns the overlay off until the app restarts: hooks only forward to the app's own code, and the window procedure just calls the original. The proxy link thread also catches panics and stops itself.

`log.rs` appends to `%LOCALAPPDATA%\ferrocord\ui.log` as `<unix seconds> [pid N] message`, because the host app has no console.

## Diagnostic import hooks

`imports::install` patches the host executable's own import table for the DXGI factory creators, `D3D11CreateDevice`, `D3D12CreateDevice` and the three DirectComposition device creators. Most of them only log and forward; they report which factories, devices and composition objects the app makes. The `DCompositionCreateDevice*` hooks additionally probe commits, surfaces and `BeginDraw`/`EndDraw`, and the target-creation hook is what feeds `layer::on_target`. This works because the launcher loads the DLL into the suspended process, before the app's own code has run.
