//! The X11 clipboard (the `CLIPBOARD` selection), for X11 sessions such as GNOME on Xorg, where
//! the agent runs as root with the display's authority file and so reaches neither the GNOME
//! Shell extension nor Klipper on the desktop user's session bus.
//!
//! X11 has no clipboard store: the app that copied owns the selection and hands the text to
//! whoever asks. So a thread of its own answers the requests while the agent owns it (text a
//! viewer copied), and XFixes says when another app takes it over. Transfers in parts (INCR,
//! used by apps for big copies) are not read: such a copy is not synced.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dalker_core::{Clipboard, ClipboardError, PlatformError, MAX_CLIPBOARD_BYTES};
use x11rb::connection::{Connection, RequestConnection as _};
use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, SelectionNotifyEvent,
    SelectionRequestEvent, Window, WindowClass, SELECTION_NOTIFY_EVENT,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{CURRENT_TIME, NONE};

/// How long the app that owns the clipboard has to hand over its text.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(1);

struct Atoms {
    clipboard: Atom,
    utf8: Atom,
    text: Atom,
    targets: Atom,
    incr: Atom,
    /// The property of our window the owner writes the text to.
    property: Atom,
}

impl Atoms {
    fn new(conn: &RustConnection) -> Result<Self, String> {
        let atom = |name: &str| -> Result<Atom, String> {
            conn.intern_atom(false, name.as_bytes())
                .map_err(|e| e.to_string())?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| e.to_string())
        };
        Ok(Self {
            clipboard: atom("CLIPBOARD")?,
            utf8: atom("UTF8_STRING")?,
            text: atom("TEXT")?,
            targets: atom("TARGETS")?,
            incr: atom("INCR")?,
            property: atom("DALKER_CLIPBOARD")?,
        })
    }
}

/// What the X server connection and the event thread share.
struct Shared {
    conn: RustConnection,
    window: Window,
    atoms: Atoms,
    /// Text a viewer copied, which the agent serves while it owns the clipboard.
    owned: Mutex<Option<String>>,
    /// Bumped whenever the clipboard gets a new owner (XFixes).
    serial: AtomicU64,
    /// The event thread is gone (the X server went away): open the clipboard again.
    dead: AtomicBool,
}

/// The `CLIPBOARD` selection of the X server in `DISPLAY`, plain text only.
pub struct X11Clipboard {
    shared: Arc<Shared>,
    /// Answers to our own requests for the clipboard's text.
    answers: Receiver<SelectionNotifyEvent>,
    /// Whether XFixes reports changes (otherwise the text is polled).
    xfixes: bool,
}

impl X11Clipboard {
    pub fn new() -> Result<Self, PlatformError> {
        let unavailable = |e: String| PlatformError::Transient(format!("X11 clipboard: {e}"));
        let (conn, screen) = x11rb::connect(None).map_err(|e| unavailable(e.to_string()))?;
        let root = conn.setup().roots[screen].root;
        let window = conn.generate_id().map_err(|e| unavailable(e.to_string()))?;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            window,
            root,
            -10,
            -10,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )
        .map_err(|e| unavailable(e.to_string()))?
        .check()
        .map_err(|e| unavailable(e.to_string()))?;
        let atoms = Atoms::new(&conn).map_err(unavailable)?;
        let xfixes = conn
            .xfixes_query_version(5, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some()
            && conn
                .xfixes_select_selection_input(
                    window,
                    atoms.clipboard,
                    SelectionEventMask::SET_SELECTION_OWNER
                        | SelectionEventMask::SELECTION_WINDOW_DESTROY
                        | SelectionEventMask::SELECTION_CLIENT_CLOSE,
                )
                .ok()
                .and_then(|c| c.check().ok())
                .is_some();
        conn.flush().map_err(|e| unavailable(e.to_string()))?;
        let shared = Arc::new(Shared {
            conn,
            window,
            atoms,
            owned: Mutex::new(None),
            serial: AtomicU64::new(0),
            dead: AtomicBool::new(false),
        });
        let (tx, answers) = mpsc::channel();
        let events = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("x11-clipboard".into())
            .spawn(move || run_events(&events, &tx))
            .map_err(|e| unavailable(e.to_string()))?;
        Ok(Self {
            shared,
            answers,
            xfixes,
        })
    }

    fn check_alive(&self) -> Result<(), ClipboardError> {
        if self.shared.dead.load(Ordering::SeqCst) {
            return Err(ClipboardError::Failed(
                "the connection to the X server was lost".into(),
            ));
        }
        Ok(())
    }

    /// Asks the clipboard's owner for its text as `target`. `Ok(None)` when it has none in
    /// that form, or more than is synced.
    fn request(&mut self, target: Atom) -> Result<Option<Vec<u8>>, ClipboardError> {
        let s = &self.shared;
        let failed = |e: &dyn std::fmt::Display| ClipboardError::Failed(e.to_string());
        // Answers that came too late for an earlier request.
        while self.answers.try_recv().is_ok() {}
        s.conn
            .convert_selection(
                s.window,
                s.atoms.clipboard,
                target,
                s.atoms.property,
                CURRENT_TIME,
            )
            .map_err(|e| failed(&e))?;
        s.conn.flush().map_err(|e| failed(&e))?;
        let answer = loop {
            match self.answers.recv_timeout(ANSWER_TIMEOUT) {
                Ok(a) if a.selection == s.atoms.clipboard && a.target == target => break a,
                Ok(_) => continue,
                Err(RecvTimeoutError::Timeout) => {
                    return Err(ClipboardError::Busy(
                        "the app that owns the clipboard did not answer".into(),
                    ))
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(ClipboardError::Failed(
                        "the connection to the X server was lost".into(),
                    ))
                }
            }
        };
        if answer.property == NONE {
            return Ok(None);
        }
        // Read one byte more than is synced, to tell a copy that is too big.
        let longs = (MAX_CLIPBOARD_BYTES / 4 + 1) as u32;
        let reply = s
            .conn
            .get_property(true, s.window, s.atoms.property, AtomEnum::ANY, 0, longs)
            .map_err(|e| failed(&e))?
            .reply()
            .map_err(|e| failed(&e))?;
        if reply.type_ == s.atoms.incr {
            tracing::debug!("clipboard text sent in parts (INCR): too big to sync");
            return Ok(None);
        }
        if reply.format != 8 || reply.bytes_after > 0 || reply.value.len() > MAX_CLIPBOARD_BYTES {
            return Ok(None);
        }
        Ok(Some(reply.value))
    }
}

impl Drop for X11Clipboard {
    fn drop(&mut self) {
        // Ends the event thread: it waits for its window's destruction.
        let _ = self.shared.conn.destroy_window(self.shared.window);
        let _ = self.shared.conn.flush();
    }
}

impl Clipboard for X11Clipboard {
    fn name(&self) -> &str {
        "x11"
    }

    fn change_marker(&mut self) -> Result<Option<u64>, ClipboardError> {
        self.check_alive()?;
        Ok(self
            .xfixes
            .then(|| self.shared.serial.load(Ordering::SeqCst)))
    }

    fn get_text(&mut self) -> Result<Option<String>, ClipboardError> {
        self.check_alive()?;
        let owner = self
            .shared
            .conn
            .get_selection_owner(self.shared.atoms.clipboard)
            .map_err(|e| ClipboardError::Failed(e.to_string()))?
            .reply()
            .map_err(|e| ClipboardError::Failed(e.to_string()))?
            .owner;
        if owner == NONE {
            return Ok(None);
        }
        if owner == self.shared.window {
            return Ok(self.shared.owned.lock().unwrap().clone());
        }
        if let Some(bytes) = self.request(self.shared.atoms.utf8)? {
            return Ok(Some(String::from_utf8_lossy(&bytes).into_owned()));
        }
        // Old apps offer Latin-1 only.
        Ok(self
            .request(AtomEnum::STRING.into())?
            .map(|bytes| bytes.iter().map(|&b| b as char).collect()))
    }

    fn set_text(&mut self, text: &str) -> Result<(), ClipboardError> {
        self.check_alive()?;
        let s = &self.shared;
        let failed = |e: &dyn std::fmt::Display| ClipboardError::Failed(e.to_string());
        *s.owned.lock().unwrap() = Some(text.to_owned());
        s.conn
            .set_selection_owner(s.window, s.atoms.clipboard, CURRENT_TIME)
            .map_err(|e| failed(&e))?;
        let owner = s
            .conn
            .get_selection_owner(s.atoms.clipboard)
            .map_err(|e| failed(&e))?
            .reply()
            .map_err(|e| failed(&e))?
            .owner;
        if owner != s.window {
            return Err(ClipboardError::Busy(
                "another app took the clipboard over".into(),
            ));
        }
        Ok(())
    }
}

/// The event thread: hands out the text a viewer copied, follows changes of owner and passes
/// on answers to our own requests. Ends when the window is destroyed or the connection is lost.
fn run_events(s: &Shared, answers: &mpsc::Sender<SelectionNotifyEvent>) {
    loop {
        let event = match s.conn.wait_for_event() {
            Ok(e) => e,
            Err(e) => {
                tracing::info!("X11 clipboard: connection lost: {e}");
                break;
            }
        };
        match event {
            Event::SelectionRequest(req) => {
                if let Err(e) = answer_request(s, &req) {
                    tracing::debug!("X11 clipboard: request not answered: {e}");
                }
            }
            Event::SelectionClear(ev) if ev.selection == s.atoms.clipboard => {
                s.owned.lock().unwrap().take();
            }
            Event::SelectionNotify(ev) => {
                let _ = answers.send(ev);
            }
            Event::XfixesSelectionNotify(ev) if ev.selection == s.atoms.clipboard => {
                s.serial.fetch_add(1, Ordering::SeqCst);
            }
            Event::DestroyNotify(ev) if ev.window == s.window => break,
            Event::Error(e) => tracing::debug!("X11 clipboard: {e:?}"),
            _ => {}
        }
    }
    s.dead.store(true, Ordering::SeqCst);
}

/// Gives another app the text a viewer copied, in the form it asks for.
fn answer_request(s: &Shared, req: &SelectionRequestEvent) -> Result<(), String> {
    let a = &s.atoms;
    // Very old clients name no property: the target is used as one.
    let property = if req.property == NONE {
        req.target
    } else {
        req.property
    };
    let owned = s.owned.lock().unwrap().clone();
    let served = match owned {
        Some(text) if req.selection == a.clipboard => {
            let max = s.conn.maximum_request_bytes().saturating_sub(64);
            if req.target == a.targets {
                let offered = [a.targets, a.utf8, a.text, AtomEnum::STRING.into()];
                s.conn
                    .change_property32(
                        PropMode::REPLACE,
                        req.requestor,
                        property,
                        AtomEnum::ATOM,
                        &offered,
                    )
                    .map_err(|e| e.to_string())?;
                true
            } else if (req.target == a.utf8 || req.target == a.text) && text.len() <= max {
                s.conn
                    .change_property8(
                        PropMode::REPLACE,
                        req.requestor,
                        property,
                        a.utf8,
                        text.as_bytes(),
                    )
                    .map_err(|e| e.to_string())?;
                true
            } else if req.target == u32::from(AtomEnum::STRING) && text.len() <= max {
                // Latin-1: what it can't hold becomes '?'.
                let latin1: Vec<u8> = text
                    .chars()
                    .map(|c| u8::try_from(u32::from(c)).unwrap_or(b'?'))
                    .collect();
                s.conn
                    .change_property8(
                        PropMode::REPLACE,
                        req.requestor,
                        property,
                        AtomEnum::STRING,
                        &latin1,
                    )
                    .map_err(|e| e.to_string())?;
                true
            } else {
                false
            }
        }
        _ => false,
    };
    let notify = SelectionNotifyEvent {
        response_type: SELECTION_NOTIFY_EVENT,
        sequence: 0,
        time: req.time,
        requestor: req.requestor,
        selection: req.selection,
        target: req.target,
        property: if served { property } else { NONE },
    };
    s.conn
        .send_event(false, req.requestor, EventMask::NO_EVENT, notify)
        .map_err(|e| e.to_string())?;
    s.conn.flush().map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs an X server (`DISPLAY`, e.g. `xvfb-run cargo test`); passes without one.
    #[test]
    fn text_moves_between_two_clients() {
        if std::env::var_os("DISPLAY").is_none_or(|d| d.is_empty()) {
            return;
        }
        let mut viewer_side = X11Clipboard::new().unwrap();
        let mut other_app = X11Clipboard::new().unwrap();
        let before = other_app.change_marker().unwrap();
        viewer_side.set_text("zażółć ✓ copy").unwrap();
        assert_eq!(
            viewer_side.get_text().unwrap().as_deref(),
            Some("zażółć ✓ copy")
        );
        assert_eq!(
            other_app.get_text().unwrap().as_deref(),
            Some("zażółć ✓ copy")
        );
        // Old apps get Latin-1.
        assert_eq!(
            other_app.request(AtomEnum::STRING.into()).unwrap(),
            Some(b"za?\xf3?? ? copy".to_vec())
        );
        // XFixes tells the other client of the new owner.
        if before.is_some() {
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while other_app.change_marker().unwrap() == before {
                assert!(std::time::Instant::now() < deadline, "no change reported");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        // And back: the other app copies, the first one loses the clipboard.
        other_app.set_text("from the host").unwrap();
        assert_eq!(
            viewer_side.get_text().unwrap().as_deref(),
            Some("from the host")
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while viewer_side.shared.owned.lock().unwrap().is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "ownership not cleared"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
