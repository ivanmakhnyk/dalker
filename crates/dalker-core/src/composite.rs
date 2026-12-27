//! "All monitors": one picture made of one capturer per monitor, each drawn at its place on
//! the desktop. For backends that capture a single monitor at a time (Windows DXGI, macOS
//! ScreenCaptureKit); desktops that can capture an area or the whole screen don't need it.

use std::time::{Duration, Instant};

use bytes::Bytes;

use crate::{CaptureError, DisplayInfo, PixelFormat, RawFrame, ScreenCapturer};

/// How long a picture waits for every monitor's first frame before it is shown with the
/// missing ones black.
const FIRST_FRAMES_WAIT: Duration = Duration::from_secs(1);
/// How often the monitors are asked for a new frame while none has one.
const POLL: Duration = Duration::from_millis(4);

struct Part {
    capturer: Box<dyn ScreenCapturer>,
    x: u32,
    y: u32,
    size: DisplayInfo,
    seen: bool,
}

/// Draws several capturers side by side into one frame.
pub struct CompositeCapturer {
    parts: Vec<Part>,
    width: u32,
    height: u32,
    canvas: Vec<u8>,
    start: Instant,
    /// Something was drawn that has not been published yet.
    dirty: bool,
}

impl CompositeCapturer {
    /// `parts` are the monitors' capturers with the top-left corner of each in the picture,
    /// in the capturers' own pixels. The picture is just big enough for all of them (rounded
    /// up to even sizes, as H.264 needs); what no monitor covers stays black.
    pub fn new(parts: Vec<(Box<dyn ScreenCapturer>, u32, u32)>) -> Result<Self, CaptureError> {
        if parts.is_empty() {
            return Err(CaptureError::Backend("no monitor to capture".into()));
        }
        let parts: Vec<Part> = parts
            .into_iter()
            .map(|(capturer, x, y)| Part {
                size: capturer.display(),
                capturer,
                x,
                y,
                seen: false,
            })
            .collect();
        let width = parts.iter().map(|p| p.x + p.size.width).max().unwrap_or(0);
        let height = parts.iter().map(|p| p.y + p.size.height).max().unwrap_or(0);
        let (width, height) = (width.div_ceil(2) * 2, height.div_ceil(2) * 2);
        if width == 0 || height == 0 {
            return Err(CaptureError::Backend("monitors have no size".into()));
        }
        Ok(Self {
            parts,
            width,
            height,
            canvas: vec![0; width as usize * height as usize * 4],
            start: Instant::now(),
            dirty: false,
        })
    }

    fn draw(&mut self, i: usize, frame: &RawFrame) -> Result<(), CaptureError> {
        let part = &mut self.parts[i];
        if frame.display_info() != part.size {
            // A monitor changed resolution: lay the picture out again.
            return Err(CaptureError::Lost(format!(
                "a monitor changed size: {}x{} -> {}x{}",
                part.size.width, part.size.height, frame.width, frame.height
            )));
        }
        if !frame.is_consistent() {
            return Ok(());
        }
        let row_bytes = frame.width as usize * 4;
        let canvas_stride = self.width as usize * 4;
        for y in 0..frame.height {
            let at = (part.y + y) as usize * canvas_stride + part.x as usize * 4;
            self.canvas[at..at + row_bytes].copy_from_slice(frame.row(y));
        }
        part.seen = true;
        self.dirty = true;
        Ok(())
    }

    fn publishable(&self) -> bool {
        self.dirty
            && (self.parts.iter().all(|p| p.seen) || self.start.elapsed() >= FIRST_FRAMES_WAIT)
    }
}

impl ScreenCapturer for CompositeCapturer {
    fn name(&self) -> &str {
        self.parts[0].capturer.name()
    }

    fn display(&self) -> DisplayInfo {
        DisplayInfo {
            width: self.width,
            height: self.height,
        }
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<Option<RawFrame>, CaptureError> {
        let deadline = Instant::now() + timeout;
        loop {
            for i in 0..self.parts.len() {
                if let Some(frame) = self.parts[i].capturer.next_frame(Duration::ZERO)? {
                    self.draw(i, &frame)?;
                }
            }
            if self.publishable() {
                self.dirty = false;
                return Ok(Some(RawFrame {
                    width: self.width,
                    height: self.height,
                    stride: self.width as usize * 4,
                    format: PixelFormat::Bgra8,
                    data: Bytes::copy_from_slice(&self.canvas),
                    timestamp: self.start.elapsed(),
                    source: Default::default(),
                }));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            std::thread::sleep(left.min(POLL));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MockCapturer;

    #[test]
    fn monitors_are_drawn_at_their_places() {
        let left: Box<dyn ScreenCapturer> = Box::new(MockCapturer::new(64, 48, 60));
        let right: Box<dyn ScreenCapturer> = Box::new(MockCapturer::new(32, 32, 60));
        let mut all = CompositeCapturer::new(vec![(left, 0, 8), (right, 64, 0)]).unwrap();
        assert_eq!(
            all.display(),
            DisplayInfo {
                width: 96,
                height: 56
            }
        );
        let frame = all
            .next_frame(Duration::from_secs(2))
            .unwrap()
            .expect("a frame");
        assert!(frame.is_consistent());
        let px = |x: usize, y: usize| &frame.data[y * frame.stride + x * 4..][..4];
        assert_eq!(
            px(10, 2),
            [0, 0, 0, 0],
            "above the lower left monitor: black"
        );
        assert_eq!(px(10, 20)[3], 0xFF, "on the left monitor");
        assert_eq!(px(80, 10)[3], 0xFF, "on the right monitor");
        assert_eq!(
            px(80, 40),
            [0, 0, 0, 0],
            "below the shorter right monitor: black"
        );
    }

    #[test]
    fn needs_a_monitor() {
        assert!(CompositeCapturer::new(Vec::new()).is_err());
    }
}
