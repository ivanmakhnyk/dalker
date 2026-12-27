use std::time::Duration;

use bytes::Bytes;

/// Pixel layout of a [`RawFrame`].
///
/// Only BGRA is produced today: it is the native layout of both DXGI Desktop
/// Duplication and 24/32-bit X11 ZPixmaps on little-endian hosts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// 4 bytes per pixel: B, G, R, A/X (alpha is ignored).
    Bgra8,
}

impl PixelFormat {
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            PixelFormat::Bgra8 => 4,
        }
    }
}

/// Geometry of the captured display, in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayInfo {
    pub width: u32,
    pub height: u32,
}

/// The [`MonitorInfo::id`] that asks for every monitor at once, as one picture of the whole
/// desktop.
pub const ALL_MONITORS: &str = "all";

/// One monitor the host can stream, in the desktop's own coordinates (physical pixels on
/// Windows, layout pixels on GNOME).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MonitorInfo {
    /// Stable name the backend selects it by: the GDI device name on Windows
    /// (`\\.\DISPLAY2`), the connector on GNOME (`DP-1`).
    pub id: String,
    /// What to call it in a picker, such as `"Dell U2720Q"` or `"Display 2"`.
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// The monitor streamed when none is chosen.
    pub primary: bool,
}

impl MonitorInfo {
    /// The monitor called `id` in `monitors`, or the primary one when there is no such
    /// monitor (it was unplugged) or none was asked for. [`ALL_MONITORS`] is no one monitor:
    /// check for it first.
    /// The smallest rectangle around every monitor: `(x, y, width, height)`.
    pub fn bounds(monitors: &[MonitorInfo]) -> Option<(i32, i32, u32, u32)> {
        let x = monitors.iter().map(|m| m.x).min()?;
        let y = monitors.iter().map(|m| m.y).min()?;
        let right = monitors.iter().map(|m| m.x + m.width as i32).max()?;
        let bottom = monitors.iter().map(|m| m.y + m.height as i32).max()?;
        Some((x, y, (right - x) as u32, (bottom - y) as u32))
    }

    pub fn pick<'a>(monitors: &'a [MonitorInfo], id: Option<&str>) -> Option<&'a MonitorInfo> {
        id.and_then(|id| monitors.iter().find(|m| m.id == id))
            .or_else(|| monitors.iter().find(|m| m.primary))
            .or_else(|| monitors.first())
    }
}

/// Which monitor choice a frame was captured under. Set by the agent when it publishes the
/// frame (capturers leave the default), so input and AI agents can tell a frame of the
/// monitor shown before a switch from one of the monitor shown after it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FrameSource {
    /// Counts monitor switches since the agent started; 0 until the first one.
    pub generation: u64,
    /// The chosen monitor's id (`None` = the primary one).
    pub monitor: Option<std::sync::Arc<str>>,
}

/// An uncompressed, top-down frame.
///
/// `data` is reference counted ([`Bytes`]) so one capture can be fanned out to
/// several encoders without copying.
#[derive(Debug, Clone)]
pub struct RawFrame {
    pub width: u32,
    pub height: u32,
    /// Bytes per row; may be larger than `width * bpp` because of GPU/X11 padding.
    pub stride: usize,
    pub format: PixelFormat,
    pub data: Bytes,
    /// Monotonic capture time relative to the capturer's start.
    pub timestamp: Duration,
    /// The monitor choice it was captured under (see [`FrameSource`]).
    pub source: FrameSource,
}

impl RawFrame {
    /// Returns row `y` without the stride padding.
    ///
    /// # Panics
    /// Panics if `y >= height`.
    pub fn row(&self, y: u32) -> &[u8] {
        assert!(y < self.height, "row {y} out of bounds ({})", self.height);
        let start = y as usize * self.stride;
        &self.data[start..start + self.width as usize * self.format.bytes_per_pixel()]
    }

    /// Checks that the buffer is large enough for the declared geometry.
    pub fn is_consistent(&self) -> bool {
        let min_stride = self.width as usize * self.format.bytes_per_pixel();
        self.stride >= min_stride
            && self.height > 0
            && self.data.len() >= self.stride * (self.height as usize - 1) + min_stride
    }

    pub fn display_info(&self) -> DisplayInfo {
        DisplayInfo {
            width: self.width,
            height: self.height,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::MonitorInfo;

    fn monitor(id: &str, primary: bool) -> MonitorInfo {
        MonitorInfo {
            id: id.into(),
            name: id.into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            primary,
        }
    }

    #[test]
    fn pick_falls_back_to_the_primary_monitor() {
        let all = [monitor("DP-1", false), monitor("HDMI-1", true)];
        let id = |m: Option<&MonitorInfo>| m.map(|m| m.id.clone());
        assert_eq!(
            id(MonitorInfo::pick(&all, Some("DP-1"))),
            Some("DP-1".into())
        );
        assert_eq!(id(MonitorInfo::pick(&all, None)), Some("HDMI-1".into()));
        assert_eq!(
            id(MonitorInfo::pick(&all, Some("gone"))),
            Some("HDMI-1".into()),
            "an unplugged monitor falls back to the primary one"
        );
        assert_eq!(
            id(MonitorInfo::pick(&[monitor("A", false)], None)),
            Some("A".into()),
            "no primary: the first one"
        );
        assert!(MonitorInfo::pick(&[], None).is_none());
    }

    #[test]
    fn bounds_cover_every_monitor() {
        let mut left = monitor("L", false);
        left.x = -1280;
        left.y = 100;
        left.width = 1280;
        left.height = 1024;
        let main = monitor("M", true);
        assert_eq!(
            MonitorInfo::bounds(&[left, main]),
            Some((-1280, 0, 3200, 1124))
        );
        assert_eq!(MonitorInfo::bounds(&[]), None);
    }
}
