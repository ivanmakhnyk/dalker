//! Which of the host's monitors is streamed. There is one capture for every viewer and AI
//! agent, so the choice is the host's: when one viewer picks another monitor, everyone
//! watching sees it. It lasts until the agent restarts; a monitor that is unplugged falls back
//! to the primary one (in the capture and input backends) until it is back.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use dalker_core::{MonitorInfo, ALL_MONITORS};
use tokio::sync::watch;

/// How long a monitor list is reused: viewers poll the host's info every few seconds, and
/// asking GNOME for its monitors takes a D-Bus round trip.
const LIST_TTL: Duration = Duration::from_secs(2);

/// The most monitors `--mock-monitors` pretends to have.
pub const MAX_MOCK_MONITORS: u32 = 4;

type Lister = Box<dyn Fn() -> Vec<MonitorInfo> + Send + Sync>;

pub struct Monitors {
    list: Lister,
    cache: Mutex<Option<(Instant, Vec<MonitorInfo>)>>,
    /// The chosen monitor's id; `None` = the primary one.
    selected: watch::Sender<Option<String>>,
}

impl Monitors {
    /// The monitors of the desktop the agent serves, detected again on every look: GNOME may
    /// come up after the agent.
    pub fn native() -> Self {
        Self::with_lister(Box::new(|| {
            let desktop = dalker_platform::Desktop::detect();
            with_all(
                dalker_platform::monitors(desktop),
                dalker_platform::can_show_all_monitors(desktop),
            )
        }))
    }

    /// `count` pretend monitors of `width`×`height` side by side, `mock-1` (primary) first.
    pub fn mock(count: u32, width: u32, height: u32) -> Self {
        let list = with_all(mock_monitors(count, width, height), true);
        Self::with_lister(Box::new(move || list.clone()))
    }

    fn with_lister(list: Lister) -> Self {
        Self {
            list,
            cache: Mutex::new(None),
            selected: watch::channel(None).0,
        }
    }

    /// The monitors a viewer can choose from (empty or one: nothing to choose), and "all
    /// monitors" last where the host can show them as one picture.
    pub fn list(&self) -> Vec<MonitorInfo> {
        let mut cache = self.cache.lock().unwrap();
        if let Some((at, list)) = cache.as_ref() {
            if at.elapsed() < LIST_TTL {
                return list.clone();
            }
        }
        let list = (self.list)();
        *cache = Some((Instant::now(), list.clone()));
        list
    }

    fn fresh_list(&self) -> Vec<MonitorInfo> {
        *self.cache.lock().unwrap() = None;
        self.list()
    }

    /// Follows the choice (for the capture and input threads).
    pub fn subscribe(&self) -> watch::Receiver<Option<String>> {
        self.selected.subscribe()
    }

    /// Chooses the monitor called `id` (`None` or `"primary"` = the primary one). `Ok(true)`
    /// when that changed what is streamed.
    pub fn select(&self, id: Option<&str>) -> Result<bool, String> {
        let mut id = id
            .map(str::trim)
            .filter(|id| !id.is_empty() && *id != "primary");
        if let Some(wanted) = id {
            let list = self.fresh_list();
            let Some(found) = list.iter().find(|m| m.id == wanted) else {
                return Err(if list.len() < 2 {
                    "this host has no other monitor to show".into()
                } else {
                    format!(
                        "no monitor called {wanted:?}; the host has {}",
                        list.iter()
                            .map(|m| format!("{:?}", m.id))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                });
            };
            // Choosing the primary monitor by name is the same as choosing none.
            if found.primary {
                id = None;
            }
        }
        let id = id.map(str::to_owned);
        Ok(self.selected.send_if_modified(|cur| {
            if *cur == id {
                return false;
            }
            tracing::info!(
                monitor = id.as_deref().unwrap_or("primary"),
                "streamed monitor chosen"
            );
            *cur = id;
            true
        }))
    }

    /// For the host's info: every monitor, and the one streamed now (`null` when there is
    /// nothing to choose).
    pub fn info(&self) -> serde_json::Value {
        let list = self.list();
        let chosen = self.selected.borrow().clone();
        let streamed = MonitorInfo::pick(&list, chosen.as_deref()).map(|m| m.id.clone());
        serde_json::json!({
            "monitors": list,
            "monitor": streamed,
        })
    }
}

/// `monitors`, plus [`ALL_MONITORS`] (their bounding box) when there are several and `can`.
fn with_all(mut monitors: Vec<MonitorInfo>, can: bool) -> Vec<MonitorInfo> {
    if can && monitors.len() > 1 {
        if let Some((x, y, width, height)) = MonitorInfo::bounds(&monitors) {
            monitors.push(MonitorInfo {
                id: ALL_MONITORS.into(),
                name: "All monitors".into(),
                x,
                y,
                width,
                height,
                primary: false,
            });
        }
    }
    monitors
}

fn mock_monitors(count: u32, width: u32, height: u32) -> Vec<MonitorInfo> {
    (1..=count.clamp(1, MAX_MOCK_MONITORS))
        .map(|i| MonitorInfo {
            id: format!("mock-{i}"),
            name: format!("Display {i}"),
            x: ((i - 1) * width) as i32,
            y: 0,
            width,
            height,
            primary: i == 1,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choosing_a_monitor() {
        let m = Monitors::mock(2, 1280, 720);
        let mut rx = m.subscribe();
        assert_eq!(m.info()["monitor"], "mock-1", "the primary one by default");
        assert_eq!(m.select(Some("mock-2")), Ok(true));
        assert!(rx.has_changed().unwrap());
        assert_eq!(*rx.borrow_and_update(), Some("mock-2".into()));
        assert_eq!(m.info()["monitor"], "mock-2");
        assert_eq!(m.select(Some("mock-2")), Ok(false), "no change");
        assert!(m
            .select(Some("HDMI-9"))
            .unwrap_err()
            .contains("\"mock-1\", \"mock-2\""));
        assert_eq!(m.select(Some("primary")), Ok(true));
        assert_eq!(*rx.borrow_and_update(), None);
        assert_eq!(
            m.select(Some("mock-1")),
            Ok(false),
            "the primary one by name"
        );
        assert_eq!(m.info()["monitors"][1]["x"], 1280);
        assert_eq!(m.info()["monitors"][2]["id"], ALL_MONITORS);
        assert_eq!(m.info()["monitors"][2]["width"], 2560);
        assert_eq!(m.select(Some(ALL_MONITORS)), Ok(true));
        assert_eq!(m.info()["monitor"], ALL_MONITORS);
    }

    #[test]
    fn one_monitor_has_nothing_to_choose() {
        let m = Monitors::mock(1, 1280, 720);
        assert_eq!(m.list().len(), 1, "no \"all monitors\" with one monitor");
        assert_eq!(
            m.select(Some("mock-2")).unwrap_err(),
            "this host has no other monitor to show"
        );
        assert_eq!(m.select(None), Ok(false));
    }
}
