//! What the servers left in the store.

use harness_store::{Store, StoreConfig};
use serde_json::Value;
use tempfile::TempDir;

pub struct Records {
    pub store: Store,
    pub session: String,
    pub history: History,
    _root: TempDir,
}

/// The events of one session, in their order.
#[derive(Debug)]
pub struct History(pub Vec<Event>);

#[derive(Debug)]
pub struct Event {
    pub kind: String,
    pub run: Option<String>,
    pub data: Value,
}

impl Records {
    pub fn read(root: TempDir, session: String) -> Self {
        let store = Store::open(StoreConfig::new(root.path().join("data"))).unwrap();
        let history = History::read(&store, &session);
        assert!(history.0.iter().any(|event| event.data.to_string().contains("hot deploy verified")), "{history:?}");
        Self { store, session, history, _root: root }
    }
}

impl History {
    pub fn read(store: &Store, session: &str) -> Self {
        let events = store.read_with(|db| {
            let mut query =
                db.prepare("SELECT type, run_id, payload_json FROM event WHERE stream_id=?1 ORDER BY seq")?;
            let rows = query.query_map([session], |row| {
                let data: String = row.get(2)?;
                Ok(Event { kind: row.get(0)?, run: row.get(1)?, data: serde_json::from_str(&data).unwrap() })
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        });
        Self(events.unwrap())
    }

    /// The events of this type, each with its place.
    pub fn all(&self, kind: &str) -> Vec<(usize, &Event)> {
        self.0.iter().enumerate().filter(|(_, event)| event.kind == kind).collect()
    }

    /// How many turns there were. Every one that began has ended well, and once.
    pub fn turns(&self) -> usize {
        let runs = |kind| self.all(kind).into_iter().map(|(_, event)| event.run.as_deref()).collect::<Vec<_>>();
        assert_eq!(runs("run.started"), runs("run.finished"), "{:?}", self.0);
        assert!(runs("run.failed").is_empty() && runs("run.cancelled").is_empty(), "{:?}", self.0);
        runs("run.started").len()
    }
}
