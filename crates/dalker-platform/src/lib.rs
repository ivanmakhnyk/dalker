//! # dalker-platform
//!
//! OS backends for [`dalker_core::ScreenCapturer`] and [`dalker_core::InputInjector`]:
//!
//! | OS      | Capture                                 | Input                         |
//! |---------|-----------------------------------------|-------------------------------|
//! | Windows | DXGI Desktop Duplication (any output)    | `SendInput` (scancodes, absolute mouse) |
//! | Linux   | GNOME screen cast (any monitor), xdg-desktop-portal screen cast (other Wayland desktops), or the X11 root window via MIT-SHM | `/dev/uinput` virtual devices |
//! | macOS   | ScreenCaptureKit (main display)          | `CGEventPost` (HID level)     |
//!
//! Use [`create_capturer`] / [`create_injector`] to get the backend for the
//! current OS without any `cfg` at the call site. [`monitors`] lists the monitors a viewer
//! can choose from where the backend can stream more than one. Every factory fails with a
//! [`PlatformError`], whose kind (not its text) tells callers how to retry and log. On
//! macOS the agent must also run inside [`run_app`], which keeps the main thread for AppKit.

#[cfg(any(target_os = "linux", target_os = "macos"))]
use dalker_core::CaptureError;
#[cfg_attr(target_os = "linux", allow(unused_imports))]
use dalker_core::ALL_MONITORS;
use dalker_core::{
    Clipboard, FileAccess, InputInjector, MonitorInfo, PlatformError, ScreenCapturer,
    ViewerIndicator,
};

pub mod i18n;
pub mod icon;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "windows")]
pub mod windows;

/// The kind of desktop the agent serves, which decides every backend: capture, border,
/// clipboard. Detected by [`Desktop::detect`], in one place, so the backends can't disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Desktop {
    Windows,
    Mac,
    /// GNOME on Wayland or Xorg: Mutter's screen cast and the Dalker Shell extension.
    Gnome,
    /// Any other Wayland desktop (KDE Plasma, sway, Hyprland...): the xdg-desktop-portal
    /// screen cast and a wlr-layer-shell border.
    PortalWayland,
    /// An X server (`$DISPLAY`) without GNOME.
    X11,
    /// No desktop to serve yet (a Linux service started before anyone signed in).
    None,
}

impl Desktop {
    /// The desktop of this process's session. On Linux it asks the session bus for GNOME,
    /// which may come up after the agent started, so call it again when retrying.
    pub fn detect() -> Desktop {
        #[cfg(target_os = "windows")]
        {
            return Desktop::Windows;
        }
        #[cfg(target_os = "macos")]
        {
            return Desktop::Mac;
        }
        #[cfg(target_os = "linux")]
        {
            // GNOME first (Wayland, or any session whose bus has Mutter's ScreenCast): under
            // Wayland the X11 root window is just an empty XWayland surface.
            return Desktop::linux(
                linux::gnome::gnome_session_available(),
                linux::is_wayland_session(),
                std::env::var_os("DISPLAY").is_some_and(|d| !d.is_empty()),
            );
        }
        #[allow(unreachable_code)]
        Desktop::None
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn linux(gnome: bool, wayland: bool, x_display: bool) -> Desktop {
        if gnome {
            Desktop::Gnome
        } else if wayland {
            Desktop::PortalWayland
        } else if x_display {
            Desktop::X11
        } else {
            Desktop::None
        }
    }

    /// The capture backend this desktop uses, as its capturer names itself.
    pub fn capture_name(self) -> &'static str {
        match self {
            Desktop::Windows => "dxgi",
            Desktop::Mac => "screencapturekit",
            Desktop::Gnome => "gnome-screencast",
            Desktop::PortalWayland => "portal-screencast",
            Desktop::X11 => "x11-shm",
            Desktop::None => "none",
        }
    }
}

/// Prepares the process for capture/injection. Call once at startup, before
/// creating any window or capturer (on Windows this enables per-monitor DPI
/// awareness so DXGI and `SendInput` agree on physical pixels).
pub fn init_process() {
    #[cfg(target_os = "windows")]
    windows::init_process();
}

/// Runs `f` (the whole agent) and returns its result. On macOS `f` runs on another thread
/// while the main thread runs the AppKit event loop that the red border and the menu bar
/// icon need; elsewhere it just calls `f`.
pub fn run_app<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> R {
    #[cfg(target_os = "macos")]
    {
        macos::run_app(f)
    }
    #[cfg(not(target_os = "macos"))]
    {
        f()
    }
}

/// The error for a backend this OS doesn't have.
#[allow(dead_code)]
fn not_on_this_os(what: &str, desktop: Desktop) -> PlatformError {
    PlatformError::Unsupported(format!(
        "no {what} for {desktop:?} on {}",
        std::env::consts::OS
    ))
}

/// The error while nobody is signed in to a Linux host yet.
fn no_session_yet() -> PlatformError {
    PlatformError::Transient("no desktop session yet (nobody signed in)".into())
}

/// The monitors of `desktop` that can be streamed one at a time, chosen by
/// [`MonitorInfo::id`] in [`create_capturer`]. Empty where the backend streams one fixed
/// picture (other Wayland desktops: what the person at the host picks in the screen sharing
/// dialog; X11 without RandR 1.5: the whole X screen).
pub fn monitors(desktop: Desktop) -> Vec<MonitorInfo> {
    match desktop {
        #[cfg(target_os = "windows")]
        Desktop::Windows => windows::monitors(),
        #[cfg(target_os = "linux")]
        Desktop::Gnome => linux::gnome::monitors(),
        #[cfg(target_os = "linux")]
        Desktop::X11 => linux::x11_monitors(),
        #[cfg(target_os = "macos")]
        Desktop::Mac => macos::monitors(),
        _ => Vec::new(),
    }
}

/// Whether `desktop` can also stream every monitor as one picture ([`ALL_MONITORS`]).
pub fn can_show_all_monitors(desktop: Desktop) -> bool {
    matches!(
        desktop,
        Desktop::Windows | Desktop::Mac | Desktop::Gnome | Desktop::X11
    )
}

/// Creates the native screen capturer for `desktop` (see [`Desktop::detect`]), streaming
/// `monitor` (a [`MonitorInfo::id`] from [`monitors`], or [`ALL_MONITORS`]). `None`, or a
/// monitor that is gone, streams the primary one; backends without a choice ignore it.
pub fn create_capturer(
    desktop: Desktop,
    monitor: Option<&str>,
) -> Result<Box<dyn ScreenCapturer>, PlatformError> {
    let _ = monitor;
    match desktop {
        #[cfg(target_os = "windows")]
        Desktop::Windows if monitor == Some(ALL_MONITORS) => Ok(Box::new(windows::all_monitors()?)),
        #[cfg(target_os = "windows")]
        Desktop::Windows => Ok(Box::new(windows::DxgiCapturer::new(monitor)?)),
        // ScreenCaptureKit is only "unsupported" until Screen Recording is allowed.
        #[cfg(target_os = "macos")]
        Desktop::Mac => match if monitor == Some(ALL_MONITORS) {
            macos::all_monitors().map(|c| Box::new(c) as Box<dyn ScreenCapturer>)
        } else {
            macos::SckCapturer::new(monitor).map(|c| Box::new(c) as Box<dyn ScreenCapturer>)
        } {
            Ok(c) => Ok(c),
            Err(CaptureError::Unsupported(why)) => Err(PlatformError::Transient(why)),
            Err(e) => Err(e.into()),
        },
        #[cfg(target_os = "linux")]
        Desktop::Gnome => Ok(Box::new(linux::gnome::GnomeCapturer::new(monitor)?)),
        #[cfg(target_os = "linux")]
        Desktop::PortalWayland => {
            // XWayland only shows X11 apps, so never pretend to capture the desktop with it.
            match linux::portal::PortalCapturer::new() {
                Ok(c) => Ok(Box::new(c)),
                Err(CaptureError::Unsupported(why)) => Err(PlatformError::Unsupported(format!(
                    "Wayland session without a usable screen cast (no GNOME; xdg-desktop-portal: {why})"
                ))),
                Err(e) => Err(e.into()),
            }
        }
        #[cfg(target_os = "linux")]
        Desktop::X11 => Ok(Box::new(linux::X11Capturer::new(monitor)?)),
        Desktop::None => Err(no_session_yet()),
        #[allow(unreachable_patterns)]
        other => Err(not_on_this_os("screen capture", other)),
    }
}

/// Names the capture backend when starting it only to see whether it works would bother
/// someone, so it should first be started when a viewer connects: the xdg-desktop-portal
/// screen cast may ask the person at the host to allow it. `None` = probing is harmless.
pub fn capture_backend_without_probe(desktop: Desktop) -> Option<&'static str> {
    #[cfg(target_os = "linux")]
    {
        if desktop == Desktop::PortalWayland && linux::portal::available() {
            return Some(desktop.capture_name());
        }
    }
    let _ = desktop;
    None
}

/// True on desktops that capture through the xdg-desktop-portal screen cast (KDE Plasma,
/// sway, Hyprland...), where the person at the host is asked to allow screen sharing. Asks
/// the session bus, so call it once rather than on every redraw.
pub fn screen_sharing_needs_permission() -> bool {
    capture_backend_without_probe(Desktop::detect()).is_some()
}

/// Whether screen sharing was allowed ahead of time with [`allow_screen_sharing_now`] (or by
/// an earlier connection): the portal's restore token is saved for this user.
pub fn screen_sharing_allowed() -> bool {
    #[cfg(target_os = "linux")]
    {
        return linux::portal::sharing_allowed();
    }
    #[allow(unreachable_code)]
    false
}

/// Shows the portal's "share your screen" dialog now, while someone is at the computer,
/// and remembers the answer, so viewers later connect without it. `Ok(false)` when it was
/// declined or not answered. Must run in the desktop user's session.
pub fn allow_screen_sharing_now() -> Result<bool, String> {
    #[cfg(target_os = "linux")]
    {
        return linux::portal::allow_sharing_now();
    }
    #[allow(unreachable_code)]
    Err("only needed on Linux desktops that share the screen through xdg-desktop-portal".into())
}

/// Creates the native input injector for this OS.
pub fn create_injector() -> Result<Box<dyn InputInjector>, PlatformError> {
    #[cfg(target_os = "windows")]
    {
        return Ok(Box::new(windows::SendInputInjector::new()));
    }
    #[cfg(target_os = "linux")]
    {
        return Ok(Box::new(linux::UinputInjector::new()?));
    }
    #[cfg(target_os = "macos")]
    {
        return Ok(Box::new(macos::CgInjector::new()?));
    }
    #[allow(unreachable_code)]
    Err(not_on_this_os("input injection", Desktop::detect()))
}

/// Opens the host's clipboard (text), shared with viewers. Call it on the thread that will
/// use it: on Windows it is tied to that thread.
///
/// Errors when there is none to share: Linux on Wayland needs GNOME Shell with the Dalker
/// extension, or KDE Plasma's Klipper (Wayland lets nothing else reach the clipboard); an X11
/// session (GNOME on Xorg, the login screen...) uses the X server's own clipboard.
pub fn create_clipboard(desktop: Desktop) -> Result<Box<dyn Clipboard>, PlatformError> {
    match desktop {
        #[cfg(target_os = "windows")]
        Desktop::Windows => Ok(Box::new(windows::WinClipboard::new()?)),
        #[cfg(target_os = "macos")]
        Desktop::Mac => Ok(Box::new(macos::MacClipboard::new()?)),
        #[cfg(target_os = "linux")]
        Desktop::Gnome => Ok(Box::new(linux::gnome::GnomeClipboard::new()?)),
        // The agent runs as root there, with the display's authority file: the desktop user's
        // session bus (Klipper, the GNOME extension) is out of its reach, the X server is not.
        #[cfg(target_os = "linux")]
        Desktop::X11 => Ok(Box::new(linux::X11Clipboard::new()?)),
        #[cfg(target_os = "linux")]
        Desktop::PortalWayland | Desktop::None => {
            if linux::kde::klipper_available() {
                return Ok(Box::new(linux::kde::KlipperClipboard::new()?));
            }
            // Says what is missing (the GNOME extension).
            Ok(Box::new(linux::gnome::GnomeClipboard::new()?))
        }
        #[allow(unreachable_patterns)]
        other => Err(not_on_this_os("clipboard", other)),
    }
}

/// Opens the host user that viewers' file transfers run as, for the calling thread only (see
/// [`FileAccess`]): the signed-in user, never SYSTEM or root. When the agent runs as that
/// user already, that is the agent's own account.
///
/// [`PlatformError::Transient`] when nobody is signed in (the sign-in screen is up).
pub fn open_file_access() -> Result<FileAccess, PlatformError> {
    #[cfg(target_os = "windows")]
    {
        return windows::files::open_file_access();
    }
    #[cfg(target_os = "linux")]
    {
        return linux::files::open_file_access();
    }
    #[cfg(target_os = "macos")]
    {
        return macos::files::open_file_access();
    }
    #[allow(unreachable_code)]
    Err(not_on_this_os("file transfer", Desktop::detect()))
}

/// Creates the on-screen "remote session active" indicator (red screen border).
///
/// Errors if it cannot be drawn; callers serving a real desktop must treat that
/// as fatal rather than run without a visible indicator.
pub fn create_indicator(desktop: Desktop) -> Result<Box<dyn ViewerIndicator>, PlatformError> {
    match desktop {
        #[cfg(target_os = "windows")]
        Desktop::Windows => Ok(Box::new(windows::BorderOverlay::new()?)),
        #[cfg(target_os = "macos")]
        Desktop::Mac => Ok(Box::new(macos::BorderOverlay::new()?)),
        // Under GNOME the border must come from the shell extension, and on other Wayland
        // desktops from a layer-shell surface: an X11 overlay would "succeed" against
        // XWayland yet never be visible, so there is no fallback to it.
        #[cfg(target_os = "linux")]
        Desktop::Gnome => Ok(Box::new(linux::gnome::GnomeBorder::new()?)),
        #[cfg(target_os = "linux")]
        Desktop::PortalWayland => match linux::wayland::LayerBorder::new() {
            Ok(b) => Ok(Box::new(b)),
            // GNOME that is still starting has no layer-shell either: say what it needs, and
            // keep the layer-shell's kind (the GNOME border is only a guess here).
            Err(layer) => match linux::gnome::GnomeBorder::new() {
                Ok(b) => Ok(Box::new(b)),
                Err(gnome) => Err(layer.map_message(|m| format!("{m} (GNOME: {gnome})"))),
            },
        },
        #[cfg(target_os = "linux")]
        Desktop::X11 => Ok(Box::new(linux::BorderOverlay::new()?)),
        Desktop::None => Err(no_session_yet()),
        #[allow(unreachable_patterns)]
        other => Err(not_on_this_os("on-screen indicator", other)),
    }
}

/// True while the host's lock screen is up and its picture is withheld from viewers,
/// who then show a "locked" notice. Windows and GNOME stream the lock screen (Windows:
/// lock and sign-in screens; GNOME: the border extension stays on there), so there it is
/// always false. macOS doesn't let a user's agent capture or type into the lock screen.
pub fn screen_locked() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::screen_locked()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// For GUI-subsystem Windows builds: reconnect to the launching terminal (if any) so command
/// line output is visible. No-op elsewhere.
pub fn attach_parent_console() {
    #[cfg(target_os = "windows")]
    windows::attach_parent_console();
}

/// Set by the Windows console launcher (`dalkerd.com`) for the `dalkerd.exe` it starts and
/// waits for: the terminal that ran it is waiting too, so the console is safe to read.
pub const CONSOLE_LAUNCHER_ENV: &str = "DALKER_CONSOLE_LAUNCHER";

/// For the Windows console launcher (`dalkerd.com`): survive Ctrl+C and Ctrl+Break so the
/// launcher keeps waiting for `dalkerd.exe`, which shares the console, gets the same signal and
/// decides for itself. Not inherited by child processes. No-op elsewhere.
pub fn outlive_console_ctrl_c() {
    #[cfg(target_os = "windows")]
    windows::outlive_console_ctrl_c();
}

/// Whether standard error goes anywhere. A GUI-subsystem Windows build started by the task
/// scheduler has no console, and launchd points a macOS LaunchAgent's at `/dev/null`, so the
/// agent logs to a file instead. Always true on Linux (systemd keeps the journal).
pub fn has_std_error() -> bool {
    #[cfg(target_os = "windows")]
    {
        windows::has_std_error()
    }
    #[cfg(target_os = "macos")]
    {
        macos::has_std_error()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::Desktop;

    #[test]
    fn gnome_wins_then_wayland_then_x11() {
        assert_eq!(Desktop::linux(true, true, true), Desktop::Gnome);
        assert_eq!(
            Desktop::linux(true, false, true),
            Desktop::Gnome,
            "GNOME on Xorg"
        );
        assert_eq!(
            Desktop::linux(false, true, true),
            Desktop::PortalWayland,
            "not XWayland"
        );
        assert_eq!(Desktop::linux(false, false, true), Desktop::X11);
        assert_eq!(Desktop::linux(false, false, false), Desktop::None);
        assert_eq!(Desktop::Mac.capture_name(), "screencapturekit");
    }
}
