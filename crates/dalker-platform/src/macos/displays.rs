//! The Mac's displays, as Quartz lays them out: global points, the main display (with the
//! menu bar) at `(0, 0)`, y growing downwards. Displays are chosen by their
//! `CGDirectDisplayID`, written as a decimal number.

use dalker_core::{MonitorInfo, ALL_MONITORS};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayBounds, CGDisplayIsBuiltin, CGGetActiveDisplayList, CGMainDisplayID,
};

/// The displays that are on (mirrored ones count once, as macOS lists them).
fn active_displays() -> Vec<CGDirectDisplayID> {
    let mut ids = [0 as CGDirectDisplayID; 32];
    let mut count = 0u32;
    // SAFETY: the buffer holds 32 ids and `count` is a valid out pointer.
    let err = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    if err.0 != 0 {
        return vec![CGMainDisplayID()];
    }
    ids[..(count as usize).min(ids.len())].to_vec()
}

/// Every display that can be streamed.
pub fn monitors() -> Vec<MonitorInfo> {
    let main = CGMainDisplayID();
    let mut external = 0;
    let mut list: Vec<MonitorInfo> = active_displays()
        .into_iter()
        .map(|id| {
            let b = CGDisplayBounds(id);
            let name = if CGDisplayIsBuiltin(id) {
                "Built-in display".to_string()
            } else {
                external += 1;
                format!("Display {external}")
            };
            MonitorInfo {
                id: id.to_string(),
                name,
                x: b.origin.x.round() as i32,
                y: b.origin.y.round() as i32,
                width: b.size.width.round().max(1.0) as u32,
                height: b.size.height.round().max(1.0) as u32,
                primary: id == main,
            }
        })
        .collect();
    list.sort_by_key(|m| (m.x, m.y));
    list
}

/// The display called `monitor`, or the main one when it is `None` or not connected.
pub(super) fn display_id(monitor: Option<&str>) -> CGDirectDisplayID {
    let wanted = monitor.and_then(|m| m.parse::<CGDirectDisplayID>().ok());
    match wanted {
        Some(id) if active_displays().contains(&id) => id,
        _ => {
            if let Some(m) = monitor.filter(|m| *m != ALL_MONITORS) {
                tracing::warn!(monitor = m, "display not connected; using the main one");
            }
            CGMainDisplayID()
        }
    }
}

/// Where the streamed picture is in global points: one display, or every display's
/// bounding box for [`ALL_MONITORS`].
pub(super) fn streamed_bounds(monitor: Option<&str>) -> CGRect {
    if monitor == Some(ALL_MONITORS) {
        if let Some((x, y, w, h)) = MonitorInfo::bounds(&monitors()) {
            return CGRect::new(
                CGPoint::new(x as f64, y as f64),
                CGSize::new(w as f64, h as f64),
            );
        }
    }
    CGDisplayBounds(display_id(monitor))
}
