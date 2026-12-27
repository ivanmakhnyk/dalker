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

/// The chosen monitor, and how many times the choice changed: frames and input are tied to
/// the generation they belong to, so nothing meant for one monitor lands on another.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    /// `None` = the primary one.
    pub id: Option<String>,
    pub generation: u64,
}

pub struct Monitors {
    list: Lister,
    cache: Mutex<Option<(Instant, Vec<MonitorInfo>)>>,
    selected: watch::Sender<Selection>,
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
            selected: watch::channel(Selection::default()).0,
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

    /// Follows the choice (for the capture thread).
    pub fn subscribe(&self) -> watch::Receiver<Selection> {
        self.selected.subscribe()
    }

    /// The choice now.
    pub fn selection(&self) -> Selection {
        self.selected.borrow().clone()
    }

    /// Chooses the monitor called `id` (`None` or `"primary"` = the primary one). The new
    /// selection when that changed what is streamed, `None` when it was chosen already.
    pub fn select(&self, id: Option<&str>) -> Result<Option<Selection>, String> {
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
        let mut changed = None;
        self.selected.send_if_modified(|cur| {
            if cur.id == id {
                return false;
            }
            cur.id = id.clone();
            cur.generation += 1;
            tracing::info!(
                monitor = id.as_deref().unwrap_or("primary"),
                generation = cur.generation,
                "streamed monitor chosen"
            );
            changed = Some(cur.clone());
            true
        });
        Ok(changed)
    }

    /// For the host's info: every monitor, and the one streamed now (`null` when there is
    /// nothing to choose).
    pub fn info(&self) -> serde_json::Value {
        let list = self.list();
        let chosen = self.selected.borrow().id.clone();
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
        let chosen = m.select(Some("mock-2")).unwrap().expect("changed");
        assert_eq!(chosen.id.as_deref(), Some("mock-2"));
        assert_eq!(chosen.generation, 1);
        assert!(rx.has_changed().unwrap());
        assert_eq!(*rx.borrow_and_update(), chosen);
        assert_eq!(m.info()["monitor"], "mock-2");
        assert_eq!(m.select(Some("mock-2")), Ok(None), "no change");
        assert!(m
            .select(Some("HDMI-9"))
            .unwrap_err()
            .contains("\"mock-1\", \"mock-2\""));
        let back = m.select(Some("primary")).unwrap().expect("changed");
        assert_eq!((back.id, back.generation), (None, 2));
        assert_eq!(rx.borrow_and_update().id, None);
        assert_eq!(
            m.select(Some("mock-1")),
            Ok(None),
            "the primary one by name"
        );
        assert_eq!(m.info()["monitors"][1]["x"], 1280);
        assert_eq!(m.info()["monitors"][2]["id"], ALL_MONITORS);
        assert_eq!(m.info()["monitors"][2]["width"], 2560);
        assert_eq!(m.select(Some(ALL_MONITORS)).unwrap().unwrap().generation, 3);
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
        assert_eq!(m.select(None), Ok(None));
    }
}
