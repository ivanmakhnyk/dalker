use std::time::{Duration, Instant};

use bytes::Bytes;
use dalker_core::{
    CaptureError, DisplayInfo, MonitorInfo, PixelFormat, PlatformError, RawFrame, ScreenCapturer,
    ALL_MONITORS,
};
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shm::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat, ImageOrder, Window};
use x11rb::rust_connection::RustConnection;

const DEFAULT_MAX_FPS: u32 = 30;
/// How often to poll the root window size for xrandr changes.
const GEOMETRY_CHECK: Duration = Duration::from_secs(1);

/// Captures one monitor of the X screen (the primary one unless another is chosen), or the
/// whole root window: all monitors, or the X screen of a server without RandR 1.5.
///
/// X11 has no cheap "something changed" signal without the DAMAGE extension,
/// so this backend polls at a fixed rate (default 30 FPS).
pub struct X11Capturer {
    conn: RustConnection,
    root: Window,
    /// Size of the root window, which changes when monitors are added or rearranged.
    root_size: (u16, u16),
    /// The captured part of the root window.
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    shm: Option<ShmSegment>,
    start: Instant,
    frame_interval: Duration,
    next_deadline: Instant,
    last_geometry_check: Instant,
}

/// The monitors of the X screen through RandR 1.5 (`GetMonitors`), named by output
/// (`HDMI-1`), in root window coordinates.
fn monitors_of(conn: &RustConnection, root: Window) -> Result<Vec<MonitorInfo>, String> {
    let reply = conn
        .randr_get_monitors(root, true)
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| e.to_string())?;
    let mut list = Vec::with_capacity(reply.monitors.len());
    for m in reply.monitors {
        let name = conn
            .get_atom_name(m.name)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| String::from_utf8_lossy(&r.name).into_owned())
            .unwrap_or_else(|| format!("Monitor {}", list.len() + 1));
        list.push(MonitorInfo {
            id: name.clone(),
            name,
            x: m.x as i32,
            y: m.y as i32,
            width: m.width as u32,
            height: m.height as u32,
            primary: m.primary,
        });
    }
    // Without a primary monitor, the one at the top left is the main one.
    if !list.iter().any(|m| m.primary) {
        if let Some(m) = list.iter_mut().min_by_key(|m| (m.y, m.x)) {
            m.primary = true;
        }
    }
    list.sort_by_key(|m| (m.x, m.y));
    Ok(list)
}

/// The monitors of the X screen on `$DISPLAY`. Empty when there is no X server or it has no
/// RandR 1.5 (then the whole screen is captured).
pub fn monitors() -> Vec<MonitorInfo> {
    let Ok((conn, screen)) = x11rb::connect(None) else {
        return Vec::new();
    };
    let root = conn.setup().roots[screen].root;
    monitors_of(&conn, root).unwrap_or_else(|e| {
        tracing::debug!("RandR monitors: {e}");
        Vec::new()
    })
}

/// The part of the root window to capture for `monitor`: `(x, y, width, height)`. `None`
/// asks for the primary monitor; [`ALL_MONITORS`], a server without RandR, or no monitor at
/// all mean the whole root window.
fn capture_area(
    monitors: &[MonitorInfo],
    monitor: Option<&str>,
    root: (u16, u16),
) -> (i16, i16, u16, u16) {
    let whole = (0, 0, root.0, root.1);
    if monitor == Some(ALL_MONITORS) {
        return whole;
    }
    if let (Some(id), false) = (
        monitor,
        monitors.iter().any(|m| Some(m.id.as_str()) == monitor),
    ) {
        tracing::warn!(
            monitor = id,
            "monitor not connected; capturing the primary one"
        );
    }
    match MonitorInfo::pick(monitors, monitor) {
        Some(m) => {
            // Clipped to the root window, which a monitor can stick out of while it changes.
            let x = m.x.clamp(0, root.0 as i32);
            let y = m.y.clamp(0, root.1 as i32);
            let w = (m.width as i32).min(root.0 as i32 - x).max(0);
            let h = (m.height as i32).min(root.1 as i32 - y).max(0);
            if w == 0 || h == 0 {
                return whole;
            }
            (x as i16, y as i16, w as u16, h as u16)
        }
        None => whole,
    }
}

/// Where the captured part of the X screen lies on it, for the pointer, which X spans over
/// the whole screen. `None` without RandR monitors (then the whole screen is captured, and
/// the pointer device spans just that).
pub(super) fn x11_layout(
    conn: &RustConnection,
    root: Window,
    monitor: Option<&str>,
) -> Option<super::gnome::MonitorLayout> {
    let geom = conn.get_geometry(root).ok()?.reply().ok()?;
    let monitors = monitors_of(conn, root).ok().filter(|m| !m.is_empty())?;
    let (x, y, width, height) = capture_area(&monitors, monitor, (geom.width, geom.height));
    Some(super::gnome::MonitorLayout {
        x: x as u32,
        y: y as u32,
        width: width as u32,
        height: height as u32,
        desktop_width: geom.width as u32,
        desktop_height: geom.height as u32,
        inset: 0,
    })
}

/// A SysV shared-memory segment attached to both us and the X server.
struct ShmSegment {
    seg: shm::Seg,
    addr: *mut u8,
    size: usize,
}

// SAFETY: the mapping is process-wide memory owned exclusively by the capturer.
unsafe impl Send for ShmSegment {}

fn backend<E: std::fmt::Display>(ctx: &'static str) -> impl FnOnce(E) -> CaptureError {
    move |e| CaptureError::Backend(format!("{ctx}: {e}"))
}

impl X11Capturer {
    /// Connects to `$DISPLAY` and prepares capture of `monitor` on the default screen (see
    /// [`monitors`]; `None` = the primary one, [`ALL_MONITORS`] = the whole screen).
    pub fn new(monitor: Option<&str>) -> Result<Self, PlatformError> {
        if super::is_wayland_session() {
            tracing::warn!(
                "Wayland session detected: X11 capture will only see XWayland windows. \
                 Log in with an Xorg session for full-desktop capture."
            );
        }
        // The X server may not be up yet (login screen starting): try again later.
        let (conn, screen_num) = x11rb::connect(None).map_err(|e| {
            PlatformError::Transient(format!(
                "cannot connect to X server (is $DISPLAY set?): {e}"
            ))
        })?;
        let setup = conn.setup();
        let screen = &setup.roots[screen_num];
        let root = screen.root;
        let depth = screen.root_depth;

        if setup.image_byte_order != ImageOrder::LSB_FIRST {
            return Err(PlatformError::Unsupported(
                "big-endian X server image order".into(),
            ));
        }
        let bpp = setup
            .pixmap_formats
            .iter()
            .find(|f| f.depth == depth)
            .map(|f| f.bits_per_pixel)
            .unwrap_or(0);
        if !(depth == 24 || depth == 32) || bpp != 32 {
            return Err(PlatformError::Unsupported(format!(
                "unsupported root visual: depth {depth}, {bpp} bits per pixel (need 24/32 @ 32 bpp)"
            )));
        }

        let geom = conn
            .get_geometry(root)
            .map_err(backend("GetGeometry"))?
            .reply()
            .map_err(backend("GetGeometry"))?;

        let root_size = (geom.width, geom.height);
        let monitors = monitors_of(&conn, root).unwrap_or_else(|e| {
            tracing::debug!("no RandR monitors ({e}); capturing the whole screen");
            Vec::new()
        });
        let (x, y, width, height) = capture_area(&monitors, monitor, root_size);
        let mut cap = Self {
            conn,
            root,
            root_size,
            x,
            y,
            width,
            height,
            shm: None,
            start: Instant::now(),
            frame_interval: Duration::from_secs(1) / DEFAULT_MAX_FPS,
            next_deadline: Instant::now(),
            last_geometry_check: Instant::now(),
        };
        match cap.attach_shm() {
            Ok(seg) => cap.shm = Some(seg),
            Err(e) => tracing::warn!("MIT-SHM unavailable, falling back to GetImage (slower): {e}"),
        }
        tracing::info!(
            x = cap.x,
            y = cap.y,
            width = cap.width,
            height = cap.height,
            shm = cap.shm.is_some(),
            monitor = monitor.unwrap_or("primary"),
            "X11 capture started"
        );
        Ok(cap)
    }

    /// Caps the polling rate.
    pub fn with_max_fps(mut self, fps: u32) -> Self {
        self.frame_interval = Duration::from_secs(1) / fps.clamp(1, 240);
        self
    }

    fn frame_size(&self) -> usize {
        self.width as usize * self.height as usize * 4
    }

    fn attach_shm(&self) -> Result<ShmSegment, String> {
        let version = self
            .conn
            .shm_query_version()
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?;
        tracing::debug!(
            "MIT-SHM {}.{}",
            version.major_version,
            version.minor_version
        );

        let size = self.frame_size();
        unsafe {
            let shmid = libc::shmget(libc::IPC_PRIVATE, size, libc::IPC_CREAT | 0o600);
            if shmid < 0 {
                return Err(format!("shmget: {}", std::io::Error::last_os_error()));
            }
            let addr = libc::shmat(shmid, std::ptr::null(), 0);
            if addr as isize == -1 {
                let err = std::io::Error::last_os_error();
                libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut());
                return Err(format!("shmat: {err}"));
            }
            let cleanup = |msg: String| {
                libc::shmdt(addr);
                libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut());
                msg
            };
            let seg = self
                .conn
                .generate_id()
                .map_err(|e| cleanup(e.to_string()))?;
            self.conn
                .shm_attach(seg, shmid as u32, false)
                .map_err(|e| cleanup(e.to_string()))?
                .check()
                .map_err(|e| cleanup(format!("ShmAttach (remote X server?): {e}")))?;
            // Both sides are attached; mark for deletion so it is freed on detach/exit.
            libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut());
            Ok(ShmSegment {
                seg,
                addr: addr as *mut u8,
                size,
            })
        }
    }

    fn detach_shm(&mut self) {
        if let Some(s) = self.shm.take() {
            let _ = self.conn.shm_detach(s.seg);
            let _ = self.conn.flush();
            unsafe {
                libc::shmdt(s.addr as *const libc::c_void);
            }
        }
    }

    fn check_geometry(&mut self) -> Result<(), CaptureError> {
        if self.last_geometry_check.elapsed() < GEOMETRY_CHECK {
            return Ok(());
        }
        self.last_geometry_check = Instant::now();
        let geom = self
            .conn
            .get_geometry(self.root)
            .map_err(backend("GetGeometry"))?
            .reply()
            .map_err(backend("GetGeometry"))?;
        // Monitors added, removed or rearranged: find the monitor's place again.
        if (geom.width, geom.height) != self.root_size {
            return Err(CaptureError::Lost(format!(
                "screen resized {}x{} -> {}x{}",
                self.root_size.0, self.root_size.1, geom.width, geom.height
            )));
        }
        Ok(())
    }

    fn grab(&self) -> Result<Vec<u8>, CaptureError> {
        let (w, h) = (self.width, self.height);
        if let Some(s) = &self.shm {
            self.conn
                .shm_get_image(
                    self.root,
                    self.x,
                    self.y,
                    w,
                    h,
                    !0,
                    ImageFormat::Z_PIXMAP.into(),
                    s.seg,
                    0,
                )
                .map_err(backend("ShmGetImage"))?
                .reply()
                .map_err(backend("ShmGetImage"))?;
            // SAFETY: the server finished writing before replying; size matches geometry.
            let slice = unsafe { std::slice::from_raw_parts(s.addr, s.size) };
            Ok(slice.to_vec())
        } else {
            let reply = self
                .conn
                .get_image(ImageFormat::Z_PIXMAP, self.root, self.x, self.y, w, h, !0)
                .map_err(backend("GetImage"))?
                .reply()
                .map_err(backend("GetImage"))?;
            Ok(reply.data)
        }
    }
}

impl Drop for X11Capturer {
    fn drop(&mut self) {
        self.detach_shm();
    }
}

impl ScreenCapturer for X11Capturer {
    fn name(&self) -> &str {
        if self.shm.is_some() {
            "x11-shm"
        } else {
            "x11-getimage"
        }
    }

    fn display(&self) -> DisplayInfo {
        DisplayInfo {
            width: self.width as u32,
            height: self.height as u32,
        }
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<Option<RawFrame>, CaptureError> {
        let now = Instant::now();
        if self.next_deadline > now {
            let wait = self.next_deadline - now;
            if wait > timeout {
                std::thread::sleep(timeout);
                return Ok(None);
            }
            std::thread::sleep(wait);
        }
        self.next_deadline = (self.next_deadline + self.frame_interval).max(Instant::now());

        self.check_geometry()?;
        let data = self.grab()?;
        let stride = self.width as usize * 4;
        if data.len() < stride * self.height as usize {
            return Err(CaptureError::Lost(format!(
                "short image: {} bytes for {}x{}",
                data.len(),
                self.width,
                self.height
            )));
        }
        Ok(Some(RawFrame {
            width: self.width as u32,
            height: self.height as u32,
            stride,
            format: PixelFormat::Bgra8,
            data: Bytes::from(data),
            timestamp: self.start.elapsed(),
            source: Default::default(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(id: &str, x: i32, width: u32, primary: bool) -> MonitorInfo {
        MonitorInfo {
            id: id.into(),
            name: id.into(),
            x,
            y: 0,
            width,
            height: 1080,
            primary,
        }
    }

    #[test]
    fn the_capture_area_follows_the_chosen_monitor() {
        let all = [
            monitor("DP-1", 0, 1920, false),
            monitor("HDMI-1", 1920, 2560, true),
        ];
        let root = (4480, 1440);
        assert_eq!(capture_area(&all, None, root), (1920, 0, 2560, 1080));
        assert_eq!(capture_area(&all, Some("DP-1"), root), (0, 0, 1920, 1080));
        assert_eq!(
            capture_area(&all, Some(ALL_MONITORS), root),
            (0, 0, 4480, 1440)
        );
        assert_eq!(
            capture_area(&all, Some("gone"), root),
            (1920, 0, 2560, 1080),
            "an unplugged monitor falls back to the primary one"
        );
        assert_eq!(
            capture_area(&[], None, root),
            (0, 0, 4480, 1440),
            "no RandR"
        );
        // A monitor sticking out of a root window that hasn't grown yet is clipped.
        assert_eq!(
            capture_area(&all, Some("HDMI-1"), (4000, 1080)),
            (1920, 0, 2080, 1080)
        );
    }
}
