//! Shortcuts that belong to the system: Fn (the Globe key) with a key on a
//! Mac, and the Windows key with one on Windows.
//!
//! macOS opens the emoji panel with Fn-E and starts dictation with Fn-D
//! through items it adds to the Edit menu itself, and other shortcuts can be
//! set for menu items in System Settings. AppKit asks the window about a key
//! first and the menu bar after, but GPUI types an Fn key nothing took, `e`
//! for Fn-E, and says it was handled, so the menu bar was never asked. Here,
//! once neither a binding nor a view took the key, it's kept from being
//! typed and handed to the menu bar, which finds what it's for, if anything.
//! No key is named, so whichever shortcuts are set work.
//!
//! Shortcuts set system-wide, by macOS or by another app, are taken before
//! any window sees them. Fn with an arrow or Delete reaches GPUI as Home,
//! Page Up and so on, without Fn. With Cmd, Ctrl or Option too, GPUI leaves
//! the menu bar its turn at what no view took (a terminal takes most Ctrl
//! and Option keys). So none of those come here.
//!
//! On Windows a combination the shell didn't want would type its letter,
//! as Windows makes a character of it all the same. It's kept from that.
//! Fn itself never reaches an app there or on Linux: the keyboard handles
//! it. On Linux GPUI types nothing while Super is held.

use gpui::{App, Keystroke};

/// Whether this is a shortcut and never text, whatever it would type.
fn is_shortcut(keystroke: &Keystroke) -> bool {
    // Fn pressed alone is a key of its own on a Mac, with no name but with Fn
    // held. What it does, such as changing the input source, is up to the
    // system's text input, which gets the keys that aren't handled.
    if !keystroke.key.starts_with(|c: char| !c.is_control()) {
        return false;
    }
    let m = &keystroke.modifiers;
    if cfg!(target_os = "macos") {
        m.function && !m.control && !m.alt && !m.platform
    } else {
        m.platform
    }
}

/// Keeps shortcuts that nothing in Heatblast took from being typed, in any
/// window and whatever has the keyboard, and calls `pass_on` with each.
pub fn install(cx: &mut App, pass_on: impl Fn(&mut App) + 'static) {
    cx.observe_keystrokes(move |event, _, cx| {
        // An action here is the binding that took the key. A key a view took
        // isn't observed at all.
        if event.action.is_none() && is_shortcut(&event.keystroke) {
            // GPUI types only what wasn't handled.
            cx.stop_propagation();
            pass_on(cx);
        }
    })
    .detach();
}

/// Has the menu bar act on the key being pressed, as AppKit would have.
///
/// It's asked from a task of its own rather than here: a menu item's action
/// may be one of Heatblast's, and GPUI borrows the app to run it, which the
/// caller holds.
#[cfg(target_os = "macos")]
pub fn to_menu_bar(cx: &mut App) {
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, Bool};
    use objc2::{class, msg_send};

    // NSEventTypeKeyDown
    const KEY_DOWN: usize = 10;

    // SAFETY: GPUI's app runs on the main thread, where AppKit expects this.
    // `sharedApplication` returns the app object, which exists for the life
    // of the process, and `currentEvent` an event or nil, which `retain`
    // takes and which is kept for the task. `type` is an NSUInteger.
    let event = unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let event: *mut AnyObject = msg_send![app, currentEvent];
        Retained::retain(event).filter(|event| {
            let kind: usize = msg_send![&**event, type];
            kind == KEY_DOWN
        })
    };
    let Some(event) = event else {
        return;
    };
    cx.spawn(async move |_| {
        // SAFETY: a GPUI foreground task runs on the main thread, with the
        // app not borrowed. `mainMenu` is a menu or nil, which answers any
        // message with zero, and `performKeyEquivalent:` takes an NSEvent, a
        // key press as checked above, and returns a BOOL.
        unsafe {
            let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            let menu: *mut AnyObject = msg_send![app, mainMenu];
            if !menu.is_null() {
                let _: Bool = msg_send![menu, performKeyEquivalent: &*event];
            }
        }
    })
    .detach();
}

/// The shell had its turn before the window did.
#[cfg(not(target_os = "macos"))]
pub fn to_menu_bar(_: &mut App) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_system_s_combinations_are_kept_from_typing() {
        let is = |keys: &'static str| is_shortcut(&Keystroke::parse(keys).unwrap());
        for typed in ["e", "shift-e", "ctrl-e", "alt-e", "pageup", "home"] {
            assert!(!is(typed), "{typed}");
        }
        if cfg!(target_os = "macos") {
            for keys in ["fn-e", "fn-j", "fn-shift-e", "fn-space"] {
                assert!(is(keys), "{keys}");
            }
            // Fn by itself, as GPUI reports it.
            let alone = Keystroke {
                modifiers: gpui::Modifiers::function(),
                ..Default::default()
            };
            assert!(!is_shortcut(&alone));
            // GPUI gives the menu bar its turn at these.
            for keys in ["cmd-e", "fn-cmd-e", "fn-ctrl-e", "fn-alt-e"] {
                assert!(!is(keys), "{keys}");
            }
        } else {
            assert!(is("super-j"));
            assert!(is("super-shift-j"));
        }
    }
}
