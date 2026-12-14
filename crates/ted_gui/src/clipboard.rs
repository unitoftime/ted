//! The Wayland clipboard, reached through the window's own connection. arboard has no way to
//! use the standard Wayland clipboard, so under Wayland it goes through the X11 bridge, which
//! some compositors (mutter) fail to hand across to Wayland apps.

use ted_core::kill_ring::{set_clipboard_backend, SystemClipboard};
use winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
use winit::window::Window;

struct WaylandClipboard(smithay_clipboard::Clipboard);

impl SystemClipboard for WaylandClipboard {
    /// Wayland only lets the focused window read: unfocused, this returns `None`.
    fn get_text(&mut self) -> Option<String> {
        self.0.load().ok()
    }

    fn set_text(&mut self, text: &str) {
        self.0.store(text);
    }
}

/// Routes the system clipboard through `window`'s Wayland connection, when it has one.
/// [`uninstall`] must run before the event loop, which owns the connection, is dropped.
pub fn install(window: &Window) {
    let Ok(handle) = window.display_handle() else { return };
    let RawDisplayHandle::Wayland(wayland) = handle.as_raw() else { return };
    // SAFETY: the display is winit's live connection, and `uninstall` drops the clipboard
    // before the event loop closes it.
    let clipboard = unsafe { smithay_clipboard::Clipboard::new(wayland.display.as_ptr()) };
    set_clipboard_backend(Some(Box::new(WaylandClipboard(clipboard))));
}

pub fn uninstall() {
    set_clipboard_backend(None);
}
