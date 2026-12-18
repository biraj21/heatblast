//! Making every way of quitting ask first while agents run or files have
//! unsaved edits.
//!
//! Cmd-Q, the Quit menu item and closing the window reach the workspace's
//! `confirm_quit`. macOS also quits apps itself: Quit in the Dock, logging
//! out, restarting, `osascript -e 'quit app "Heatblast"'`. It asks the app
//! delegate's `applicationShouldTerminate:` first, which GPUI doesn't
//! implement, so [`install`] adds it: a quit that wasn't confirmed is
//! cancelled and handed to the workspace to ask about, as Terminal does.
//! Once confirmed, [`allow`] lets the quit through.

use std::sync::atomic::{AtomicBool, Ordering};

static ALLOWED: AtomicBool = AtomicBool::new(false);

/// Lets the next quit through: what to call just before quitting once the
/// user has agreed, or there was nothing to ask about.
pub fn allow() {
    ALLOWED.store(true, Ordering::SeqCst);
}

/// Whether quitting was agreed to.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn allowed() -> bool {
    ALLOWED.load(Ordering::SeqCst)
}

/// Asks before macOS quits the app. Each quit it starts that wasn't agreed
/// to calls `ask` instead, on the main thread, outside any GPUI update.
#[cfg(target_os = "macos")]
pub fn install(ask: futures::channel::mpsc::UnboundedSender<()>) {
    use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
    use objc2::sel;
    use std::sync::OnceLock;

    static ASK: OnceLock<futures::channel::mpsc::UnboundedSender<()>> = OnceLock::new();
    if ASK.set(ask).is_err() {
        return;
    }

    // NSApplicationTerminateReply
    const CANCEL: usize = 0;
    const NOW: usize = 1;
    extern "C-unwind" fn should_terminate(_: &AnyObject, _: Sel, _: *mut AnyObject) -> usize {
        if allowed() {
            return NOW;
        }
        // With nothing to ask, never stand in the way.
        match ASK.get().map(|ask| ask.unbounded_send(())) {
            Some(Ok(())) => CANCEL,
            _ => NOW,
        }
    }

    let Some(class) = AnyClass::get(c"GPUIApplicationDelegate") else {
        log::warn!("no GPUI app delegate, so quitting from the Dock won't ask first");
        return;
    };
    let types = c"Q@:@";
    // SAFETY: the function matches the selector's signature and the type
    // encoding: it returns an NSUInteger and takes self, _cmd and the app.
    // `class_addMethod` adds nothing if the class has the method already.
    let added = unsafe {
        let imp: Imp = std::mem::transmute::<
            extern "C-unwind" fn(&AnyObject, Sel, *mut AnyObject) -> usize,
            Imp,
        >(should_terminate);
        objc2::ffi::class_addMethod(
            class as *const AnyClass as *mut AnyClass,
            sel!(applicationShouldTerminate:),
            imp,
            types.as_ptr(),
        )
    };
    if !added.as_bool() {
        log::warn!("GPUI handles applicationShouldTerminate: itself now; not replacing it");
    }
}

#[cfg(not(target_os = "macos"))]
pub fn install(_: futures::channel::mpsc::UnboundedSender<()>) {}
