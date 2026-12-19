# UI overlay launch handoff

## Goal and hard constraint

Fix the phase 7 in-process overlay launch on Discord Canary Phoenix. The user
explicitly said to use only the Canary installation under
`C:\Users\bkoll\AppData\Local\DiscordCanary` and never use the regular Discord
app. Keep that constraint for every process inspection, launch, restart, and
runtime check.

The tested Phoenix executable is:

```text
C:\Users\bkoll\AppData\Local\DiscordCanary\phoenix-2.0.102028\DiscordCanary.exe
```

The regular Discord app is separately running at
`C:\Users\bkoll\AppData\Local\Discord\phoenix-2.0.101989\Discord.exe` (PID
11244 at the last inspection). It has not been used or closed.

## Current runtime state

- `[ui] enabled = true` is set in `%LOCALAPPDATA%\ferrocord\config.toml`.
- Ferrocord is listening on `127.0.0.1:47380`, PID 2988 at last inspection.
- Canary PID 27936 is running from the exact path above, started with the
  stage 9 build (option B, composition layer):

  ```powershell
  & 'C:\dev\ferrocord\target\phase7-stage9\release\ferrocord.exe' launch -- 'C:\Users\bkoll\AppData\Local\DiscordCanary\phoenix-2.0.102028\DiscordCanary.exe'
  ```

- Do not overwrite `target\phase7-stage9\release\ferrocord_ui.dll` while
  Canary is running; Windows has it loaded. Use a fresh `CARGO_TARGET_DIR` for
  another DLL build, or stop that Canary PID first.

## What the logs prove

Log: `C:\Users\bkoll\AppData\Local\ferrocord\ui.log`.

Latest Canary entries for PID 27964 say:

```text
proxy link connected
DXGI factory vtable ... hooked for HWND, CoreWindow, and composition chains
DXGI factory vtable ... hooked for HWND, CoreWindow, and composition chains
DXGI factory vtable ... hooked for HWND, CoreWindow, and composition chains
DXGI media factory vtable ... hooked for composition surfaces
new application swap-chain vtable ... hooked
swap-chain vtable ... patched: Present ..., ResizeBuffers ...
hooks installed
UI Automation client ready
```

There is no subsequent `swap chain ... buffers ...`, `hotkey hook installed`,
or `attached to window` entry for PID 27964. The UI remains unresponsive to
Ctrl+Shift+F12.

Important: the `new application swap-chain` entry appears synchronously during
`hooks::install` before the `hooks installed` entry. In the current code,
`patch_vtable` creates a throwaway composition swap chain after patching our
factory. That log entry is from the throwaway chain; it does not prove Canary's
own swap chain was intercepted. No later real chain creation or Present callback
has been observed.

Canary's process modules include `d3d11.dll`, `dxgi.dll`, `dcomp.dll`,
`d3d12.dll`, `amdxx64.dll`, `amdenc64.dll`, and `amdihk64.dll`. This confirms
graphics components are loaded but does not establish which interface Canary
uses for its displayed frames.

Historical `ui.log` entries from earlier development runs (for example PIDs
28044 and 25032) do show successful Present callbacks, window attachment, and
hotkey-hook installation against the GPUI testbed. The current Canary runtime
does not.

## Changes already in the working tree

This is an uncommitted phase 7 working tree. Preserve the user's changes.

- `crates/ferrocord/src/config.rs`: parse `[ui] enabled` (defaults to false).
- `crates/ferrocord/src/main.rs`: pass UI enablement and Shift-skip state to
  launch; route the already-running-proxy branch through `start_client` too.
- `crates/ferrocord/src/launch.rs`: when UI is enabled, create the target
  suspended, load the adjacent DLL, wait for a named event from the hook
  installer, then resume the primary thread. The primary thread is identified
  by probing suspend counts on the process threads.
- `crates/ferrocord-ui/src/hooks.rs`: signal launcher readiness after hook
  installation; patch IDXGIFactory2/6/7 and IDXGIFactoryMedia factory vtables,
  and patch returned chain vtables for Present, Present1, and ResizeBuffers.
  It also hooks HWND, CoreWindow, composition, and composition-surface factory
  methods.
- `crates/ferrocord/Cargo.toml`: Windows API feature gates for the launcher.
- `.github/workflows/ci.yml`, `scripts/release.sh`: build/package the UI DLL on
  Windows.
- `README.md`: describe the optional overlay and its config.

The last stage 3 build completed successfully. `cargo fmt --check` and
`cargo check --locked -p ferrocord -p ferrocord-ui` passed. No test suite was run.

## Root cause found (2026-12-19, stage 4-7 diagnostic builds)

Diagnostic logging was added: `hooks.rs` (`diag` module, watchdog) and a new
`imports.rs` (log-only hooks on DiscordCanary.exe's own import table, plus
log-only DirectComposition probes). Runs with `target\phase7-stage{4..7}`
against the Canary exe above prove:

- Canary statically imports `CreateDXGIFactory1/2`, `D3D11CreateDevice`,
  `D3D12CreateDevice`, `DCompositionCreateDevice/3` and
  `CreateDirect3D11SurfaceFromDXGISurface`.
- Its DXGI factories all share the vtable we patch (`dxgi.dll+0xd1e08`), but it
  **never calls any CreateSwapChain\* method and never calls Present**. Every
  patched slot stays intact (AMD's `amdihk64.dll` does not overwrite them).
- Its renderer is **DirectComposition surfaces, not a swap chain**:
  1. `D3D11CreateDevice(WARP, BGRA)` → `DCompositionCreateDevice3` asking for
     `IDCompositionDesktopDevice`.
  2. `CreateTargetForHwnd` on the `Zed::Window` HWND twice (topmost true and
     false).
  3. `CreateSurfaceFactory` with the real AMD D3D11 device (driver UNKNOWN,
     flags 0x828).
  4. `SurfaceFactory::CreateVirtualSurface` 1x1, B8G8R8A8, premultiplied (it is
     later resized to the client area).
  5. Each frame: `BeginDraw(dirty rect, IID_ID3D11Texture2D)` → a texture from
     DComp's atlas plus an offset, then `EndDraw`. That is roughly 50 per second,
     mostly small dirty rects (for example (88,304)-(122,338) at offset (1,1)).
- Device-level `Commit` hook count stays 0, so Commit goes through another
  interface pointer of the device object.

So the Present-hook overlay can never attach to Phoenix. This is case 3 below.
The GPUI testbed uses a composition swap chain, which is why it worked there.

## Options for drawing on Phoenix

A. **Draw in an EndDraw hook**: paint the overlay into the BeginDraw texture
   at the returned offset, clipped to the dirty rect. This is cheap to hook,
   but the overlay only refreshes where the app redraws. Changing the overlay
   needs our own BeginDraw calls, and pixels the app painted underneath are lost
   once we cover them. Recolour (theme) fits this path naturally, because it
   rewrites app pixels anyway.
B. **Own composition layer (recommended for the overlay)**: add a visual
   with our own `CreateSwapChainForComposition` swap chain as content on top of
   the app's root visual, committed through the app's DComp device. The existing
   egui renderer then keeps presenting to a swap chain we own. That requires
   hooking `IDCompositionTarget::SetRoot` or `IDCompositionVisual::AddVisual`
   to find the root visual. DComp allows only one topmost target per HWND, and
   Phoenix already made one, so a separate target of our own is unlikely to
   work.

## Option B implemented (stage 8-9)

- `layer.rs` (new): `imports.rs` hands each app `CreateTargetForHwnd` result
  to `layer::on_target`, which hooks `IDCompositionTarget::SetRoot` (slot 3).
  The SetRoot hook gives the target our wrapper visual in place of the app's
  root. The app's root is the wrapper's first child, and our visual (content: our
  own composition swap chain on our own D3D11 device) sits above it. All of
  this happens inside the app's SetRoot call, so the app's own Commit carries
  it; we never commit on its device. Our visual lives in the topmost target's
  tree when that one gets a root.
- `window::adopt` subclasses the window and installs the hotkey hook without a
  Present. It works from any thread: when called off the UI thread, it installs
  WH_GETMESSAGE on the window's thread and attaches from there. On Phoenix the
  DComp calls come on the UI thread, so it attaches immediately.
- `overlay::repaint` uses the layer when the window has one. It resizes the
  swap chain to the client area (`hooks::resize_original`), clears it to
  transparent, runs and draws egui, and presents (`hooks::present_original`),
  all under the overlay lock, which keeps our device's context to one thread.
  The app's `EndDraw` calls `anchor::refresh` so docked buttons follow the
  app's controls.
- Not in layer mode yet: the theme recolouring and the panel's "sample
  colours" (both need the app's pixels; that is option A, an EndDraw-time
  pass).
- Stage 9 on Canary logs: SetRoot hooked, app root wrapped on the topmost
  target with our layer on top, window attached, hotkey hook on the UI thread,
  layer resized to 1811x990. No errors. **Still needs a visual check**: the
  screen was locked during the run, so nothing on screen was confirmed. Next:
  check that the docked button shows, Ctrl+Shift+F12 toggles the panel, and
  clicks reach the overlay and the app.

## Original next debugging step (now answered)

Do not add another guessed vtable patch without locating the actual call path.
Instrument the real process boundary so the next Canary run reports which path
creates/presents the visible frame. The current evidence narrows the break to
the gap between successful DLL initialization and the first real Present
callback; the factory callback seen so far is only for Ferrocord's dummy chain.

In particular, determine whether Canary:

1. creates its visible chain before the Present hook is active, despite the
   suspended launch;
2. obtains its factory through a path/interface not covered by the patched
   factory vtables;
3. presents through a different API/interface (including D3D12 or a different
   DXGI interface pointer); or
4. runs the visible renderer in another process.

Add diagnostic logging for each factory method hit and each actual returned
chain, including the owning PID, interface/vtable, device type, HWND, and
Present/Present1 function addresses. Distinguish the dummy chain explicitly
from app-created chains. Use the Canary executable above for any live test and
leave the regular Discord process untouched.
