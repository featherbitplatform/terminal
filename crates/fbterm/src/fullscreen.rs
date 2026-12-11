//! When a window enters and leaves native fullscreen.
//!
//! The app also asks for a window's mode after every resize (`query_mode`), but a resize is not
//! a reliable sign: a window zoomed to fill a screen whose fullscreen area has the same size
//! (the Dock hidden, the menu bar in the band beside the camera housing) goes fullscreen
//! without one, and would keep its windowed chrome there. iced 0.14 reports no fullscreen
//! events, so on macOS each window observes AppKit's fullscreen notifications itself.
//! Elsewhere only the resizes report.

use std::hash::{Hash, Hasher};
use std::sync::Arc;

use iced::futures::Stream;
use iced::{Task, window};
use parking_lot::Mutex;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// A window is entering fullscreen (`true`) or has left it (`false`).
pub(crate) type Change = (window::Id, bool);

/// Fullscreen changes from every window, delivered to the update loop by one subscription.
#[derive(Clone)]
pub(crate) struct Changes {
    tx: UnboundedSender<Change>,
    rx: Arc<Mutex<Option<UnboundedReceiver<Change>>>>,
}

impl Changes {
    pub(crate) fn new() -> Self {
        let (tx, rx) = unbounded_channel();
        Self {
            tx,
            rx: Arc::new(Mutex::new(Some(rx))),
        }
    }
}

impl Hash for Changes {
    fn hash<H: Hasher>(&self, state: &mut H) {
        "fbterm-window-fullscreen".hash(state);
    }
}

pub(crate) fn stream(changes: &Changes) -> impl Stream<Item = Change> + use<> {
    let rx = changes.rx.lock().take();
    iced::futures::stream::unfold(rx, |rx| async move {
        let mut rx = rx?;
        let change = rx.recv().await?;
        Some((change, Some(rx)))
    })
}

/// The mode a [`Change`] reports, as a mode query would.
pub(crate) fn mode(fullscreen: bool) -> window::Mode {
    if fullscreen {
        window::Mode::Fullscreen
    } else {
        window::Mode::Windowed
    }
}

/// Start reporting the fullscreen changes of window `id`, which has just opened.
pub(crate) fn watch<M: Send + 'static>(id: window::Id, changes: &Changes) -> Task<M> {
    #[cfg(target_os = "macos")]
    {
        let tx = changes.tx.clone();
        window::run(id, move |w| mac::watch(id, w, tx)).discard()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (id, &changes.tx);
        Task::none()
    }
}

/// Stop reporting the fullscreen changes of window `id`, which has closed.
pub(crate) fn unwatch(id: window::Id) {
    #[cfg(target_os = "macos")]
    mac::unwatch(id);
    #[cfg(not(target_os = "macos"))]
    let _ = id;
}

#[cfg(target_os = "macos")]
mod mac {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::ptr::NonNull;

    use block2::RcBlock;
    use iced::window;
    use objc2::MainThreadMarker;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
    use objc2_app_kit::{
        NSWindow, NSWindowDidExitFullScreenNotification, NSWindowWillEnterFullScreenNotification,
    };
    use objc2_foundation::{NSNotification, NSNotificationCenter, NSNotificationName};
    use tokio::sync::mpsc::UnboundedSender;

    use super::Change;

    type Observer = Retained<ProtocolObject<dyn NSObjectProtocol>>;

    thread_local! {
        /// The notification observers of each watched window (main thread only).
        static OBSERVERS: RefCell<HashMap<window::Id, [Observer; 2]>> =
            RefCell::new(HashMap::new());
    }

    fn any(o: &Observer) -> &AnyObject {
        o.as_ref()
    }

    /// Report `fullscreen` for window `id` whenever `ns_window` posts `name`.
    fn observe(
        id: window::Id,
        ns_window: &NSWindow,
        name: &NSNotificationName,
        fullscreen: bool,
        tx: UnboundedSender<Change>,
    ) -> Observer {
        let block = RcBlock::new(move |_: NonNull<NSNotification>| {
            let _ = tx.send((id, fullscreen));
        });
        // SAFETY: the observed object is an NSWindow, matching the notification; with no
        // queue the block runs on the posting (main) thread, where it is only ever used.
        unsafe {
            NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
                Some(name),
                Some(ns_window),
                None,
                &block,
            )
        }
    }

    pub(super) fn watch(id: window::Id, w: &dyn window::Window, tx: UnboundedSender<Change>) {
        // `ns_window` is only `Some` on the main thread, as AppKit requires.
        let Some(ns_window) = crate::chrome::ns_window(w) else {
            return;
        };
        // Entering is reported as it starts, so the windowed chrome is gone before the
        // window is shown fullscreen; leaving once it is over, so it comes back to a window.
        // SAFETY: the notification names are AppKit's constants.
        let (entering, left) = unsafe {
            (
                NSWindowWillEnterFullScreenNotification,
                NSWindowDidExitFullScreenNotification,
            )
        };
        let observers = [
            observe(id, &ns_window, entering, true, tx.clone()),
            observe(id, &ns_window, left, false, tx),
        ];
        if let Some(old) = OBSERVERS.with(|o| o.borrow_mut().insert(id, observers)) {
            remove(&old);
        }
    }

    pub(super) fn unwatch(id: window::Id) {
        if let Some(observers) = OBSERVERS.with(|o| o.borrow_mut().remove(&id)) {
            debug_assert!(MainThreadMarker::new().is_some());
            remove(&observers);
        }
    }

    /// Safe after the NSWindow is gone: the center neither retains nor dereferences the
    /// `object:` filter, only the observer tokens are used.
    fn remove(observers: &[Observer]) {
        let center = NSNotificationCenter::defaultCenter();
        for observer in observers {
            // SAFETY: `observer` was returned by addObserverForName on the default center.
            unsafe { center.removeObserver(any(observer)) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_reports_the_mode_a_query_would() {
        assert_eq!(mode(true), window::Mode::Fullscreen);
        assert_eq!(mode(false), window::Mode::Windowed);
    }
}
