# Files

- [UI overlay architecture](architecture.md) - How ferrocord-ui is injected into Discord Phoenix, the two ways it draws (swap-chain Present hooks and a DirectComposition layer), window subclassing, the repaint model, rendering isolation, the panic guard, ui.log and the diagnostic import hooks.
- [Overlay panels, input routing and docked buttons](panel-input-and-docking.md) - The egui menu, messages panel and edit-history windows, how pointer events are split between the overlay and the app, the Ctrl+Shift+F12 hotkey, and how UI Automation anchors and dock geometry place buttons beside Discord's own controls.
- [Proxy–overlay link protocol](proxy-link.md)
- [Themes, recolouring and text tinting](themes-and-tinting.md) - The [ui.theme] palette format, how the GPU recolour mapping works, the file-watch thread that keeps the theme in step with config.toml, the mirror copy of Phoenix's composition surface, and the red and gold tinting of ghost and keyword text.
