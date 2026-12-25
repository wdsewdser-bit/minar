//! 固定切点、按订阅分页及有界补发 / Fixed cuts, subscription-filtered pages and bounded replay.
use harness_server_core::{
    auth::{random_secret, Device},
    message_projection, prefetch_contract, text_decode, Error, Result,
};
use harness_store::{
    event_log::{append_in_tx, AppendedEvent, NewEvent},
    part_compaction::{self, coalesce_part, slice_event, EventBounds},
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
const ROW_BYTES: usize = part_compaction::REPLAY_ROW_BYTES;
/// 基线页最多扫描的行数倍数与单个合并分块的正文上限 / Baseline scan multiplier and merged part text cap.
const PART_SCAN_FACTOR: usize = 64;

const LIVE_HANDLES: usize = 4096;
const RECENT_TURNS: usize = 8;
const TOOL_INLINE_BYTES: usize = 8 * 1024;
pub const TIMELINE_WINDOW_V1: &str = "timeline_window_v1";
pub const BASELINE_COMPACT_V1: &str = "baseline_compact_v1";
pub const BASELINE_RESUME_V1: &str = "baseline_resume_v1";
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Cursor {
    pub subscription_key: String,
    pub log_epoch: String,
    pub gseq: String,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Subscribe {
    pub session_ids: Vec<String>,
    pub include_global: bool,
    pub mode: String,
    pub cursor: Option<Cursor>,
}
/// A signed position in a fixed baseline cut; no per-client server cache.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaselineCheckpoint {
    cut: u64,
    after: u64,
    next_part: u64,
    window: Option<(u64, u64)>,
    proof: String,
}

pub struct BaselineResume {
    pub checkpoint: Option<BaselineCheckpoint>,
}

/// What the client of a subscription understands beyond whole events and whole live blocks.
#[derive(Default)]
pub struct SubscribeOptions {
    /// A live block that grows is sent as its new end.
    pub live_deltas: bool,
    /// The baseline of a single session starts at its last turns; older ones are read as history.
    pub timeline_v1: bool,
    /// The stream parts of a finished message are joined in a baseline.
    pub compact_baseline: bool,
    /// The client can go on with a baseline that was cut off.
    pub baseline_resume: Option<BaselineResume>,
}

/// Which events of a session [`Dispatcher::history_page`] reads, and in which form.
#[derive(Clone, Copy, Default)]
pub struct HistoryRequest<'a> {
    pub session: &'a str,
    /// Session numbers, both exclusive.
    pub after: u64,
    pub before: Option<u64>,
    pub limit: usize,
    pub timeline_v1: bool,
    /// Start at the last turns before `before` instead of at `after`.
    pub recent: bool,
    /// The view of a subagent's session: event types it does not draw are left out, tool output is read on demand.
    pub child_view: bool,
}

// Only a frozen page needs to retain a whole block. After it is sent, the
// revision and two UTF-8 byte boundaries are sufficient for append deltas.
struct LiveBase {
    rev: String,
    text: usize,
    reasoning: usize,
    thinking_tokens: Option<u64>,
    updated_at_ms: Option<i64>,
}

#[derive(Clone)]
struct LiveFrame {
    block: LiveBlock,
    append_since: u64,
    encoded: usize,
}

impl std::ops::Deref for LiveFrame {
    type Target = LiveBlock;
    fn deref(&self) -> &LiveBlock {
        &self.block
    }
}

impl LiveFrame {
    fn delta(&self, base: &LiveBase) -> Option<harness_types::events::LiveBlockDelta> {
        use harness_types::events::{LiveBlockDelta, LiveFieldChange};
        let rev = decimal(&base.rev).ok()?;
        if rev >= decimal(&self.rev).ok()? {
            return None;
        }
        let field = |value: &str, offset: usize| {
            if rev < self.append_since {
                return Some(LiveFieldChange::Replace(value.to_owned()));
            }
            value.get(offset..).filter(|s| !s.is_empty()).map(|s| LiveFieldChange::Append(s.to_owned()))
        };
        Some(LiveBlockDelta {
            session_id: self.session_id.clone(),
            message_id: self.message_id.clone(),
            base_rev: base.rev.clone(),
            rev: self.rev.clone(),
            text: field(&self.text, base.text),
            reasoning: field(&self.reasoning, base.reasoning),
            thinking_tokens: (self.thinking_tokens != base.thinking_tokens).then(|| self.thinking_tokens.unwrap_or(0)),
            updated_at_ms: (self.updated_at_ms != base.updated_at_ms).then(|| self.updated_at_ms.unwrap_or(0)),
        })
    }
}
// A single bounded sequential read. Offsets on the wire remain Unicode
// scalar counts, while the next page starts at an already known byte boundary.
struct ContentCursor {
    sid: String,
    id: String,
    field: String,
    event_id: String,
    last_seq: u64,
    offset: u64,
    byte: usize,
    text: String,
}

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
/// 实际解码/读取计数与峰值预算，用于有界性回归 / Actual decode/read counts and peak budgets for boundedness regression.
#[derive(Default, Debug)]
pub struct ReplayMetrics {
    pub rows_read: u64,
    /// 各次查询 LIMIT 之和：语句要排序，选出多少行就投影多少行。远大于 rows_read 说明每页都在白扫。
    /// Sum of the LIMITs asked of the statement, which sorts and so projects every row it selects.
    /// Far above rows_read means each page scans rows it throws away.
    pub rows_requested: u64,
    pub decoded_bytes: u64,
    pub peak_page_bytes: usize,
    pub peak_batch_bytes: usize,
}
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Baseline,
    Resume,
    Tail,
}
// A bounded dictionary of parts actually sent on this connection. References are
// emitted only for byte-identical bodies; after a reconnect the dictionary starts empty.
#[derive(Default)]
struct BaselineParts(BTreeMap<(String, String, String), (String, String)>);

impl BaselineParts {
    fn compact(&mut self, events: &mut [Value]) {
        for event in events {
            let kind = event["type"].as_str().unwrap_or_default();
            if !matches!(kind, "message.part" | "message.finalized") {
                continue;
            }
            let (Some(stream), Some(message)) = (event["stream_id"].as_str(), event["data"]["message_id"].as_str())
            else {
                continue;
            };
            if kind == "message.part" {
                let (Some(field @ ("text" | "reasoning")), Some(gseq), Some(text)) =
                    (event["data"]["kind"].as_str(), event["gseq"].as_str(), event["data"]["text"].as_str())
                else {
                    continue;
                };
                let key = (stream.to_owned(), message.to_owned(), field.to_owned());
                if self.0.len() >= 32 && !self.0.contains_key(&key) {
                    self.0.clear();
                }
                let (_, body) = self.0.entry(key.clone()).or_insert_with(|| (gseq.to_owned(), String::new()));
                if body.len().saturating_add(text.len()) <= 64 * 1024 {
                    body.push_str(text);
                } else {
                    self.0.remove(&key);
                }
                continue;
            }
            let mut references = serde_json::Map::new();
            for field in ["text", "reasoning"] {
                if let Some((first, body)) = self.0.remove(&(stream.to_owned(), message.to_owned(), field.to_owned())) {
                    if body.len() >= 128 && event["data"][field].as_str() == Some(body.as_str()) {
                        references.insert(field.into(), Value::String(first));
                    }
                }
            }
            if let Some(data) = event["data"].as_object_mut().filter(|_| !references.is_empty()) {
                for field in references.keys() {
                    data.remove(field);
                }
                data.insert("baseline_from_parts".into(), Value::Object(references));
            }
        }
    }
}

struct Pending {
    cut: u64,
    after: u64,
    mode: Mode,
    exact_page: bool,
    window: Option<(u64, u64)>,
    events_done: bool,
    live: VecDeque<Arc<LiveFrame>>,
    part: u64,
    empty_baseline: bool,
    continued_baseline: bool,
}
pub struct Subscription {
    sessions: BTreeSet<String>,
    global: bool,
    manage: bool,
    pub key: String,
    pub through: u64,
    live_deltas: bool,
    timeline_v1: bool,
    baseline_resumable: bool,
    /// 子会话视图：跳过不显示的类型，工具输出按需取 / Child view: skip unrendered types, defer tool content.
    child_view: bool,
    baseline_parts: Option<BaselineParts>,
    live_bases: BTreeMap<String, LiveBase>,
    pending: Option<Pending>,
    /// 回放期间复用的会话序号集合，追上后丢弃 / Session seqs reused while replaying, dropped once caught up.
    note_seqs: Option<NoteSeqs>,
    pub metrics: ReplayMetrics,
}
/// 校验笔记证据要用会话的全部逻辑序号。读一次要走完整条流，大会话上百毫秒，
/// 而回放里每条带笔记的助手消息都要用，所以一次回放只读一次。
/// Validating note evidence needs every logical seq of the session. Reading them walks the
/// whole stream, over a hundred milliseconds on a large session, and every replayed assistant
/// message with notes needs them, so one replay reads them once.
pub struct NoteSeqs {
    sid: String,
    through: u64,
    all: BTreeSet<u64>,
}
pub struct Replay {
    pub acceptance: Value,
    pub notifications: Vec<Value>,
    pub subscription: Subscription,
}
/// 单条超大消息也必须能送达，否则游标原地不动、整个订阅报废。先截思考，再截正文，
/// 全文由 message.content 分块读取；仍超限时丢弃可选字段。
/// A single oversized message must still be delivered or the cursor never advances. Defer
/// reasoning first, then text (both readable through message.content), then drop optional fields.
pub fn bound_message(event: &mut Value) -> Result<()> {
    const LIMIT: usize = PAGE_BYTES - 2048;
    const PREVIEW_CHARS: usize = 1024;
    if event["type"] != "message.finalized" || !event["data"]["content_ref"].is_object() {
        return Ok(());
    }
    for (field, flag) in [("reasoning", "reasoning_deferred"), ("text", "content_deferred")] {
        if serde_json::to_vec(event)?.len() <= LIMIT {
            return Ok(());
        }
        let Some(full) = event["data"][field].as_str() else { continue };
        if full.chars().nth(PREVIEW_CHARS).is_none() {
            continue;
        }
        let preview: String = full.chars().take(PREVIEW_CHARS).collect();
        event["data"][field] = json!(preview);
        event["data"][flag] = json!(true);
    }
    for field in ["note_diagnostics", "note_attribute_diagnostics", "parts", "notification", "attachments"] {
        if serde_json::to_vec(event)?.len() <= LIMIT {
            break;
        }
        if let Some(data) = event["data"].as_object_mut() {
            data.remove(field);
        }
    }
    Ok(())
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
/// Historical/reconnected clients get the persisted turn quota reading with the terminal event.
pub fn project_run_quota_end(store: &Store, event: &mut Value) {
    let (Some(sid), Some(run)) = (event["stream_id"].as_str(), event["run_id"].as_str()) else {
        return;
    };
    let raw: Option<String> = store
        .read_with(|c| {
            Ok(c.query_row("SELECT data_json FROM run_quota_end WHERE session_id=?1 AND run_id=?2", (sid, run), |r| {
                r.get(0)
            })
            .ok())
        })
        .ok()
        .flatten();
    if let Some(data) = raw.and_then(|s| serde_json::from_str::<Value>(&s).ok()) {
        event["data"]["quota_reading"] = data;
    }
}

pub fn decimal(s: &str) -> Result<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) || (s.len() > 1 && s.starts_with('0')) {
        return Err(Error::invalid());
    }
    s.parse().map_err(|_| Error::invalid())
}
impl Subscription {
    fn sees_live(&self, b: &LiveBlock) -> bool {
        self.sessions.contains(&b.session_id)
    }
    fn remember_live(&mut self, frame: Arc<LiveFrame>) {
        self.live_bases.insert(
            frame.message_id.clone(),
            LiveBase {
                rev: frame.rev.clone(),
                text: frame.text.len(),
                reasoning: frame.reasoning.len(),
                thinking_tokens: frame.thinking_tokens,
                updated_at_ms: frame.updated_at_ms,
            },
        );
    }
    pub fn replay_pending(&self) -> bool {
        self.pending.is_some()
    }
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

    // Only the bridge calls this with append-only, consecutive turn state.
    // A reader still holding a frozen page gets its own immutable revision.
    pub fn append_live(
        &self,
        session: &str,
        id: &str,
        rev: u64,
        text: &str,
        reasoning: &str,
        thinking_tokens: Option<u64>,
        updated_at_ms: Option<i64>,
    ) -> Result<()> {
        let opt_u64_len = |key_len: usize, val: Option<u64>| match val {
            Some(v) => 1 + key_len + 3 + v.to_string().len(),
            None => 0,
        };
        let opt_i64_len = |key_len: usize, val: Option<i64>| match val {
            Some(v) => 1 + key_len + 3 + v.to_string().len(),
            None => 0,
        };
        let mut state = self.state.lock().expect("dispatcher");
        if let Some(frame) = state.live.get_mut(id) {
            if frame.session_id != session || decimal(&frame.rev)?.checked_add(1) != Some(rev) {
                return Err(Error::invalid());
            }
            let added = text.get(frame.text.len()..).ok_or_else(Error::invalid)?;
            let thought = reasoning.get(frame.reasoning.len()..).ok_or_else(Error::invalid)?;
            let next = rev.to_string();
            let old_meta = opt_u64_len(15, frame.block.thinking_tokens) + opt_i64_len(13, frame.block.updated_at_ms);
            let new_meta = opt_u64_len(15, thinking_tokens) + opt_i64_len(13, updated_at_ms);
            let encoded = frame.encoded - frame.rev.len() - old_meta
                + next.len()
                + new_meta
                + serde_json::to_vec(added)?.len()
                + serde_json::to_vec(thought)?.len()
                - 4;
            if encoded > ROW_BYTES {
                return Err(budget());
            }
            let frame = Arc::make_mut(frame);
            frame.block.text.push_str(added);
            frame.block.reasoning.push_str(thought);
            frame.block.thinking_tokens = thinking_tokens;
            frame.block.updated_at_ms = updated_at_ms;
            frame.block.rev = next;
            frame.encoded = encoded;
            drop(state);
            self.notify_change();
            return Ok(());
        }
        drop(state);
        self.set_live(LiveBlock {
            session_id: session.to_owned(),
            message_id: id.to_owned(),
            rev: rev.to_string(),
            text: text.to_owned(),
            reasoning: reasoning.to_owned(),
            thinking_tokens,
            updated_at_ms,
        })
    }

    pub fn set_live(&self, block: LiveBlock) -> Result<()> {
        if block.message_id.is_empty() || block.session_id.is_empty() || block.session_id == "global" {
            return Err(Error::invalid());
        }
        let encoded = serde_json::to_vec(&block)?.len();
        if encoded > ROW_BYTES {
            return Err(budget());
        }
        let rev = decimal(&block.rev)?;
        {
            let state = self.state.lock().expect("dispatcher");
            if let Some(old) = state.live.get(&block.message_id) {
                if old.session_id != block.session_id || decimal(&old.rev)? >= rev {
                    return Err(Error::invalid());
                }
            }
        }
        // Release Dispatcher::state before SQLite read so concurrent live frames / subscribers never stall on I/O.
        // 只查询完成存在性，不物化历史载荷或永久积累完成 ID / Query only finalization existence, without payload history or a permanent ID cache.
        let id = block.message_id.clone();
        let stream = block.session_id.clone();
        let finalized: bool = self.store.read_with(|c| {
            let mut q = c.prepare_cached("SELECT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND type='message.finalized' AND json_extract(payload_json,'$.message_id')=?2)")?;
            Ok(q.query_row((stream, id), |r| r.get(0))?)
        })?;
        if finalized {
            return Err(Error::invalid());
        }
        let mut append_since = rev;
        let mut state = self.state.lock().expect("dispatcher");
        if let Some(old) = state.live.get(&block.message_id) {
            if old.session_id != block.session_id || decimal(&old.rev)? >= rev {
                return Err(Error::invalid());
            }
            if block.text.starts_with(&old.text) && block.reasoning.starts_with(&old.reasoning) {
                append_since = old.append_since;
            }
        }
        state.live.insert(block.message_id.clone(), Arc::new(LiveFrame { block, append_since, encoded }));
        drop(state);
        self.notify_change();
        Ok(())
    }
    /// 只清除指定回合消息的活块；同一会话里已自动启动的下一排队回合的活块必须保留。
    /// Clear only the given turn message's live block; a queued next turn of the same session may already be streaming.
    pub fn clear_live_message(&self, session_id: &str, message_id: &str) -> Result<()> {
        self.state
            .lock()
            .expect("dispatcher")
            .live
            .retain(|_, b| !(b.session_id == session_id && b.message_id == message_id));
        self.notify_change();
        Ok(())
    }
    /// 某会话当前活块的消息 ID（诊断与测试用）/ Message ids of a session's live blocks (diagnostics and tests).
    pub fn live_message_ids(&self, session_id: &str) -> Vec<String> {
        let mut ids: Vec<String> = self
            .state
            .lock()
            .expect("dispatcher")
            .live
            .values()
            .filter(|b| b.session_id == session_id)
            .map(|b| b.message_id.clone())
            .collect();
        ids.sort();
        ids
    }

    pub fn commit<T>(&self, operation: impl FnOnce(&Store) -> Result<T>) -> Result<T> {
        // The writer FIFO serializes transactions. A cut independently checks
        // finalizations in its own SQLite snapshot before freezing live frames.
        let result = operation(&self.store)?;
        self.notify_change();
        Ok(result)
    }
    pub fn remove_session_live(&self, session_id: &str) {
        let mut state = self.state.lock().expect("dispatcher");
        state.live.retain(|_, b| b.session_id != session_id);
        drop(state);
        self.content_cursor.lock().expect("content cursor").take_if(|c| c.sid == session_id);
        self.notify_change();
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
            let floor: u64 = part_compaction::floor(&snapshot, h + 1)?;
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
    fn freeze_live(state: &State, subscription: &Subscription, changed: bool) -> Result<VecDeque<Arc<LiveFrame>>> {
        let mut out = VecDeque::new();
        for b in state.live.values().filter(|b| subscription.sees_live(b)) {
            if changed
                && subscription.live_bases.get(&b.message_id).map(|base| base.rev.as_str()) == Some(b.rev.as_str())
            {
                continue;
            }
            if out.len() == LIVE_HANDLES {
                return Err(budget());
            }
            out.push_back(Arc::clone(b));
        }
        Ok(out)
    }
    pub fn begin(&self, device: &Device, request: Subscribe, options: SubscribeOptions) -> Result<Replay> {
        let SubscribeOptions { live_deltas, timeline_v1, compact_baseline, baseline_resume } = options;
        device.require(DeviceScope::Read)?;
        if request.session_ids.len() > 500 || request.session_ids.iter().any(|s| s.is_empty() || s == "global") {
            return Err(Error::invalid());
        }
        let sessions: BTreeSet<String> = request.session_ids.into_iter().collect();
        let key = blake3::hash(
            serde_json::to_string(&json!([
                sessions,
                request.include_global,
                [1, (if timeline_v1 { 1 } else { 0 }) | (if compact_baseline { 2 } else { 0 })],
                device.id,
                device.auth_revision
            ]))?
            .as_bytes(),
        )
        .to_hex()
        .to_string();
        let baseline_resumable = baseline_resume.is_some();
        let continuation = baseline_resume.and_then(|resume| resume.checkpoint);
        let mut subscription = Subscription {
            sessions,
            global: request.include_global,
            manage: device.scopes.contains(&DeviceScope::Manage),
            key: key.clone(),
            through: 0,
            live_deltas,
            timeline_v1,
            baseline_resumable,
            child_view: false,
            baseline_parts: (compact_baseline && request.mode == "baseline").then(BaselineParts::default),
            live_bases: BTreeMap::new(),
            pending: None,
            note_seqs: None,
            metrics: ReplayMetrics::default(),
        };
        // A new subscription always takes a fresh durable cut (outside Dispatcher::state lock).
        let (h, floor) = self.cut(true)?;
        // 先验证切点/游标，验证通过前不读取任何事件正文 / Validate cut/cursor before reading any event bodies.
        let (mode, after) = match request.mode.as_str() {
            "baseline" => {
                if request.cursor.is_some() {
                    return Err(Error::invalid());
                }
                let after = if let Some(cp) = &continuation {
                    let proof = blake3::Hash::from_hex(&cp.proof).map_err(|_| Error::invalid())?;
                    if self.sign_baseline(&key, cp) != proof || cp.cut > h {
                        return Err(Error::rpc(-32011, "RESET_REQUIRED"));
                    }
                    if cp.after < floor.saturating_sub(1) {
                        return Err(Error::rpc(-32012, "CURSOR_EXPIRED"));
                    }
                    cp.after
                } else {
                    0
                };
                (Mode::Baseline, after)
            }
            "resume" => {
                if continuation.is_some() {
                    return Err(Error::invalid());
                }
                let c = request.cursor.ok_or_else(Error::invalid)?;
                if c.subscription_key != key || c.log_epoch != self.log_epoch {
                    return Err(Error::rpc(-32011, "RESET_REQUIRED"));
                }
                let n = decimal(&c.gseq)?;
                if n > h {
                    return Err(Error::rpc(-32013, "CURSOR_AHEAD"));
                }
                if n < floor.saturating_sub(1) {
                    return Err(Error::rpc(-32012, "CURSOR_EXPIRED"));
                }
                (Mode::Resume, n)
            }
            _ => return Err(Error::invalid()),
        };
        let window = if let Some(cp) = &continuation {
            cp.window
        } else if timeline_v1 && mode == Mode::Baseline && subscription.sessions.len() == 1 {
            let session = subscription.sessions.first().expect("one session");
            self.store.read_with(|c| part_compaction::recent_window(c, session, h, true, RECENT_TURNS))?
        } else {
            None
        };
        subscription.through = after;
        // Retain the durable cut, but refresh ephemeral live snapshots on a new socket.
        let live = {
            let state = self.state.lock().expect("dispatcher");
            Self::freeze_live(&state, &subscription, false)?
        };
        let cut = continuation.as_ref().map_or(h, |cp| cp.cut);
        subscription.pending = Some(Pending {
            cut,
            after,
            mode,
            exact_page: false,
            window,
            events_done: after == cut,
            live,
            part: continuation.as_ref().map_or(0, |cp| cp.next_part),
            empty_baseline: mode == Mode::Baseline,
            continued_baseline: continuation.is_some(),
        });
        let notifications = self.advance(&mut subscription)?;
        Ok(Replay {
            acceptance: json!({"subscription_key":key,"mode":request.mode,"cut_gseq":cut.to_string()}),
            notifications,
            subscription,
        })
    }
    fn sign_baseline(&self, subscription_key: &str, cp: &BaselineCheckpoint) -> blake3::Hash {
        let data = json!([subscription_key, cp.cut, cp.after, cp.next_part, cp.window]).to_string();
        blake3::keyed_hash(&self.baseline_signing_key, data.as_bytes())
    }

    /// UTF-8 字符分页正文读取；帧大小独立于原始正文大小 / Character-paged reads keep frames bounded independently of body size.
    pub fn message_content(&self, params: Value) -> Result<Value> {
        let sid = params["session_id"].as_str().ok_or_else(Error::invalid)?;
        let id = params["message_id"].as_str().ok_or_else(Error::invalid)?;
        let offset = params.get("offset").map(|v| v.as_u64().ok_or_else(Error::invalid)).transpose()?.unwrap_or(0);
        let limit = params
            .get("limit")
            .map(|v| v.as_u64().ok_or_else(Error::invalid))
            .transpose()?
            .unwrap_or(32768)
            .clamp(1, 32768);
        let field = match params.get("field") {
            None => "text",
            Some(value) => value.as_str().filter(|f| matches!(*f, "text" | "reasoning")).ok_or_else(Error::invalid)?,
        };
        let cached = self
            .content_cursor
            .lock()
            .expect("content cursor")
            .take_if(|c| c.sid == sid && c.id == id && c.field == field && c.offset == offset);
        if let Some(cursor) = cached {
            // Never serve after removal/replacement. Any new event on this
            // stream also invalidates display metadata (e.g. accepted input).
            let current: bool = self.store.read_with(|c| {
                Ok(c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM event e JOIN stream s ON s.id=e.stream_id
                 WHERE e.event_id=?1 AND e.stream_id=?2 AND s.last_seq=?3)",
                    (&cursor.event_id, sid, cursor.last_seq),
                    |r| r.get(0),
                )?)
            })?;
            if current {
                return Ok(self.content_page(cursor, limit as usize));
            }
        }
        let raw: Option<(String,u64,String,u64)> = self.store.read_with(|c| {
            // 去重清理把重复消息的事件改写成了规范 id；客户端旧缓存里可能还拿着重复 id / Cleanup rewrote duplicates to the canonical id; stale client caches may still hold the duplicate.
            let canonical: Option<String> = {
                let mut q = c.prepare("SELECT canonical_id FROM message_alias WHERE duplicate_id=?1 AND session_id=?2")?;
                let mut rows = q.query((id,sid))?;
                if let Some(row) = rows.next()? { Some(row.get(0)?) } else { None }
            };
            let id = canonical.as_deref().unwrap_or(id);
            let mut q = c.prepare("SELECT payload_json,seq,event_id,(SELECT last_seq FROM stream WHERE id=?1) FROM event WHERE stream_id=?1 AND type IN ('message.finalized','input.enqueued') AND json_extract(payload_json,'$.message_id')=?2 ORDER BY gseq DESC LIMIT 1")?;
            let mut rows = q.query((sid,id))?;
            Ok(if let Some(row) = rows.next()? { Some((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)) } else { None })
        })?;
        let (raw, seq, event_id, last_seq) = raw.ok_or_else(Error::not_found)?;
        let mut data: Value = serde_json::from_str(&raw)?;
        if data.get("input_id").is_some() && !data["role"].is_string() {
            data["role"] = json!("user");
        }
        let mut event = json!({"type":"message.finalized","stream_id":sid,"seq":seq.to_string(),"data":data});
        self.project_event(&mut event)?;
        let Value::String(text) = event["data"].get_mut(field).map(Value::take).unwrap_or_default() else {
            return Err(Error::not_found());
        };
        let byte = if offset == 0 {
            0
        } else {
            let previous = usize::try_from(offset - 1).map_err(|_| Error::invalid())?;
            text.char_indices().nth(previous).map(|(i, c)| i + c.len_utf8()).ok_or_else(Error::invalid)?
        };
        Ok(self.content_page(
            ContentCursor {
                sid: sid.to_owned(),
                id: id.to_owned(),
                field: field.to_owned(),
                event_id,
                last_seq,
                offset,
                byte,
                text,
            },
            limit as usize,
        ))
    }

    fn content_page(&self, mut cursor: ContentCursor, limit: usize) -> Value {
        let tail = &cursor.text[cursor.byte..];
        let Some((n, _)) = tail.char_indices().nth(limit) else {
            return json!({"text":tail,"next_offset":null});
        };
        let page = json!({"text":&tail[..n],"next_offset":cursor.offset+limit as u64});
        if cursor.text.capacity() <= 16 * 1024 * 1024 && cursor.sid.len() + cursor.id.len() <= 1024 {
            cursor.byte += n;
            cursor.offset += limit as u64;
            *self.content_cursor.lock().expect("content cursor") = Some(cursor);
        }
        page
    }

    /// 不可变 Blob 引用投影（在线与重连共用）/ Immutable blob projection shared by live and replay.
    /// 截至 through 的会话逻辑序号。缓存里是整条流的序号，取其中不超过 through 的部分，
    /// 与直接按 through 读出来的集合相同：各行覆盖的序号区间互不重叠且按序排列。
    /// The session's logical seqs up to `through`. The cache holds the whole stream; its part at
    /// or below `through` equals a direct read, because rows cover disjoint, ordered seq ranges.
    fn note_seqs(&self, cache: &mut Option<NoteSeqs>, sid: &str, through: u64) -> Result<BTreeSet<u64>> {
        if !cache.as_ref().is_some_and(|c| c.sid == sid && c.through >= through) {
            let all = self.store.read_with(|c| part_compaction::session_seqs(c, sid, u64::MAX))?;
            let covered = all.last().copied().unwrap_or(0);
            if covered < through {
                return Ok(self.store.read_with(|c| part_compaction::session_seqs(c, sid, through))?);
            }
            *cache = Some(NoteSeqs { sid: sid.to_owned(), through: covered, all });
        }
        Ok(cache.as_ref().expect("note seqs cached").all.range(..=through).copied().collect())
    }
    pub fn project_event(&self, event: &mut Value) -> Result<()> {
        self.project_event_with(event, &mut None, None)
    }
    fn project_event_with(
        &self,
        event: &mut Value,
        note_seqs: &mut Option<NoteSeqs>,
        mut batch_cache: Option<&mut message_projection::ProjectionBatchCache>,
    ) -> Result<()> {
        let kind = event["type"].as_str().unwrap_or("").to_owned();
        prefetch_contract::project(&kind, &mut event["data"]);
        if kind == "session.created" && event["data"]["backend"] == "claude-bridge" {
            if let Some(id) = event["data"]["model"].as_str() {
                event["data"]["model"] = json!(harness_providers::claude_bridge::normalize_claude_model(id));
            }
        }
        for pointer in ["/data/explicit_model", "/data/patch/explicit_model"] {
            if let Some(id) =
                event.pointer(pointer).and_then(Value::as_str).and_then(|id| id.strip_prefix("claude-bridge/"))
            {
                let canonical =
                    format!("claude-bridge/{}", harness_providers::claude_bridge::normalize_claude_model(id));
                if let Some(value) = event.pointer_mut(pointer) {
                    *value = json!(canonical);
                }
            }
        }
        if let Some(id) = event["data"]["message_id"].as_str() {
            let canonical: Option<String> = match batch_cache.as_deref_mut() {
                Some(cache) => cache.resolve_alias(&self.store, id)?,
                None => self.store.read_with(|c| {
                    let mut q = c.prepare_cached("SELECT canonical_id FROM message_alias WHERE duplicate_id=?1")?;
                    let mut rows = q.query([id])?;
                    Ok(if let Some(r) = rows.next()? { Some(r.get(0)?) } else { None })
                })?,
            };
            if let Some(id) = canonical {
                event["data"]["message_id"] = json!(id);
            }
        }
        if kind == "input.enqueued" {
            message_projection::project_input(&self.store, &mut event["data"])?;
        }
        if kind == "run.finished" {
            project_run_quota_end(&self.store, event);
        }
        if kind == "message.finalized" {
            if let Some(hash) = event["data"]["content_ref"]["blake3"].as_str() {
                if let Some(bytes) = self.store.get_blob(hash)? {
                    if let Ok(message) = serde_json::from_slice::<harness_types::Message>(&bytes) {
                        if let Some(usage) = message.native_items.iter().rev().find(|i| i.kind == "token_usage") {
                            event["data"]["raw_thinking_tokens"] = usage.payload["reasoning_tokens"].clone();
                            event["data"]["backend"] = json!(usage.backend);
                        }
                        event["data"]["reasoning"] = json!(message
                            .blocks
                            .iter()
                            .filter_map(|b| if let harness_types::Block::Reasoning { text, .. } = b {
                                Some(text.as_str())
                            } else {
                                None
                            })
                            .collect::<Vec<_>>()
                            .join("\n"));
                        if let harness_types::Provenance::Model { model_id, .. } = &message.source {
                            event["data"]["selected_model"] = json!(model_id);
                        }
                        if let Some(model) = message
                            .native_items
                            .iter()
                            .rev()
                            .find(|i| i.kind == "actual_model")
                            .and_then(|i| i.payload["model"].as_str())
                        {
                            event["data"]["actual_model"] = json!(model);
                        }
                        if let Some(item) = message.native_items.iter().rev().find(|i| i.kind == "job_notification") {
                            event["data"]["role"] = json!("system_notification");
                            event["data"]["notification"] = item.payload.clone();
                        } else if message.source == harness_types::Provenance::CoreSynthetic
                            && !message.blocks.is_empty()
                            && message.blocks.iter().all(|b| matches!(b, harness_types::Block::HarnessNote { .. }))
                        {
                            event["data"]["role"] = json!("harness_note");
                        }
                        let text = message
                            .blocks
                            .iter()
                            .filter_map(|b| match b {
                                harness_types::Block::Text { text } => Some(text.as_str()),
                                harness_types::Block::SystemSquash { summary, .. } => Some(summary.as_str()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        if message.role == harness_types::Role::Assistant && !message.extracted_notes.is_empty() {
                            let sid = event["stream_id"].as_str().unwrap_or("");
                            let through = event["seq"].as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                            let valid = self.note_seqs(note_seqs, sid, through)?;
                            let parsed = harness_context::extract_notes_with_seqs(
                                &text,
                                &harness_types::HarnessFeatures::ultra_saver(),
                                &valid,
                            );
                            event["data"]["text"] = json!(parsed.cleaned_text);
                            event["data"]["note_diagnostics"] = json!(parsed.diagnostics);
                            let mut attrs = Vec::new();
                            for note in parsed.notes {
                                if !matches!(
                                    note.kind.as_str(),
                                    "decision" | "progress" | "constraint" | "reasoning" | "pinned_slice"
                                ) {
                                    attrs.push("INVALID_NOTE_KIND");
                                }
                                if note.status.as_deref() == Some("completed") {
                                    attrs.push("NORMALIZED_NOTE_STATUS");
                                } else if note.status.as_deref().is_some_and(|s| {
                                    !matches!(
                                        s,
                                        "todo" | "active" | "done" | "blocked" | "revoked" | "unverified_evidence"
                                    )
                                }) {
                                    attrs.push("INVALID_NOTE_STATUS");
                                }
                            }
                            event["data"]["note_attribute_diagnostics"] = json!(attrs);
                        } else {
                            event["data"]["text"] = json!(text);
                        }
                    } else {
                        event["data"]["text"] = json!(text_decode::decode_text(&bytes));
                    }
                }
            }
        }
        if kind == "message.finalized" {
            let sid = event["stream_id"].as_str().unwrap_or("").to_owned();
            match batch_cache {
                Some(cache) => {
                    message_projection::project_message_cached(&self.store, &sid, &mut event["data"], cache)?
                }
                None => message_projection::project_message(&self.store, &sid, &mut event["data"])?,
            }
        }
        if kind == "context.activated" {
            if let Some(hash) = event["data"]["context_spec_ref"]["blake3"].as_str() {
                if let Some(bytes) = self.store.get_blob(hash)? {
                    let spec: harness_runtime::ContextSpecPayload = serde_json::from_slice(&bytes)?;
                    event["data"]["active_message_ids"] =
                        json!(spec.active_messages.iter().map(|m| m.id.as_str()).collect::<Vec<_>>());
                    if let Some(seq) = spec.through_seq {
                        event["data"]["through_seq"] = json!(seq.to_string());
                    }
                }
            }
        }
        Ok(())
    }

    pub fn tool_content(&self, params: Value) -> Result<Value> {
        let session = params["session_id"]
            .as_str()
            .filter(|sid| !sid.is_empty() && *sid != "global")
            .ok_or_else(Error::invalid)?;
        let seq = decimal(params["seq"].as_str().ok_or_else(Error::invalid)?)?;
        let offset = params.get("offset").map(|v| v.as_u64().ok_or_else(Error::invalid)).transpose()?.unwrap_or(0);
        let raw = self
            .store
            .read_with(|c| {
                let mut q = c.prepare_cached(
                    "SELECT payload_json FROM event WHERE stream_id=?1 AND seq=?2 AND type='tool.state'",
                )?;
                let mut rows = q.query((session, seq))?;
                Ok(rows.next()?.map(|r| r.get::<_, String>(0)).transpose()?)
            })?
            .ok_or_else(Error::not_found)?;
        let mut data: Value = serde_json::from_str(&raw)?;
        let data = data.as_object_mut().ok_or_else(Error::not_found)?;
        let mut fields = serde_json::Map::new();
        for name in ["output", "display", "error"] {
            if let Some(value) = data.remove(name) {
                fields.insert(name.into(), value);
            }
        }
        let text = serde_json::to_string(&fields)?;
        // Byte offsets at UTF-8 boundaries avoid rescanning from the beginning on each page.
        let offset = usize::try_from(offset).map_err(|_| Error::invalid())?;
        if !text.is_char_boundary(offset) {
            return Err(Error::invalid());
        }
        let mut end = text.len().min(offset.saturating_add(32768));
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        Ok(json!({"text": &text[offset..end], "next_offset": (end < text.len()).then_some(end)}))
    }

    /// A read-only timeline page with the same byte budget and projections as baseline replay.
    pub fn history_page(&self, request: HistoryRequest<'_>) -> Result<Value> {
        let HistoryRequest { session, after, before, limit, timeline_v1, recent, child_view } = request;
        let (through, after, cut, earlier) = self
            .store
            .read_with(|c| {
                let snapshot = c.unchecked_transaction()?;
                let Some(through) = harness_store::queries::get_stream_last_seq(&snapshot, session)? else {
                    return Ok(None);
                };
                let cut =
                    part_compaction::gseq_at_seq(&snapshot, session, before.map_or(through, |n| n.saturating_sub(1)))?;
                let window = if recent {
                    part_compaction::recent_window(&snapshot, session, cut, false, RECENT_TURNS)?
                } else {
                    None
                };
                let after = window.map_or(after, |(seq, _)| seq - 1);
                Ok(Some((
                    through,
                    part_compaction::gseq_at_seq(&snapshot, session, after)?,
                    cut,
                    window.map(|(seq, _)| seq),
                )))
            })?
            .ok_or_else(Error::not_found)?;
        let mut sub = Subscription {
            sessions: BTreeSet::from([session.to_owned()]),
            global: false,
            manage: true,
            key: String::new(),
            through: after,
            live_deltas: false,
            timeline_v1,
            baseline_resumable: false,
            child_view,
            baseline_parts: None,
            live_bases: BTreeMap::new(),
            pending: None,
            note_seqs: None,
            metrics: ReplayMetrics::default(),
        };
        let mut page = Pending {
            cut,
            after,
            mode: Mode::Baseline,
            exact_page: true,
            window: None,
            events_done: after >= cut,
            live: VecDeque::new(),
            part: 0,
            empty_baseline: false,
            continued_baseline: false,
        };
        let events = self.page(&mut sub, &mut page, limit.min(HISTORY_PAGE_ROWS))?;
        let next = if page.events_done { None } else { events.last().and_then(|e| e.get("seq")) };
        let mut result = json!({"events": events, "through_seq": through.to_string(), "next_cursor": next});
        if recent {
            result["history_before_seq"] = json!(earlier.map(|seq| seq.to_string()));
        }
        Ok(result)
    }

    fn page(&self, sub: &mut Subscription, pending: &mut Pending, row_limit: usize) -> Result<Vec<Value>> {
        if pending.events_done {
            return Ok(Vec::new());
        }
        let mut streams: Vec<_> = sub.sessions.iter().cloned().collect();
        if sub.global {
            streams.push("global".into());
        }
        if streams.is_empty() {
            pending.events_done = true;
            pending.after = pending.cut;
            return Ok(Vec::new());
        }
        let streams = serde_json::to_string(&streams)?;
        let after = pending.after;
        let h = pending.cut;
        let manage = sub.manage;
        let exact_page = pending.exact_page;
        let window_gseq = pending.window.map_or(0, |(_, gseq)| gseq);
        let timeline_v1 = sub.timeline_v1;
        // Control events before the window already traveled in the first screen.
        let older_history = timeline_v1 && exact_page;
        let compact = sub.baseline_parts.is_some();
        let child_view = sub.child_view;
        let excluded = if child_view { serde_json::to_string(&CHILD_VIEW_EXCLUDED_TYPES)? } else { "[]".to_owned() };
        // Only baselines aggregate. Original incremental envelopes cannot
        // partially overlap a client's cached aggregate at either edge.
        let merge = pending.mode == Mode::Baseline;
        let scan = if merge { (row_limit * PART_SCAN_FACTOR).min(MAX_SCAN_ROWS).max(row_limit) } else { row_limit };
        let (events,last,done,read,decoded,requested,floor)=self.store.read_with(move |c| {
            let snapshot=c.unchecked_transaction()?;
            let floor=part_compaction::floor(&snapshot,h+1)?;
            // 先用 stream 索引限制行和切点，再构造有大小上限的 JSON；SQL LIMIT 也限制排序缓冲 / Index-filter rows/cut before size-limited JSON construction; LIMIT also bounds the sorter.
            let mut q=snapshot.prepare("WITH selected AS MATERIALIZED (
                SELECT gseq FROM event INDEXED BY event_stream_gseq
                WHERE stream_id IN (SELECT value FROM json_each(?1)) AND gseq>?2 AND gseq<=COALESCE((SELECT gseq FROM
                    (SELECT gseq,part_boundaries IS NOT NULL AS packed FROM event WHERE gseq>?3 ORDER BY gseq LIMIT 1)
                     WHERE packed),?3) AND (?4 OR type<>'device.changed') AND type NOT IN (SELECT value FROM json_each(?12))
                     AND CASE WHEN stream_id='global' THEN 1 WHEN type IN (
                         'session.created','session.changed','tier.decision','effort.changed','context.usage',
                         'permission.requested','permission.resolved','context.bridge_handoff_mode',
                         'note.recorded','pin.changed','context.activated','checkpoint.sealed') THEN NOT ?10
                         ELSE gseq>=?7 END
                 ORDER BY gseq LIMIT ?5), projected AS (
                 SELECT e.event_id,e.stream_id,e.seq,e.gseq,e.type,e.event_version,e.at_ms,
                     e.operation_id,e.run_id,e.part_boundaries, CASE
                     WHEN e.type='message.finalized' AND json_type(e.payload_json,'$.content_ref')='object'
                     THEN json_remove(e.payload_json,'$.text')
                     WHEN ?8 AND e.type='context.bridge_action' THEN '{}'
                     WHEN ?11 AND e.type='file.change' AND json_type(e.payload_json,'$.lines_added') IS NOT NULL
                     THEN json_remove(e.payload_json,'$.workspace_id','$.call_id')
                     WHEN ?11 AND e.type IN ('decision.completed','file.change') THEN '{}'
                     WHEN ?11 AND e.type='usage.recorded' THEN CASE WHEN json_type(e.payload_json,'$.cache_ttl_remaining_ms') IN ('integer','real')
                         THEN json_object('cache_ttl_remaining_ms',json_extract(e.payload_json,'$.cache_ttl_remaining_ms')) ELSE '{}' END
                     WHEN ?11 AND e.type='job.changed' THEN CASE WHEN json_type(e.payload_json,'$.background')='true'
                         THEN (SELECT json_group_object(key,json(e.payload_json -> key)) FROM json_each(e.payload_json)
                             WHERE key IN ('job_id','background','kind','state','command_summary','output_summary','call_id','origin_run_id')) ELSE '{}' END
                     WHEN ?13 AND e.type='tool.state' AND COALESCE(json_extract(e.payload_json,'$.name'),'') NOT IN ('report','prefetch')
                         AND (json_type(e.payload_json,'$.output') IS NOT NULL OR json_type(e.payload_json,'$.display') IS NOT NULL
                             OR json_type(e.payload_json,'$.error') IS NOT NULL)
                     THEN json_set(json_remove(e.payload_json,'$.output','$.display','$.error'),'$.replay_content_deferred',json('true'))
                     WHEN (?8 OR ?11) AND e.type='tool.state' AND COALESCE(json_extract(e.payload_json,'$.name'),'') NOT IN ('report','prefetch')
                         AND (COALESCE(length(CAST(json_extract(e.payload_json,'$.output') AS BLOB)),0)
                             +COALESCE(length(CAST(json_extract(e.payload_json,'$.display') AS BLOB)),0)
                             +COALESCE(length(CAST(json_extract(e.payload_json,'$.error') AS BLOB)),0))>?9
                     THEN json_set(CASE WHEN ?11 THEN json_remove(e.payload_json,'$.output','$.display','$.error','$.h_summary')
                                       ELSE json_remove(e.payload_json,'$.output','$.display','$.error') END,'$.replay_content_deferred',json('true'))
                     WHEN ?11 AND e.type='tool.state' THEN json_remove(e.payload_json,'$.h_summary')
                     ELSE e.payload_json END AS data
                 FROM selected JOIN event e ON e.gseq=selected.gseq)
                 SELECT CASE WHEN length(CAST(e.data AS BLOB))+length(CAST(e.event_id AS BLOB))+length(CAST(e.stream_id AS BLOB))+length(CAST(e.type AS BLOB))+COALESCE(length(CAST(e.operation_id AS BLOB)),0)+COALESCE(length(CAST(e.run_id AS BLOB)),0)<=?6
                 THEN json_object('event_id',e.event_id,'stream_id',e.stream_id,'seq',CAST(e.seq AS TEXT),'gseq',CAST(e.gseq AS TEXT),'type',e.type,'event_version',e.event_version,'at_ms',e.at_ms,'operation_id',e.operation_id,'run_id',e.run_id,'data',json(e.data)) END, e.part_boundaries, e.gseq
                 FROM projected e ORDER BY e.gseq")?;
            let mut out: Vec<Value>=Vec::new();let mut bytes=0;let mut last=after;let mut read=0;let mut decoded=0;let mut full=false;
            // 语句要排序，取多少行就先投影多少行。一页常常只用得上 row_limit 行，所以按需分块取：
            // 先取两倍页大小，分块合并吃掉了整块仍没装满才放大，总量仍以 scan 为上限。
            // 一次按 scan 取满时，窗口前的稀疏控制事件会让每一页都把整条流重走一遍。
            // The statement sorts, so it projects every row it selects before returning the first.
            // A page usually needs about row_limit rows, so fetch in chunks: two pages' worth first,
            // growing only when merged parts swallowed a whole chunk, still capped by scan overall.
            // Fetching scan rows at once made every page rewalk the stream for sparse control events.
            let mut cursor=after;let mut fetched=0usize;let mut requested=0u64;let mut step=row_limit.saturating_mul(2).min(scan);let mut exhausted=false;
            'chunks: while fetched<scan {
                let take=step.min(scan-fetched);
                requested+=take as u64;
                let mut rows=q.query((&streams,cursor,h,manage,take as u64,ROW_BYTES as u64,window_gseq,timeline_v1,TOOL_INLINE_BYTES as u64,older_history,compact,&excluded,child_view))?;
                let mut got=0usize;
                'physical: while let Some(r)=rows.next()? {
                    got+=1;fetched+=1;
                    let raw:Option<String>=r.get(0)?;
                    let Some(raw)=raw else {return Ok((None,last,false,read+1,decoded,requested,floor));};
                    if raw.len()>PAGE_BYTES-2048 {return Ok((None,last,false,read+1,decoded,requested,floor));}
                    let meta:Option<Vec<u8>>=r.get(1)?;
                    // 下一块从物理行自己的 gseq 接着取；切片边界始终是本页起点 / The next chunk resumes after this physical row; slicing stays bounded by the page start.
                    let physical:i64=r.get(2)?;
                    let event=serde_json::from_str::<Value>(&raw)?;
                    let bounds=EventBounds {after_gseq:after,through_gseq:Some(h),..Default::default()};
                    let logical=slice_event(event,meta.as_deref(),bounds,exact_page || !merge)?;
                    for event in logical {
                        // History's row/byte budgets are defined over the original rows.
                        if read == scan as u64 { full=true; break 'physical; }
                        let event=event?;
                        let size=if meta.is_some() {serde_json::to_vec(&event)?.len()} else {raw.len()};
                        if bytes+size>PAGE_BYTES-2048 {return Ok((Some(out),last,false,read+1,decoded,requested,floor));}
                        let gseq=event["gseq"].as_str().and_then(|s|s.parse::<u64>().ok()).ok_or_else(|| StoreError::InvalidArgument("invalid stored gseq".into()))?;
                        let added=event["data"]["text"].as_str().map_or(0,str::len);
                        if merge && out.last_mut().is_some_and(|previous|coalesce_part(previous,&event)) {
                            bytes+=added;
                        } else {
                            if out.len()>=row_limit {full=true;break 'physical;}
                            bytes+=size;out.push(event);
                        }
                        read+=1;decoded+=size as u64;last=gseq;
                    }
                    cursor=physical as u64;
                }
                if full {break 'chunks;}
                if got<take {exhausted=true;break 'chunks;}
                step=step.saturating_mul(4);
            }
            // 没取满 scan 就停下，只可能是语句没有更多行 / Stopping short of scan without filling the page means the statement ran dry.
            let done=(!full&&exhausted&&read<(scan as u64)&&out.len()<row_limit)||last==h;
            Ok((Some(out),last,done,read,decoded,requested,floor))
        })?;
        if (pending.mode != Mode::Baseline || pending.continued_baseline) && after < floor.saturating_sub(1) {
            return Err(Error::rpc(-32012, "CURSOR_EXPIRED"));
        }
        sub.metrics.rows_read += read;
        sub.metrics.rows_requested += requested;
        sub.metrics.decoded_bytes += decoded;
        let candidates = events.ok_or_else(budget)?;
        let candidate_count = candidates.len();
        let mut batch_cache = message_projection::ProjectionBatchCache::default();
        batch_cache.preload_aliases(&self.store, &candidates)?;
        let mut events = Vec::new();
        let mut projected_bytes = 2;
        let mut delivered = after;
        for mut event in candidates {
            self.project_event_with(&mut event, &mut sub.note_seqs, Some(&mut batch_cache))?;
            // 大正文和长思考通过有界分块 RPC 按需读取，引用仍保留 / Defer oversized text and reasoning to bounded content chunks, retaining the blob reference.
            bound_message(&mut event)?;
            let size = serde_json::to_vec(&event)?.len() + 1;
            if size > PAGE_BYTES - 1024 {
                return Err(budget());
            }
            // 首条事件必须放行：上面已保证单条不超限，空页会让游标原地不动、回放卡死 / Always admit the first event; an empty page would never advance the cursor.
            if !events.is_empty() && projected_bytes + size > PAGE_BYTES - 1024 {
                break;
            }
            projected_bytes += size;
            delivered = event["gseq"].as_str().ok_or_else(Error::internal)?.parse().map_err(|_| Error::internal())?;
            events.push(event);
        }
        sub.metrics.peak_page_bytes = sub.metrics.peak_page_bytes.max(projected_bytes);
        pending.after = if events.len() == candidate_count { last } else { delivered };
        pending.events_done = done && events.len() == candidate_count;
        if pending.events_done {
            pending.after = h;
        }
        Ok(events)
    }
    fn advance(&self, sub: &mut Subscription) -> Result<Vec<Value>> {
        let Some(mut pending) = sub.pending.take() else {
            return Ok(Vec::new());
        };
        let mut events = self.page(sub, &mut pending, PAGE_ROWS)?;
        if let Some(parts) = sub.baseline_parts.as_mut() {
            parts.compact(&mut events);
        }
        let mut out = Vec::new();
        let mut bytes = 0;
        if pending.mode == Mode::Baseline {
            let mut live = Vec::new();
            let mut size = serde_json::to_vec(&events)?.len() + 1024;
            let checkpointable = sub.baseline_resumable && !events.is_empty();
            if pending.events_done && !checkpointable {
                while let Some(block) = pending.live.front() {
                    let value = serde_json::to_value(&block.block)?;
                    let n = serde_json::to_vec(&value)?.len();
                    if size + n > PAGE_BYTES {
                        break;
                    }
                    size += n;
                    live.push(value);
                    let block = pending.live.pop_front().expect("live front");
                    sub.remember_live(block);
                }
            }
            if !events.is_empty()
                || !live.is_empty()
                || pending.empty_baseline
                || (pending.events_done && pending.live.is_empty())
            {
                let mut chunk = json!({"subscription_key":sub.key,"cut_gseq":pending.cut.to_string(),"chunk_index":pending.part.to_string(),"complete":pending.events_done&&pending.live.is_empty(),"timeline":events,"live_blocks":live});
                if let Some((seq, _)) = pending.window {
                    chunk["history_before_seq"] = json!(seq.to_string());
                }
                if checkpointable {
                    let mut cp = BaselineCheckpoint {
                        cut: pending.cut,
                        after: pending.after,
                        next_part: pending.part + 1,
                        window: pending.window,
                        proof: String::new(),
                    };
                    cp.proof = self.sign_baseline(&sub.key, &cp).to_hex().to_string();
                    // Echo an opaque string: JS Numbers cannot represent all sequence numbers.
                    chunk["baseline_checkpoint"] = json!(serde_json::to_string(&cp)?);
                }
                let frame = notify("subscription.snapshot", chunk);
                bytes += frame.to_string().len();
                out.push(frame);
                pending.part += 1;
                pending.empty_baseline = false;
            }
        } else {
            for e in events {
                let message = notify("event", e);
                bytes += message.to_string().len();
                out.push(message);
            }
            if pending.events_done {
                while let Some(block) = pending.live.front() {
                    let delta = if sub.live_deltas && pending.mode == Mode::Tail {
                        sub.live_bases.get(&block.message_id).and_then(|base| block.delta(base))
                    } else {
                        None
                    };
                    let message = if let Some(delta) = delta {
                        notify("stream.delta", serde_json::to_value(delta)?)
                    } else {
                        notify("stream.snapshot", serde_json::to_value(&block.block)?)
                    };
                    let n = message.to_string().len();
                    if bytes + n > BATCH_BYTES - 1024 {
                        break;
                    }
                    bytes += n;
                    out.push(message);
                    let block = pending.live.pop_front().expect("live front");
                    sub.remember_live(block);
                }
            }
        }
        if pending.events_done && pending.live.is_empty() {
            {
                let state = self.state.lock().expect("dispatcher");
                sub.live_bases.retain(|id, _| state.live.contains_key(id));
            }
            if pending.mode != Mode::Tail {
                let m = notify(
                    "subscription.synced",
                    json!({"subscription_key":sub.key,"gseq":pending.cut.to_string(),"log_epoch":self.log_epoch}),
                );
                bytes += m.to_string().len();
                out.push(m);
            } else if pending.cut != sub.through {
                let m = notify(
                    "subscription.watermark",
                    json!({"subscription_key":sub.key,"gseq":pending.cut.to_string(),"log_epoch":self.log_epoch}),
                );
                bytes += m.to_string().len();
                out.push(m);
            }
            sub.through = pending.cut;
            sub.baseline_parts = None;
            sub.note_seqs = None;
        } else {
            sub.pending = Some(pending);
        }
        let batch_bytes = bytes;
        if batch_bytes > BATCH_BYTES {
            return Err(budget());
        }
        sub.metrics.peak_batch_bytes = sub.metrics.peak_batch_bytes.max(batch_bytes);
        Ok(out)
    }
    pub fn poll(&self, sub: &mut Subscription) -> Result<Vec<Value>> {
        if sub.pending.is_none() {
            let (h, floor) = self.cut(false)?;
            if sub.through < floor.saturating_sub(1) {
                return Err(Error::rpc(-32012, "CURSOR_EXPIRED"));
            }
            if h < sub.through {
                return Err(Error::rpc(-32011, "RESET_REQUIRED"));
            }
            let live = {
                let state = self.state.lock().expect("dispatcher");
                Self::freeze_live(&state, sub, true)?
            };
            sub.pending = Some(Pending {
                cut: h,
                after: sub.through,
                mode: Mode::Tail,
                exact_page: false,
                window: None,
                events_done: h == sub.through,
                live,
                part: 0,
                empty_baseline: false,
                continued_baseline: false,
            });
        }
        self.advance(sub)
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
