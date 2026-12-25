//! 固定切点、按订阅分页及有界补发 / Fixed cuts, subscription-filtered pages and bounded replay.
use harness_server_core::{
    auth::{random_secret, Device},
    message_projection, prefetch_contract, text_decode, Error, Result,
};
use harness_store::{
    event_log::{append_in_tx, AppendedEvent, NewEvent},
    part_packing::{self, coalesce_part, slice_event, EventBounds},
    Store, StoreError,
};
pub use harness_types::events::LiveBlock;
use harness_types::DeviceScope;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Mutex},
};

mod baseline_parts;
mod content;
mod history;
mod live;
mod page;
mod project;
mod subscription;

use baseline_parts::BaselineParts;
use content::ContentCursor;
pub use history::HistoryRequest;
use live::{LiveBase, LiveFrame};
pub use project::{bound_message, project_run_quota_end, NoteSeqs};
pub use subscription::{
    BaselineCheckpoint, BaselineResume, Cursor, Replay, ReplayMetrics, Subscribe, SubscribeOptions, Subscription,
};
use subscription::{Mode, Pending};

/// 实时订阅 baseline 每页行数；它在 poll 中推送并与实时块交错，保持小页 / Live baseline rows per page; pushed from poll and interleaved with live blocks, so it stays small.
pub const PAGE_ROWS: usize = 32;
/// 只读历史（bounded session.events）每页行数上限；字节上限仍为 PAGE_BYTES / Read-only history row cap; PAGE_BYTES still bounds each page.
pub const HISTORY_PAGE_ROWS: usize = 500;
/// 合并扫描的绝对行数上限，限制 SQL 排序缓冲 / Absolute merged scan cap, bounding the SQL sorter.
const MAX_SCAN_ROWS: usize = 8192;
/// 子会话视图不显示的事件类型 / Event types the child session view never renders.
pub const CHILD_VIEW_EXCLUDED_TYPES: [&str; 4] = ["job.changed", "file.change", "file.preflight", "preflight.checked"];
pub const PAGE_BYTES: usize = 256 * 1024;
pub const BATCH_BYTES: usize = 512 * 1024;
const ROW_BYTES: usize = part_packing::REPLAY_ROW_BYTES;
/// 基线页最多扫描的行数倍数与单个合并分块的正文上限 / Baseline scan multiplier and merged part text cap.
const PART_SCAN_FACTOR: usize = 64;
const LIVE_HANDLES: usize = 4096;
const RECENT_TURNS: usize = 8;
const TOOL_INLINE_BYTES: usize = 8 * 1024;
pub const TIMELINE_WINDOW_V1: &str = "timeline_window_v1";
pub const BASELINE_COMPACT_V1: &str = "baseline_compact_v1";
pub const BASELINE_RESUME_V1: &str = "baseline_resume_v1";

/// How far the event log went when it was read last, for everybody who polls.
struct Cut {
    generation: u64,
    read_at: std::time::Instant,
    high: u64,
    floor: u64,
}

struct State {
    live: BTreeMap<String, Arc<LiveFrame>>,
    cut: Option<Cut>,
}

impl State {
    /// A slow reader can arrive after a faster one that read later. With its older cut the next poll of the others would
    /// find them ahead of the log, and they would have to load everything again.
    fn remember_cut(&mut self, cut: Cut) {
        if self.cut.as_ref().is_none_or(|known| known.high <= cut.high) {
            self.cut = Some(cut);
        }
    }
}

#[derive(Clone)]
pub struct Dispatcher {
    store: Store,
    state: Arc<Mutex<State>>,
    content_cursor: Arc<Mutex<Option<ContentCursor>>>,
    pub log_epoch: String,
    baseline_signing_key: [u8; 32],
    changes: tokio::sync::watch::Sender<u64>,
}

fn notify(method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","method":method,"params":params})
}

fn budget() -> Error {
    Error::rpc(-32008, "BUDGET_EXHAUSTED")
}

/// Puts a new session on the global stream, so that the devices that follow it (phones) subscribe to the session too.
pub fn list_session_in_tx(
    tx: &rusqlite::Transaction<'_>,
    event_id: &str,
    session_id: &str,
    title: &str,
    at_ms: i64,
) -> std::result::Result<AppendedEvent, StoreError> {
    let title: String = title.chars().take(200).collect();
    let payload = json!({ "session_id": session_id, "title": title });
    let kind = "session.listed";
    let event =
        NewEvent { event_id, stream_id: "global", kind, at_ms, operation_id: None, run_id: None, payload: &payload };
    append_in_tx(tx, &event)
}

pub fn decimal(s: &str) -> Result<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) || (s.len() > 1 && s.starts_with('0')) {
        return Err(Error::invalid());
    }
    s.parse().map_err(|_| Error::invalid())
}

impl Dispatcher {
    pub fn new(store: Store) -> Result<Self> {
        let epoch = random_secret()?;
        let log_epoch = store.write_with(move |tx, _| {
            tx.execute(
                "INSERT OR IGNORE INTO meta(key,value_json) VALUES ('log_epoch',?1)",
                [serde_json::to_string(&epoch)?],
            )?;
            let s: String = tx.query_row("SELECT value_json FROM meta WHERE key='log_epoch'", [], |r| r.get(0))?;
            Ok(serde_json::from_str(&s)?)
        })?;
        Self::with_log_epoch(store, log_epoch)
    }

    /// Hot generations reuse the existing epoch without a write transaction.
    pub fn new_hot(store: Store) -> Result<Self> {
        let log_epoch = store.read_with(|c| {
            let raw: String = c.query_row("SELECT value_json FROM meta WHERE key='log_epoch'", [], |r| r.get(0))?;
            Ok(serde_json::from_str(&raw)?)
        })?;
        Self::with_log_epoch(store, log_epoch)
    }

    fn with_log_epoch(store: Store, log_epoch: String) -> Result<Self> {
        let (changes, _) = tokio::sync::watch::channel(0u64);
        Ok(Self {
            store,
            content_cursor: Arc::default(),
            state: Arc::new(Mutex::new(State { live: BTreeMap::new(), cut: None })),
            log_epoch,
            baseline_signing_key: blake3::derive_key("minar baseline resume v1", random_secret()?.as_bytes()),
            changes,
        })
    }

    pub fn subscribe_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changes.subscribe()
    }

    pub fn notify_change(&self) {
        self.changes.send_modify(|v| *v = v.wrapping_add(1));
    }

    pub fn replay_version(&self) -> (u64, u64) {
        (self.store.write_generation(), *self.changes.borrow())
    }

    pub fn enqueue_stream_part(
        &self,
        op: impl Fn(&rusqlite::Transaction<'_>) -> std::result::Result<(), StoreError> + Send + 'static,
        done: impl FnOnce(std::result::Result<(), StoreError>) + Send + 'static,
    ) -> Result<()> {
        // Do not capture a Store handle in its own writer callback.
        let changes = self.changes.clone();
        self.store.enqueue_stream_write(op, move |result| {
            done(result);
            changes.send_modify(|v| *v = v.wrapping_add(1));
        })?;
        Ok(())
    }

    pub fn flush_stream_parts(&self) -> Result<()> {
        Ok(self.store.flush_stream_parts()?)
    }

    pub fn commit<T>(&self, operation: impl FnOnce(&Store) -> Result<T>) -> Result<T> {
        // The writer FIFO serializes transactions. A cut independently checks
        // finalizations in its own SQLite snapshot before freezing live frames.
        let result = operation(&self.store)?;
        self.notify_change();
        Ok(result)
    }

    fn cut(&self, force_fresh: bool) -> Result<(u64, u64)> {
        let generation = self.store.write_generation();
        let active: Vec<_> = {
            let state = self.state.lock().expect("dispatcher");
            if let Some(cut) = state.cut.as_ref().filter(|_| !force_fresh) {
                // Also refresh occasionally for writers on independent connections.
                if cut.generation == generation && cut.read_at.elapsed() < std::time::Duration::from_secs(2) {
                    return Ok((cut.high, cut.floor));
                }
            }
            state.live.values().map(|b| (b.session_id.clone(), b.message_id.clone())).collect()
        };
        // Read-only consistent snapshot runs completely outside Dispatcher::state lock.
        let (h, floor, retired) = self.store.read_with(move |c| {
            let snapshot = c.unchecked_transaction()?;
            let h: u64 = snapshot.query_row(
                "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='event'),0)",
                [],
                |r| r.get(0),
            )?;
            let floor: u64 = part_packing::floor(&snapshot, h + 1)?;
            let mut retired = Vec::new();
            if !active.is_empty() {
                let mut q = snapshot.prepare_cached("SELECT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND gseq<=?2 AND type='message.finalized' AND json_extract(payload_json,'$.message_id')=?3)")?;
                for (stream, id) in active {
                    if q.query_row((&stream, h, &id), |r| r.get::<_, bool>(0))? {
                        retired.push(id);
                    }
                }
            }
            Ok((h, floor, retired))
        })?;
        let mut state = self.state.lock().expect("dispatcher");
        for id in retired {
            state.live.remove(&id);
        }
        state.remember_cut(Cut { generation, read_at: std::time::Instant::now(), high: h, floor });
        Ok((h, floor))
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_older_cut_does_not_replace_a_newer_one() {
        let cut = |high| Cut { generation: 1, read_at: std::time::Instant::now(), high, floor: 0 };
        let mut state = State { live: BTreeMap::new(), cut: None };
        for (arrives, known) in [(7, 7), (5, 7), (7, 7), (9, 9)] {
            state.remember_cut(cut(arrives));
            assert_eq!(state.cut.as_ref().unwrap().high, known);
        }
    }
}
