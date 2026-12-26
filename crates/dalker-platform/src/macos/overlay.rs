//! The red "someone is connected" frame: four thin, click-through windows along the edges
//! of every screen, above everything (screen-saver level) and on every Space.
//!
//! AppKit windows live on the main thread, so they are kept in a main-thread local and
//! every change is sent there.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use dalker_core::{PlatformError, ViewerIndicator};
use objc2::rc::Retained;
use objc2::MainThreadMarker;
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSScreen, NSScreenSaverWindowLevel, NSWindow,
    NSWindowCollectionBehavior, NSWindowSharingType, NSWindowStyleMask,
};
use objc2_foundation::{NSPoint, NSRect, NSSize};

use super::main_thread::{on_main, on_main_async};

/// Border width in points (twice that in pixels on a Retina screen).
const BORDER_PT: f64 = 4.0;

thread_local! {
    /// Four edge windows (bottom, top, left, right) per screen; main thread only.
    static EDGES: RefCell<Vec<Retained<NSWindow>>> = const { RefCell::new(Vec::new()) };
}

fn edge_frames(screen: NSRect) -> [NSRect; 4] {
    let (x, y, w, h, t) = (
        screen.origin.x,
        screen.origin.y,
        screen.size.width,
        screen.size.height,
        BORDER_PT,
    );
    let rect = |x, y, w, h| NSRect::new(NSPoint::new(x, y), NSSize::new(w, h));
    [
        rect(x, y, w, t),
        rect(x, y + h - t, w, t),
        rect(x, y, t, h),
        rect(x + w - t, y, t, h),
    ]
}

/// Every screen, in AppKit coordinates: whichever one is streamed has a frame.
fn screen_frames(mtm: MainThreadMarker) -> Vec<NSRect> {
    NSScreen::screens(mtm).iter().map(|s| s.frame()).collect()
}

fn create_edges(mtm: MainThreadMarker) -> Result<(), String> {
    let screens = screen_frames(mtm);
    if screens.is_empty() {
        return Err("no screen".into());
    }
    let red = NSColor::colorWithSRGBRed_green_blue_alpha(0.93, 0.11, 0.14, 1.0);
    let windows: Vec<_> = screens
        .iter()
        .flat_map(|s| edge_frames(*s))
        .map(|frame| {
            // SAFETY: a borderless window created on the main thread.
            let w = unsafe {
                NSWindow::initWithContentRect_styleMask_backing_defer(
                    mtm.alloc(),
                    frame,
                    NSWindowStyleMask::Borderless,
                    NSBackingStoreType::Buffered,
                    false,
                )
            };
            // SAFETY: we keep our own reference; AppKit must not free it on close.
            unsafe { w.setReleasedWhenClosed(false) };
            w.setBackgroundColor(Some(&red));
            w.setOpaque(true);
            w.setHasShadow(false);
            w.setIgnoresMouseEvents(true);
            w.setLevel(NSScreenSaverWindowLevel);
            w.setCollectionBehavior(
                NSWindowCollectionBehavior::CanJoinAllSpaces
                    | NSWindowCollectionBehavior::Stationary
                    | NSWindowCollectionBehavior::IgnoresCycle
                    | NSWindowCollectionBehavior::FullScreenAuxiliary,
            );
            // Keep the frame out of the picture viewers see.
            w.setSharingType(NSWindowSharingType::None);
            w
        })
        .collect();
    let old = EDGES.with(|e| std::mem::replace(&mut *e.borrow_mut(), windows));
    for w in old {
        w.orderOut(None);
    }
    Ok(())
}

fn show_edges(mtm: MainThreadMarker, active: bool) -> bool {
    let frames: Vec<NSRect> = screen_frames(mtm)
        .into_iter()
        .flat_map(edge_frames)
        .collect();
    // A screen was added or removed: one set of edges per screen again.
    if active && !frames.is_empty() && EDGES.with(|e| e.borrow().len()) != frames.len() {
        if let Err(e) = create_edges(mtm) {
            tracing::warn!("red border: {e}");
        }
    }
    EDGES.with(|edges| {
        let edges = edges.borrow();
        for (i, w) in edges.iter().enumerate() {
            if active {
                // Follow resolution and arrangement changes.
                if let Some(frame) = frames.get(i) {
                    w.setFrame_display(*frame, true);
                }
                w.orderFrontRegardless();
            } else {
                w.orderOut(None);
            }
        }
        !edges.is_empty()
            && (!active || (edges.len() == frames.len() && edges.iter().all(|w| w.isVisible())))
    })
}

/// Red frame around every screen while viewers are connected.
pub struct BorderOverlay {
    healthy: Arc<AtomicBool>,
    /// All four edge windows are ordered in and visible.
    shown: Arc<AtomicBool>,
}

impl BorderOverlay {
    /// Creates the (hidden) windows. Needs the AppKit loop on the main thread
    /// ([`super::run_app`]); errors otherwise.
    pub fn new() -> Result<Self, PlatformError> {
        // No screen to draw on (the display asleep or reconfiguring) comes back by itself.
        on_main(create_edges)
            .map_err(PlatformError::Fatal)?
            .map_err(PlatformError::Transient)?;
        Ok(Self {
            healthy: Arc::new(AtomicBool::new(true)),
            shown: Arc::new(AtomicBool::new(false)),
        })
    }
}

impl ViewerIndicator for BorderOverlay {
    fn name(&self) -> &str {
        "appkit-border"
    }

    fn set_active(&self, active: bool) {
        if !active {
            self.shown.store(false, Ordering::SeqCst);
        }
        let healthy = Arc::clone(&self.healthy);
        let shown = Arc::clone(&self.shown);
        on_main_async(move |mtm| {
            let ok = show_edges(mtm, active);
            if !ok {
                tracing::warn!(active, "red border windows did not change as asked");
            }
            healthy.store(ok, Ordering::SeqCst);
            shown.store(ok && active, Ordering::SeqCst);
        });
    }

    fn healthy(&self) -> bool {
        self.healthy.load(Ordering::SeqCst)
    }

    fn shown(&self) -> bool {
        self.shown.load(Ordering::SeqCst)
    }
}

impl Drop for BorderOverlay {
    fn drop(&mut self) {
        on_main_async(|_| {
            EDGES.with(|edges| {
                for w in edges.borrow_mut().drain(..) {
                    w.orderOut(None);
                }
            })
        });
    }
}
