//! Which version this is, and finding and installing a newer one.
//!
//! On macOS that's Sparkle's job, the updater most Mac apps outside the App
//! Store use. It reads `appcast.xml` from the latest GitHub release as
//! Heatblast opens and every few hours after (`Info.plist` says where and how
//! often). When there's a newer version, it would open a window by itself;
//! here it only says so, and Heatblast shows a button, so nothing takes the
//! keyboard from a terminal. The button opens Sparkle's window, which has
//! what's new, and downloads and installs it if told to. An update is only
//! installed if it's signed with the same Apple certificate as this copy.
//!
//! To swap the app Sparkle asks it to quit as the Dock does, so `quit.rs` has
//! the workspace ask first while agents run or files have unsaved edits.
//! Told no, it installs the update once Heatblast quits, and opens it again.
//!
//! Sparkle is only in releases (`scripts/sign-macos.sh`), and is loaded from
//! the app rather than linked. A copy built from source has none, so it never
//! replaces itself with a release, and `cargo run` and the tests don't need it.

use std::rc::Rc;
use std::time::Duration;

use futures::StreamExt as _;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use gpui::{App, Global, SharedString, Task};

/// This version, from `Cargo.toml`, as is the one in the app's `Info.plist`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Opens the updater's window: the update on offer, or a check for one.
/// `false` if it couldn't yet, as the updater is busy looking by itself.
type Check = Rc<dyn Fn() -> bool>;

/// How often to try again while the updater is busy.
const BUSY: Duration = Duration::from_millis(100);

/// The version on offer, or `None` once it no longer is.
type Offers = UnboundedSender<Option<SharedString>>;

struct Updates {
    /// `None` when this copy can't update itself.
    check: Option<Check>,
    /// Opens the updater's window, once it can. There's only ever one, so
    /// asking again while it waits doesn't open the window twice.
    opening: Option<Task<()>>,
    on_offer: Option<SharedString>,
}

impl Global for Updates {}

/// Starts looking for updates, if this copy can update itself.
pub fn install(cx: &mut App) {
    let (offers, mut offered) = unbounded();
    install_with(start(offers), cx);
    cx.spawn(async move |cx| {
        while let Some(version) = offered.next().await {
            cx.update(|cx| offer(version, cx));
        }
    })
    .detach();
}

pub fn install_with(check: Option<Check>, cx: &mut App) {
    cx.set_global(Updates {
        check,
        opening: None,
        on_offer: None,
    });
}

/// Shows a version as on offer, or none.
pub fn offer(version: Option<SharedString>, cx: &mut App) {
    if let Some(version) = &version {
        log::info!("Heatblast {version} is available");
    }
    cx.global_mut::<Updates>().on_offer = version;
    cx.refresh_windows();
}

/// The newer version there is, while it's on offer: from when it's found
/// until it's installed, skipped or put off. One put off is found again at
/// the next check, or the next time Heatblast opens.
pub fn on_offer(cx: &App) -> Option<SharedString> {
    cx.try_global::<Updates>()?.on_offer.clone()
}

/// Whether this copy can update itself. One built from source can't.
pub fn can_check(cx: &App) -> bool {
    cx.try_global::<Updates>()
        .is_some_and(|updates| updates.check.is_some())
}

/// Shows the update on offer, or looks for one and says what it found. If
/// the updater is already looking by itself, that's once it's done: asked
/// before then, Sparkle does nothing.
///
/// It's opened from a task of its own rather than here: a window coming to
/// the front makes AppKit call GPUI, which borrows the app, and the caller
/// holds it.
pub fn check(cx: &mut App) {
    let check = cx.try_global::<Updates>().and_then(|u| u.check.clone());
    let Some(check) = check else { return };
    let opening = cx.spawn(async move |cx| {
        while !check() {
            cx.background_executor().timer(BUSY).await;
        }
    });
    // Drops the one before, which stops it if it's still waiting.
    cx.global_mut::<Updates>().opening = Some(opening);
}

#[cfg(target_os = "macos")]
fn start(offers: Offers) -> Option<Check> {
    match sparkle::start(offers) {
        Ok(check) => check,
        Err(error) => {
            log::error!("can't look for updates: {error}");
            None
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn start(_: Offers) -> Option<Check> {
    None
}

/// The system's About panel, with the icon, name and version.
#[cfg(target_os = "macos")]
pub fn about(cx: &mut App) {
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};
    use objc2_foundation::{NSDictionary, NSString, ns_string};

    // Opened from a task of its own, as in `check`.
    cx.spawn(async move |_| {
        // The panel shows two versions, `CFBundleVersion` in brackets after
        // the other. They're the same here, so that one is left out.
        let options = NSDictionary::<NSString, NSString>::from_slices(
            &[ns_string!("ApplicationVersion"), ns_string!("Version")],
            &[&*NSString::from_str(VERSION), ns_string!("")],
        );
        // SAFETY: a GPUI foreground task runs on the main thread, where
        // AppKit expects this. `sharedApplication` returns the app object,
        // which exists for the life of the process, and the method takes a
        // dictionary, whose keys here take strings, and returns nothing.
        unsafe {
            let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
            let _: () = msg_send![app, orderFrontStandardAboutPanelWithOptions: &*options];
        }
    })
    .detach();
}

#[cfg(target_os = "macos")]
mod sparkle {
    use std::rc::Rc;

    use objc2::rc::{Allocated, Retained};
    use objc2::runtime::{AnyClass, AnyObject, NSObject, NSObjectProtocol};
    use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
    use objc2_foundation::{NSBundle, NSError, NSString, ns_string};

    use super::{Check, Offers};

    /// `SUNoUpdateError`: a check found nothing newer.
    const NO_UPDATE: isize = 1001;
    /// `SUInstallationCanceledError`: the person called it off.
    const CANCELLED: isize = 4007;

    define_class!(
        // SAFETY: NSObject has no requirements of its subclasses, and
        // `Delegate` doesn't implement `Drop`.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[ivars = Offers]
        struct Delegate;

        // SAFETY: it has no requirements either.
        unsafe impl NSObjectProtocol for Delegate {}

        // Optional methods of `SPUStandardUserDriverDelegate`, but the last,
        // which is `SPUUpdaterDelegate`'s. Sparkle asks for each by name and
        // calls them on the main thread. The types are those in its headers.
        impl Delegate {
            #[unsafe(method(supportsGentleScheduledUpdateReminders))]
            fn shows_updates_itself(&self) -> bool {
                true
            }

            /// Whether Sparkle opens its window for an update it found by
            /// itself. Never: the button does.
            #[unsafe(method(standardUserDriverShouldHandleShowingScheduledUpdate:andInImmediateFocus:))]
            fn opens_by_itself(&self, _update: &AnyObject, _in_focus: bool) -> bool {
                false
            }

            #[unsafe(method(standardUserDriverWillHandleShowingUpdate:forUpdate:state:))]
            fn found(&self, _sparkle_shows_it: bool, update: &AnyObject, _state: &AnyObject) {
                // SAFETY: `update` is an `SUAppcastItem`, whose
                // `displayVersionString` is a string and never nil.
                let version: Retained<NSString> =
                    unsafe { msg_send![update, displayVersionString] };
                let _ = self.ivars().unbounded_send(Some(version.to_string().into()));
            }

            /// Installed, skipped or put off.
            #[unsafe(method(standardUserDriverWillFinishUpdateSession))]
            fn finished(&self) {
                let _ = self.ivars().unbounded_send(None);
            }

            #[unsafe(method(updater:didAbortWithError:))]
            fn failed(&self, _updater: &AnyObject, error: &NSError) {
                if ![NO_UPDATE, CANCELLED].contains(&error.code()) {
                    log::warn!("updating failed: {}", error.localizedDescription());
                }
            }
        }
    );

    impl Delegate {
        fn new(offers: Offers, mtm: MainThreadMarker) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(offers);
            // SAFETY: `init` is NSObject's, and takes nothing.
            unsafe { msg_send![super(this), init] }
        }
    }

    /// Loads Sparkle from the app and starts it. `None` if it isn't there.
    pub fn start(offers: Offers) -> Result<Option<Check>, String> {
        let mtm = MainThreadMarker::new().ok_or("not on the main thread")?;
        let framework = NSBundle::mainBundle()
            .privateFrameworksPath()
            .map(|folder| folder.stringByAppendingPathComponent(ns_string!("Sparkle.framework")))
            .and_then(|path| NSBundle::bundleWithPath(&path));
        let Some(framework) = framework else {
            return Ok(None);
        };
        // SAFETY: this runs the framework's own set-up code. It's the one in
        // this app, sealed by the same signature.
        unsafe { framework.loadAndReturnError() }
            .map_err(|error| error.localizedDescription().to_string())?;
        let controller = AnyClass::get(c"SPUStandardUpdaterController")
            .ok_or("Sparkle has no SPUStandardUpdaterController")?;

        let delegate = Delegate::new(offers, mtm);
        // SAFETY: on the main thread, as Sparkle needs. The names and types
        // are those in its headers: the initializer takes a BOOL and two
        // objects that may be nil, and `updater` is never nil.
        // `startUpdater:` returns a BOOL and gives an error through its
        // argument, which `_` stands for. The last two take nothing, and
        // return a BOOL and nothing.
        let (controller, updater) = unsafe {
            let new: Allocated<AnyObject> = msg_send![controller, alloc];
            let controller: Retained<AnyObject> = msg_send![
                new,
                initWithStartingUpdater: false,
                updaterDelegate: &*delegate,
                userDriverDelegate: &*delegate,
            ];
            let updater: Retained<AnyObject> = msg_send![&controller, updater];
            let started: Result<(), Retained<NSError>> = msg_send![&updater, startUpdater: _];
            started.map_err(|error| error.localizedDescription().to_string())?;
            // Sparkle would wait until it's been long enough since the last
            // check, even one before Heatblast was last quit, and an update
            // that was on offer then would be gone until that. Its header
            // says to do this right here, and only if it checks by itself.
            let automatic: bool = msg_send![&updater, automaticallyChecksForUpdates];
            if automatic {
                let _: () = msg_send![&updater, checkForUpdatesInBackground];
            }
            (controller, updater)
        };

        Ok(Some(Rc::new(move || {
            // Sparkle doesn't keep its delegate alive, so this does.
            let _alive = (&controller, &delegate);
            // SAFETY: called on the main thread, as neither this closure nor
            // what it holds can leave it. The methods take nothing, and
            // return a BOOL and nothing. With an update already found, the
            // second shows that one.
            unsafe {
                let ready: bool = msg_send![&updater, canCheckForUpdates];
                if ready {
                    let _: () = msg_send![&updater, checkForUpdates];
                }
                ready
            }
        })))
    }
}
