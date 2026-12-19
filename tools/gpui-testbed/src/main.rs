//! A GPUI window that looks a little like Discord, for developing
//! `ferrocord-ui` without touching Discord.
//!
//! Set `FERROCORD_UI_DLL` to the built `ferrocord_ui.dll` and the testbed
//! loads it before opening its window:
//!
//! ```powershell
//! $env:FERROCORD_UI_DLL = "C:\dev\ferrocord\target\debug\ferrocord_ui.dll"
//! cargo run
//! ```

use gpui::{
    App, Bounds, Context, MouseButton, Role, Window, WindowBounds, WindowOptions, div, prelude::*,
    px, rgb, size,
};
use gpui_platform::application;

struct Testbed {
    clicks: u32,
    members: bool,
}

impl Render for Testbed {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .size_full()
            .bg(rgb(0x121214))
            .text_color(rgb(0xdbdee1))
            .child(
                // Server list
                div().w(px(72.)).h_full().bg(rgb(0x0b0b0d)),
            )
            .child(
                // Channel list
                div()
                    .w(px(240.))
                    .h_full()
                    .bg(rgb(0x18181b))
                    .p_3()
                    .child("# general"),
            )
            .child(
                // Chat
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .child(self.header(cx))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .p_4()
                            .gap_2()
                            .child("ferrocord testbed")
                            .child(format!("Clicked {} times", self.clicks))
                            .child(
                                div()
                                    .id("click")
                                    .w(px(160.))
                                    .p_2()
                                    .rounded_md()
                                    .bg(rgb(0x5865f2))
                                    .text_color(rgb(0xffffff))
                                    .child("Click to redraw")
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.clicks += 1;
                                            cx.notify();
                                        }),
                                    ),
                            ),
                    ),
            )
            .when(self.members, |this| {
                this.child(
                    // Member list
                    div()
                        .w(px(240.))
                        .h_full()
                        .bg(rgb(0x18181b))
                        .p_3()
                        .child("Members"),
                )
            })
    }
}

impl Testbed {
    /// A channel header like Phoenix's: the channel's name, then a row of
    /// buttons exposed to UI Automation the way Phoenix exposes them, its
    /// Pinned Messages button with the `AutomationId` `tb-pins` that the
    /// overlay docks a button beside. Hiding the member list moves the row.
    fn header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let button = |id: &'static str, label: &'static str, glyph: &'static str| {
            div()
                .id(id)
                .role(Role::Button)
                .aria_label(label)
                .size(px(32.))
                .flex()
                .items_center()
                .justify_center()
                .rounded_md()
                .text_color(rgb(0xb5bac1))
                .hover(|s| s.bg(rgb(0x232328)))
                .child(glyph)
        };
        div()
            .id("channel-header")
            .role(Role::Group)
            .aria_label("Channel header")
            .h(px(49.))
            .flex()
            .flex_none()
            .items_center()
            .px_4()
            .gap_2()
            .border_b_1()
            .border_color(rgb(0x232328))
            .child("# general")
            .child(div().flex_1())
            .child(button("threads", "Threads", "#"))
            .child(button("pins", "Pinned Messages", "P").accessibility_id("tb-pins"))
            .child(
                button("members", "Hide Member List", "M").on_click(cx.listener(
                    |this, _, _, cx| {
                        this.members = !this.members;
                        cx.notify();
                    },
                )),
            )
    }
}

/// Loads the DLL named by `FERROCORD_UI_DLL`, if set. It stays loaded for the
/// life of the process.
#[cfg(windows)]
fn load_overlay() {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;

    let Some(path) = std::env::var_os("FERROCORD_UI_DLL") else {
        return;
    };
    let wide: Vec<u16> = path.encode_wide().chain(Some(0)).collect();
    // SAFETY: `wide` is a NUL-terminated UTF-16 path that outlives the call.
    let module = unsafe { LoadLibraryW(wide.as_ptr()) };
    if module.is_null() {
        eprintln!(
            "couldn't load {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
    } else {
        eprintln!("loaded {}", path.display());
    }
}

#[cfg(not(windows))]
fn load_overlay() {}

fn main() {
    load_overlay();
    application().run(|cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(900.), px(600.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |_, cx| {
                cx.new(|_| Testbed {
                    clicks: 0,
                    members: true,
                })
            },
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
