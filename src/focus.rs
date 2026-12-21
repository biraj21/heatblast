//! Whether a view has the keyboard, for drawing a caret or a focused
//! highlight. Holding focus isn't enough: a window keeps its focused view
//! while another window or app is in front, and keys go there instead. So
//! a view only looks focused while its window is the active one, as in
//! other Mac apps, and the terminal's cursor goes hollow like Terminal's
//! and Ghostty's. GPUI draws the window again when that changes.

use gpui::{FocusHandle, Window};

/// Whether keys typed now reach `handle`'s view.
pub fn has_keyboard(handle: &FocusHandle, window: &Window) -> bool {
    window.is_window_active() && handle.is_focused(window)
}
