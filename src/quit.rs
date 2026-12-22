//! Making every way of quitting ask first while agents run or files have
//! unsaved edits.
//!
//! Cmd-Q, the Quit menu item and closing the window reach the workspace's
//! `confirm_quit`. macOS also quits apps itself: Quit in the Dock, logging
//! out, restarting, `osascript -e 'quit app "Heatblast"'`. It asks the app
//! delegate's `applicationShouldTerminate:` first, which GPUI doesn't
//! implement, so [`install`] adds it. A quit that wasn't confirmed is put
//! off ("terminate later") and handed to the workspace to ask about, as
//! Terminal does; the answer goes back to macOS through [`quit`] or
//! [`cancelled`]. Cancelling outright instead would make macOS report that
//! Heatblast stopped a logout even when there was nothing to ask about.

use std::sync::atomic::{AtomicBool, Ordering};

use gpui::App;

static ALLOWED: AtomicBool = AtomicBool::new(false);

/// macOS is waiting for an answer to a quit it started.
static PENDING: AtomicBool = AtomicBool::new(false);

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

/// Quits, now that it's agreed or there's nothing to ask about. If macOS
/// started the quit (logout, the Dock) and is waiting, it's told yes, so a
/// logout or restart goes on; otherwise the app quits itself.
pub fn quit(cx: &mut App) {
    allow();
    if !reply(true, cx) {
        cx.quit();
    }
}

/// The quit was called off. If macOS started it, it's told no, which
/// cancels the logout or restart that asked.
pub fn cancelled(cx: &mut App) {
    reply(false, cx);
}

/// Answers the quit macOS is waiting on, if it is. The answer is sent from
/// a task of its own rather than here: told yes, AppKit quits at once and
/// GPUI's quit handler borrows the app, which the caller holds. GPUI's own
/// `quit` waits for the same reason.
fn reply(quit: bool, cx: &mut App) -> bool {
    if !PENDING.swap(false, Ordering::SeqCst) {
        return false;
    }
    cx.spawn(async move |_| send_reply(quit)).detach();
    true
}

/// What `applicationShouldTerminate:` answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
enum Reply {
    /// `NSTerminateNow`: nothing to ask, or nobody to ask it.
    Now,
    /// `NSTerminateLater`: the workspace asks, and answers later.
    Later,
}

/// Whether a quit macOS started goes ahead now or waits for the workspace
/// to ask. `ask` hands the question over and says whether it could.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn should_terminate(allowed: bool, ask: impl FnOnce() -> bool) -> Reply {
    if allowed {
        Reply::Now
    } else if ask() {
        Reply::Later
    } else {
        // With nobody to ask, never stand in the way.
        Reply::Now
    }
}

#[cfg(target_os = "macos")]
fn send_reply(quit: bool) {
    use objc2::runtime::{AnyObject, Bool};
    use objc2::{class, msg_send};
    // SAFETY: this runs on the main thread, in a GPUI foreground task,
    // which is where AppKit expects it. `sharedApplication` returns the
    // app object, which exists for the life of the process, and
    // `replyToApplicationShouldTerminate:` takes a BOOL and returns void,
    // matching the types given here. It's sent only after
    // `applicationShouldTerminate:` answered "later" (`PENDING`), and once.
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let _: () = msg_send![app, replyToApplicationShouldTerminate: Bool::new(quit)];
    }
}

#[cfg(not(target_os = "macos"))]
fn send_reply(_: bool) {}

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
    const NOW: usize = 1;
    const LATER: usize = 2;
    extern "C-unwind" fn should_terminate_imp(_: &AnyObject, _: Sel, _: *mut AnyObject) -> usize {
        let reply = should_terminate(allowed(), || {
            // Set before sending, so an answer can't arrive before it.
            PENDING.store(true, Ordering::SeqCst);
            let sent = ASK.get().is_some_and(|ask| ask.unbounded_send(()).is_ok());
            if !sent {
                PENDING.store(false, Ordering::SeqCst);
            }
            sent
        });
        match reply {
            Reply::Now => NOW,
            Reply::Later => LATER,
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
        >(should_terminate_imp);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_quit_macos_starts_waits_only_when_someone_can_ask() {
        // Agreed already: quit now, without asking again.
        assert_eq!(should_terminate(true, || panic!("asked")), Reply::Now);
        // Handed to the workspace: wait for its answer, never cancel, so a
        // logout with nothing to ask about goes on once it says so.
        assert_eq!(should_terminate(false, || true), Reply::Later);
        // Nobody to ask: don't stand in the way.
        assert_eq!(should_terminate(false, || false), Reply::Now);
    }
}
