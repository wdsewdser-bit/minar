use std::fs;
use std::panic::Location;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use harness_types::{
    BlobRef, CallId, ChangeId, CheckpointId, CommandId, DeviceId, DeviceScope, EventId, JobId, MessageId, OperationId,
    RevertMode, RunId, SessionId, StreamId, Tier, WorkspaceId,
};
use rusqlite::{config::DbConfig, params, Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::blobs::{
    available_disk_bytes, cleanup_stale_tmp_files, commit_staged_blob_in_tx, get_blob_meta_with_conn,
    get_blob_with_conn, issue_evidence_handle_in_tx, link_event_blob_in_tx, link_event_blobs_in_tx,
    put_blob_with_ref_in_tx_with_budget, read_evidence_slice_by_handle_in_tx, read_evidence_slice_in_tx,
    stage_blob_outside_tx, stage_blob_with_ref_outside_tx, verify_evidence_file, BlobRecord, DiskSpaceBudget,
    EvidenceHandleMeta, EvidenceSlice, EvidenceSliceRequest, HandleEvidenceSlice,
};
use crate::cached_sql::{CachedSql, STATEMENT_CACHE};
use crate::migrate::apply_migrations;
use crate::queries::{get_stream_last_seq, list_events, query_revert_plan, EventRecord, RevertPlanQueryResult};
use crate::StoreError;

pub const DEFAULT_QUEUE_CAPACITY: usize = 256;
// 逐请求鉴权、握手、回放分页和业务读都从这里取连接；扩大到 8 避免并发读排队。
// Auth checks, handshakes, replay pages and RPC reads all borrow from this pool; 8 keeps concurrent reads flowing.
pub const READ_POOL_SIZE: usize = 8;
pub const WARN_FREE_BYTES_DEFAULT: u64 = 2 * 1024 * 1024 * 1024;
pub const FAIL_CLOSED_FREE_BYTES_DEFAULT: u64 = 1024 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct StoreConfig {
    pub root_dir: PathBuf,
    pub queue_capacity: usize,
    pub warn_free_bytes: u64,
    pub fail_closed_free_bytes: u64,
    pub simulated_free_bytes: Option<u64>,
}

impl StoreConfig {
    pub fn new(root_dir: impl Into<PathBuf>) -> Self {
        Self {
            root_dir: root_dir.into(),
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
            warn_free_bytes: WARN_FREE_BYTES_DEFAULT,
            fail_closed_free_bytes: FAIL_CLOSED_FREE_BYTES_DEFAULT,
            simulated_free_bytes: None,
        }
    }

    pub(crate) fn disk_budget(&self) -> DiskSpaceBudget {
        DiskSpaceBudget {
            fail_closed_free_bytes: self.fail_closed_free_bytes,
            simulated_free_bytes: self.simulated_free_bytes,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskSpaceStatus {
    pub available_bytes: u64,
    pub warning_below_threshold: bool,
    pub fail_closed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdempotentCommand {
    pub device_id: DeviceId,
    pub command_id: CommandId,
    pub method: String,
    pub params_hash: String,
    pub expected_seq: Option<u64>,
    pub created_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandOutcome<T> {
    pub replayed: bool,
    pub accepted_gseq: u64,
    pub result: T,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateSessionRequest {
    pub session_id: SessionId,
    pub workspace_id: WorkspaceId,
    pub title: String,
    pub baseline_tier: Tier,
    pub backend_id: String,
    pub model_id: String,
    pub features_json: Value,
    pub policy_json: Value,
    pub settings_json: Value,
    pub created_at_ms: i64,
    pub event_id: EventId,
    pub command: Option<IdempotentCommand>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateSessionResult {
    pub session_id: SessionId,
    pub seq: u64,
    pub gseq: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AppendEventRequest {
    pub event_id: EventId,
    pub stream_id: StreamId,
    pub event_type: String,
    pub event_version: u32,
    pub at_ms: i64,
    pub operation_id: Option<OperationId>,
    pub run_id: Option<RunId>,
    pub payload_json: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppendEventResult {
    pub event_id: EventId,
    pub stream_id: StreamId,
    pub seq: u64,
    pub gseq: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecordMessageRequest {
    pub message_id: MessageId,
    pub session_id: SessionId,
    pub run_id: Option<RunId>,
    pub role: String,
    pub body_bytes: Vec<u8>,
    pub media_type: String,
    pub skeletal_summary: String,
    /// Not stored: it only fed the message search table, which is no longer written.
    pub rationale_text: String,
    pub is_pinned: bool,
    pub complete: bool,
    pub at_ms: i64,
    pub event_id: EventId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordMessageResult {
    pub message_id: MessageId,
    pub seq: u64,
    pub gseq: u64,
    pub body_ref: BlobRef,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CreateCheckpointRequest {
    pub checkpoint_id: CheckpointId,
    pub session_id: SessionId,
    pub through_seq: u64,
    pub through_gseq: u64,
    pub epoch_no: i64,
    pub basis_checkpoint_id: Option<CheckpointId>,
    pub context_spec_json: Value,
    pub context_hash: String,
    pub file_change_cut: u64,
    pub is_tx_start: bool,
    pub has_applied_writes: bool,
    pub created_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecordFileChangeRequest {
    pub change_id: ChangeId,
    pub workspace_id: WorkspaceId,
    pub session_id: SessionId,
    pub call_id: Option<CallId>,
    pub source_checkpoint_id: Option<CheckpointId>,
    pub path_display: String,
    pub path_key: String,
    pub operation: String,
    pub before_bytes: Option<Vec<u8>>,
    pub after_bytes: Option<Vec<u8>>,
    pub unified_diff: String,
    pub phase: String,
    pub event_id: EventId,
    pub at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletePreparedFileChangeRequest {
    pub change_id: ChangeId,
    pub session_id: SessionId,
    pub after_bytes: Option<Vec<u8>>,
    pub unified_diff: String,
    pub event_id: EventId,
    pub at_ms: i64,
}

type WriteTxOp = Box<dyn FnOnce(&Transaction<'_>, &StoreConfig, &mut Vec<PathBuf>) -> Result<(), StoreError> + Send>;

// Stream callbacks contain only SQL and an acknowledgement. They must not
// re-enter the store. Retrying individually isolates a malformed part from
// unrelated sessions when the shared transaction rolls back.
struct StreamWrite {
    op: Box<dyn Fn(&Transaction<'_>) -> Result<(), StoreError> + Send>,
    done: Option<Box<dyn FnOnce(Result<(), StoreError>) + Send>>,
    pending: Arc<AtomicU64>,
    queued: Instant,
}

impl StreamWrite {
    fn finish(&mut self, result: Result<(), StoreError>) {
        if let Some(done) = self.done.take() {
            done(result);
        }
    }
}

impl Drop for StreamWrite {
    fn drop(&mut self) {
        self.finish(Err(StoreError::ChannelClosed));
        self.pending.fetch_sub(1, Ordering::Release);
    }
}

enum StoreCommand {
    Stream(StreamWrite),
    Barrier(SyncSender<()>),
    WriteTx { op: WriteTxOp, ack: SyncSender<Result<(), StoreError>> },
    Flush { ack: SyncSender<Result<(), StoreError>> },
    Shutdown { ack: SyncSender<Result<(), StoreError>> },
}

struct CreatedBlobsGuard(Vec<PathBuf>);

impl CreatedBlobsGuard {
    fn disarm(&mut self) {
        self.0.clear();
    }
}

impl Drop for CreatedBlobsGuard {
    fn drop(&mut self) {
        for path in self.0.drain(..) {
            let _ = fs::remove_file(path);
        }
    }
}

fn run_write_tx(conn: &mut Connection, config: &StoreConfig, op: WriteTxOp) -> Result<(), StoreError> {
    let mut guard = CreatedBlobsGuard(Vec::new());
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    op(&tx, config, &mut guard.0)?;
    tx.commit()?;
    guard.disarm();
    Ok(())
}

/// When the write-ahead log is copied back into the database file.
#[derive(Clone, Copy)]
struct WalLimits {
    /// Commits between two looks at the size of the log.
    check_every: u64,
    /// From this size on, a quiet period copies the log back and cuts the file.
    truncate_bytes: u64,
    /// From this size on, the log is copied back while commits keep coming: constant streaming has no quiet period.
    busy_bytes: u64,
}

const WAL_LIMITS: WalLimits =
    WalLimits { check_every: 256, truncate_bytes: 2 * 1024 * 1024, busy_bytes: 64 * 1024 * 1024 };
/// Last resort when the background copy never catches up: from this many pages on (128 MiB with SQLite's default
/// page size) the writer copies the rest back itself, so the next commit starts again at the head of the file.
const WRITER_CHECKPOINT_PAGES: u32 = 32 * 1024;
const CHECKPOINT_IDLE: Duration = Duration::from_millis(250);
const CHECKPOINT_BACKOFF_INITIAL: Duration = Duration::from_millis(500);
const CHECKPOINT_BACKOFF_MAX: Duration = Duration::from_secs(30);

fn next_checkpoint_backoff(current: Option<Duration>) -> Duration {
    match current {
        None => CHECKPOINT_BACKOFF_INITIAL,
        Some(prev) => prev.saturating_mul(2).min(CHECKPOINT_BACKOFF_MAX),
    }
}

fn checkpoint_wait_duration(now: Instant, next_retry_at: Option<Instant>) -> Duration {
    match next_retry_at {
        Some(deadline) => deadline.saturating_duration_since(now).max(CHECKPOINT_IDLE),
        None => CHECKPOINT_IDLE,
    }
}

fn checkpoint_truncate(conn: &Connection) -> Result<(), StoreError> {
    let (busy, _, _): (i64, i64, i64) =
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    if busy != 0 {
        return Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            Some("wal_checkpoint(TRUNCATE) blocked by active reader".to_owned()),
        )));
    }
    Ok(())
}

/// Copy the log back without taking the write lock. Commits may arrive meanwhile, so a few passes chase the end.
fn copy_back(conn: &Connection) -> Result<(), StoreError> {
    let mut seen = None;
    for _ in 0..3 {
        let frames: i64 = conn.query_row("PRAGMA wal_checkpoint(PASSIVE);", [], |r| r.get(1))?;
        // Nothing was written since the last pass.
        if seen.replace(frames) == Some(frames) {
            break;
        }
    }
    Ok(())
}

/// TRUNCATE keeps the write lock from start to finish, so on its own it makes every write wait for the
/// whole copy and its fsync: seconds on a busy disk. After `copy_back` it only has to cut the file.
fn checkpoint_in_background(conn: &Connection) -> Result<(), StoreError> {
    copy_back(conn)?;
    checkpoint_truncate(conn)
}

/// Wait for a quiet period before using the separate connection for best-effort truncation. A log that grows
/// large before one comes is copied back in between, so that the writer can start again at the head of the file.
fn run_periodic_checkpoint(
    conn: Connection,
    wal_path: &Path,
    activity: Receiver<()>,
    committed: &AtomicU64,
    limits: WalLimits,
) {
    let wal_len = || fs::metadata(wal_path).map(|m| m.len()).unwrap_or(0);
    let mut last_checked = 0;
    let mut last_busy_check = 0;
    let mut backoff: Option<Duration> = None;
    let mut next_retry_at: Option<Instant> = None;
    while activity.recv().is_ok() {
        loop {
            let wait_for = checkpoint_wait_duration(Instant::now(), next_retry_at);
            match activity.recv_timeout(wait_for) {
                Ok(()) => {
                    let count = committed.load(Ordering::Relaxed);
                    if count.wrapping_sub(last_busy_check) >= limits.check_every {
                        last_busy_check = count;
                        // Best effort: a reader may pin old pages, and the next round tries again.
                        if wal_len() >= limits.busy_bytes {
                            let _ = copy_back(&conn);
                        }
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => {}
            }
            if let Some(deadline) = next_retry_at {
                if Instant::now() < deadline {
                    continue;
                }
            }
            let count = committed.load(Ordering::Relaxed);
            if count.wrapping_sub(last_checked) < limits.check_every {
                break;
            }
            if wal_len() >= limits.truncate_bytes {
                // A reader can pin the WAL across the threshold. Retry after
                // an exponentially backed-off quiet interval, even if no further
                // commits arrive, so repeated busy/failed checkpoints do not spin.
                // Touch the schema here, not during startup while other clients can be writing.
                let result = conn
                    .query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))
                    .map_err(StoreError::from)
                    .and_then(|_| checkpoint_in_background(&conn));
                match result {
                    Ok(()) => {
                        backoff = None;
                        next_retry_at = None;
                    }
                    Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(err, _)))
                        if err.code == rusqlite::ErrorCode::DatabaseBusy
                            || err.code == rusqlite::ErrorCode::DatabaseLocked =>
                    {
                        let delay = next_checkpoint_backoff(backoff);
                        backoff = Some(delay);
                        next_retry_at = Some(Instant::now() + delay);
                        continue;
                    }
                    Err(_) => {
                        let delay = next_checkpoint_backoff(backoff);
                        backoff = Some(delay);
                        next_retry_at = Some(Instant::now() + delay);
                        last_checked = count;
                        break;
                    }
                }
            } else {
                backoff = None;
                next_retry_at = None;
            }
            last_checked = count;
            break;
        }
    }
}

/// 读连接等了这么久才拿到就记一行 / Log a read that waited this long for a connection.
const SLOW_READ_WAIT: Duration = Duration::from_millis(100);
/// 读连接被占用这么久就记一行 / Log a read that held its connection this long.
const SLOW_READ_HOLD: Duration = Duration::from_millis(250);
/// 写入从排队到回执超过这么久就记一行 / Log a write whose queue-to-ack time exceeds this.
const SLOW_WRITE_TOTAL: Duration = Duration::from_millis(500);

/// 慢读的日志行：只有调用位置和时长，不含 SQL 与参数。等待久说明池被占满，持有久说明这次读本身慢。
/// Log line for a slow read: call site and durations only, never SQL or parameters. A long wait
/// means the pool was exhausted; a long hold means this read itself is slow.
fn slow_read_line(wait: Duration, hold: Duration, pool_size: usize, at: &Location<'_>) -> Option<String> {
    (wait >= SLOW_READ_WAIT || hold >= SLOW_READ_HOLD).then(|| {
        format!(
            "Store read slow: wait_ms={} hold_ms={} pool={} at={}:{}",
            wait.as_millis(),
            hold.as_millis(),
            pool_size,
            at.file(),
            at.line()
        )
    })
}

#[cfg(test)]
static SLOW_LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn report_slow(line: String) {
    #[cfg(test)]
    SLOW_LINES.lock().unwrap_or_else(|e| e.into_inner()).push(line.clone());
    eprintln!("{line}");
}

fn slow_write_line(total: Duration, at: &Location<'_>) -> Option<String> {
    (total >= SLOW_WRITE_TOTAL)
        .then(|| format!("Store write slow: total_ms={} at={}:{}", total.as_millis(), at.file(), at.line()))
}

struct ReadPoolState {
    conns: Vec<Connection>,
    in_use: usize,
    closed: bool,
}

struct ReadPool {
    state: Mutex<ReadPoolState>,
    cv: Condvar,
    size: usize,
    quiet: bool,
}

struct PooledConnGuard<'a> {
    pool: &'a ReadPool,
    conn: Option<Connection>,
}

impl Drop for PooledConnGuard<'_> {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            let mut guard = self.pool.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.in_use = guard.in_use.saturating_sub(1);
            if guard.closed {
                drop(conn);
                self.pool.cv.notify_all();
            } else {
                guard.conns.push(conn);
                self.pool.cv.notify_one();
            }
        }
    }
}

impl ReadPool {
    fn open(db_path: &Path, size: usize) -> Result<Self, StoreError> {
        Self::open_with_flags(db_path, size, false)
    }

    fn open_with_flags(db_path: &Path, size: usize, immutable: bool) -> Result<Self, StoreError> {
        let mut conns = Vec::with_capacity(size);
        let mut flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        if immutable {
            flags |= OpenFlags::SQLITE_OPEN_URI;
        }
        for _ in 0..size {
            let conn = Connection::open_with_flags(db_path, flags)?;
            conn.execute_batch(
                "PRAGMA foreign_keys = ON;
                 PRAGMA busy_timeout = 5000;
                 PRAGMA query_only = ON;
                 PRAGMA cache_size = -64000;
                 PRAGMA temp_store = MEMORY;
                 PRAGMA mmap_size = 268435456;",
            )?;
            conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE);
            conns.push(conn);
        }
        Ok(Self {
            state: Mutex::new(ReadPoolState { conns, in_use: 0, closed: false }),
            cv: Condvar::new(),
            size,
            quiet: immutable,
        })
    }

    fn close(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.closed = true;
        guard.conns.clear();
        self.cv.notify_all();
        while guard.in_use > 0 {
            guard = self.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn with_conn<F, T>(&self, at: &'static Location<'static>, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&Connection) -> Result<T, StoreError>,
    {
        let asked = Instant::now();
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while !guard.closed && guard.conns.is_empty() {
            guard = self.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        if guard.closed {
            return Err(StoreError::ChannelClosed);
        }
        let conn = guard.conns.pop().expect("non-empty read pool");
        guard.in_use += 1;
        drop(guard);

        let conn_guard = PooledConnGuard { pool: self, conn: Some(conn) };
        let acquired = Instant::now();
        let out = f(conn_guard.conn.as_ref().expect("guard holds conn"));
        drop(conn_guard);
        if !self.quiet {
            if let Some(line) = slow_read_line(acquired - asked, acquired.elapsed(), self.size, at) {
                report_slow(line);
            }
        }
        out
    }
}

fn open_writer(path: &Path, create: bool, checkpoint_pages: u32) -> Result<Connection, StoreError> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | if create { OpenFlags::SQLITE_OPEN_CREATE } else { OpenFlags::empty() },
    )?;
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA synchronous = NORMAL;
         PRAGMA cache_size = -64000;
         PRAGMA temp_store = MEMORY;
         PRAGMA mmap_size = 268435456;
         PRAGMA busy_timeout = 5000;",
    )?;
    conn.pragma_update(None, "wal_autocheckpoint", checkpoint_pages)?;
    conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE);
    // The only triggers in the schema copy each message into message_search, which nothing reads.
    // They find the row by a column FTS5 does not index, so every message write scanned the text of
    // the whole history. Temporary triggers, such as the event envelope check, still fire.
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false)?;
    Ok(conn)
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic payload".to_owned())
}

const STREAM_WINDOW: Duration = Duration::from_millis(16);
const STREAM_BATCH: usize = 32;

fn commit_parts(conn: &mut Connection, parts: &[StreamWrite]) -> Result<(), StoreError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for part in parts {
        (part.op)(&tx)?;
    }
    tx.commit()?;
    Ok(())
}

// The supervisor owns the receiver. Unwinding drops the failed command's ack,
// transaction and connection, but never the queue or the checkpoint worker.
fn writer_loop(
    mut conn: Connection,
    rx: &mut Receiver<StoreCommand>,
    deferred: &mut Option<StoreCommand>,
    config: &StoreConfig,
    committed: &AtomicU64,
    wake: &SyncSender<()>,
) -> (Connection, Option<SyncSender<Result<(), StoreError>>>) {
    let on_commit = || {
        committed.fetch_add(1, Ordering::Release);
        let _ = wake.try_send(());
    };
    while let Some(cmd) = deferred.take().or_else(|| rx.recv().ok()) {
        match cmd {
            StoreCommand::Stream(first) => {
                let deadline = first.queued + STREAM_WINDOW;
                let mut parts = vec![first];
                while parts.len() < STREAM_BATCH {
                    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                        Ok(StoreCommand::Stream(part)) => parts.push(part),
                        Ok(other) => {
                            // Do not cross a tool, terminal, flush or shutdown. Keep the
                            // lookahead in the supervisor even if this batch panics.
                            *deferred = Some(other);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                match commit_parts(&mut conn, &parts) {
                    Ok(()) => {
                        on_commit();
                        for part in &mut parts {
                            part.finish(Ok(()));
                        }
                    }
                    Err(error) if parts.len() == 1 => parts[0].finish(Err(error)),
                    Err(_) => {
                        for part in &mut parts {
                            let result = commit_parts(&mut conn, std::slice::from_ref(part));
                            if result.is_ok() {
                                on_commit();
                            }
                            part.finish(result);
                        }
                    }
                }
            }
            StoreCommand::Barrier(ack) => {
                let _ = ack.send(());
            }
            StoreCommand::WriteTx { op, ack } => {
                let result = run_write_tx(&mut conn, config, op);
                if result.is_ok() {
                    on_commit();
                }
                let _ = ack.send(result);
            }
            StoreCommand::Flush { ack } => {
                let result = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                let _ = ack.send(result.map_err(StoreError::from));
            }
            // shutdown takes the sole sender out of its mutex before sending;
            // all admitted commands are already ahead of this one in the FIFO.
            StoreCommand::Shutdown { ack } => return (conn, Some(ack)),
        }
    }
    (conn, None)
}

const REOPEN_DELAY_INITIAL: Duration = Duration::from_millis(100);
const REOPEN_DELAY_MAX: Duration = Duration::from_secs(5);

/// Reopen the database after the writer panicked, however long that takes. Meanwhile queued writes fail at once, so
/// nobody waits for a disk that may not come back. Returns the shutdown request (or none) that ended the wait.
fn reopen_writer(
    rx: &Receiver<StoreCommand>,
    deferred: &mut Option<StoreCommand>,
    mut open: impl FnMut() -> Result<Connection, StoreError>,
) -> Result<Connection, Option<SyncSender<Result<(), StoreError>>>> {
    let mut delay = REOPEN_DELAY_INITIAL;
    loop {
        match open() {
            Ok(conn) => return Ok(conn),
            Err(error) => {
                eprintln!("store writer cannot reopen the database, next try in {} ms: {error}", delay.as_millis())
            }
        }
        let retry_at = Instant::now() + delay;
        while let Some(left) = retry_at.checked_duration_since(Instant::now()).filter(|left| !left.is_zero()) {
            match deferred.take().map_or_else(|| rx.recv_timeout(left), Ok) {
                Ok(StoreCommand::Shutdown { ack }) => return Err(Some(ack)),
                Ok(rejected) => drop(rejected),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return Err(None),
            }
        }
        delay = (delay * 2).min(REOPEN_DELAY_MAX);
    }
}

struct StoreInner {
    committed: Arc<AtomicU64>,
    pending_parts: Arc<AtomicU64>,
    writes_enabled: Arc<AtomicBool>,
    config: StoreConfig,
    tx: Mutex<Option<SyncSender<StoreCommand>>>,
    writer_handle: Mutex<Option<JoinHandle<Result<(), StoreError>>>>,
    shutdown_lock: Mutex<()>,
    read_pool: ReadPool,
    offline_missing_blobs: AtomicU64,
}

impl Drop for StoreInner {
    fn drop(&mut self) {
        // Close read-only pool connections before the writer closes so SQLite can
        // checkpoint and unlink WAL/SHM sidecars when the last writer exits.
        self.read_pool.close();
        let sender = self.tx.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(tx) = sender {
            let (ack_tx, ack_rx) = sync_channel(1);
            if tx.send(StoreCommand::Shutdown { ack: ack_tx }).is_ok() {
                let _ = ack_rx.recv();
            }
        }
        if let Some(handle) = self.writer_handle.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
    }
}

#[derive(Clone)]
pub struct Store {
    inner: Arc<StoreInner>,
}

impl Store {
    /// Explicit maintenance only. VACUUM holds the SQLite write lock and may
    /// need twice the size of the database in free space. Never create a DB.
    pub fn vacuum_database(root: &Path) -> Result<(), StoreError> {
        let conn = open_writer(&root.join("database.sqlite"), false, WRITER_CHECKPOINT_PAGES)?;
        conn.execute_batch("VACUUM;")?;
        Ok(())
    }

    pub fn open(config: StoreConfig) -> Result<Self, StoreError> {
        Self::open_mode(config, false)
    }

    /// The previous writer has exited. Do not migrate, create directories,
    /// delete temp files, or clean old messages while the new brain waits for GO.
    pub fn open_hot(config: StoreConfig) -> Result<Self, StoreError> {
        crate::migrate::check_hot_schema(&config.root_dir.join("database.sqlite"))?;
        Self::open_mode(config, true)
    }

    fn open_mode(config: StoreConfig, hot: bool) -> Result<Self, StoreError> {
        if config.queue_capacity == 0 {
            return Err(StoreError::InvalidArgument("queue_capacity must be > 0".to_owned()));
        }

        if !hot {
            fs::create_dir_all(&config.root_dir)?;
            let blobs_dir = config.root_dir.join("blobs");
            fs::create_dir_all(&blobs_dir)?;
            fs::create_dir_all(config.root_dir.join("exports"))?;
            cleanup_stale_tmp_files(&blobs_dir);
        }

        let db_path = config.root_dir.join("database.sqlite");
        let wal_path = config.root_dir.join("database.sqlite-wal");
        let mut write_conn = open_writer(&db_path, !hot, WRITER_CHECKPOINT_PAGES)?;
        if !hot {
            write_conn.execute_batch("PRAGMA journal_mode = WAL;")?;
            apply_migrations(&mut write_conn)?;
            crate::message_cleanup::cleanup_duplicate_user_messages(&mut write_conn, &config.root_dir)?;
        }

        crate::event_contract::install(&write_conn)?;
        let read_pool = ReadPool::open(&db_path, READ_POOL_SIZE)?;
        let (tx, mut rx) = sync_channel::<StoreCommand>(config.queue_capacity);
        let config_for_thread = config.clone();
        let (checkpoint_tx, checkpoint_rx) = sync_channel(1);
        let committed = Arc::new(AtomicU64::new(0));
        let checkpoint_committed = committed.clone();
        let generation = committed.clone();
        let checkpoint_handle =
            thread::Builder::new().name("harness-store-checkpoint".to_owned()).spawn(move || {
                // Do not create a database here, or wait for locks held by a writer or reader.
                let Ok(conn) = Connection::open_with_flags(
                    &db_path,
                    OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                ) else {
                    return;
                };
                let _ = conn.execute_batch("PRAGMA synchronous = NORMAL;");
                if conn.busy_timeout(Duration::ZERO).is_ok() {
                    run_periodic_checkpoint(conn, &wal_path, checkpoint_rx, &checkpoint_committed, WAL_LIMITS);
                }
            })?;

        let writes_enabled = Arc::new(AtomicBool::new(!hot));
        let write_permission = writes_enabled.clone();
        let handle = thread::Builder::new().name("harness-store-supervisor".to_owned()).spawn(
            move || -> Result<(), StoreError> {
                let mut conn = write_conn;
                let mut deferred = None;
                let (conn, shutdown) = loop {
                    let outcome = thread::scope(|scope| {
                        thread::Builder::new()
                            .name("harness-store-writer".to_owned())
                            .spawn_scoped(scope, || {
                                writer_loop(
                                    conn,
                                    &mut rx,
                                    &mut deferred,
                                    &config_for_thread,
                                    &committed,
                                    &checkpoint_tx,
                                )
                            })
                            .map(|worker| worker.join())
                    })?;
                    match outcome {
                        Ok((conn, ack)) => break (Some(conn), ack),
                        Err(payload) => {
                            let message = panic_message(payload);
                            eprintln!("store writer panicked; restarting: {message}");
                            let db = config_for_thread.root_dir.join("database.sqlite");
                            let reopened = reopen_writer(&rx, &mut deferred, || {
                                let conn = open_writer(&db, false, WRITER_CHECKPOINT_PAGES)?;
                                crate::event_contract::install(&conn)?;
                                Ok(conn)
                            });
                            conn = match reopened {
                                Ok(conn) => conn,
                                Err(ack) => break (None, ack),
                            };
                        }
                    }
                };
                drop(checkpoint_tx);
                let _ = checkpoint_handle.join();
                if let Some(ack) = shutdown {
                    let result = match &conn {
                        Some(conn) if write_permission.load(Ordering::Acquire) => checkpoint_truncate(conn),
                        Some(_) => Ok(()),
                        None => Err(StoreError::ChannelClosed),
                    };
                    let _ = ack.send(result);
                }
                Ok(())
            },
        )?;

        Ok(Self {
            inner: Arc::new(StoreInner {
                committed: generation,
                pending_parts: Arc::default(),
                writes_enabled,
                config,
                tx: Mutex::new(Some(tx)),
                writer_handle: Mutex::new(Some(handle)),
                shutdown_lock: Mutex::new(()),
                read_pool,
                offline_missing_blobs: AtomicU64::new(0),
            }),
        })
    }

    /// Offline replay only: an immutable, checkpointed database copy, with its optional
    /// blob directory beside it. Never start a writer, migrate, or create WAL sidecars.
    pub fn open_offline_snapshot(db: &Path) -> Result<Self, StoreError> {
        let db = if db.is_absolute() { db.to_owned() } else { std::env::current_dir()?.join(db) };
        let invalid = || StoreError::InvalidArgument("offline replay requires a checkpointed DB copy".into());
        if !db.is_file() {
            return Err(invalid());
        }
        let mut wal = db.as_os_str().to_owned();
        wal.push("-wal");
        match fs::metadata(PathBuf::from(wal)) {
            Ok(m) if m.len() != 0 => return Err(invalid()),
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        let path = db.to_str().ok_or_else(invalid)?;
        #[cfg(windows)]
        let path = path.replace('\\', "/");
        #[cfg(windows)]
        let path = path.strip_prefix("//?/").unwrap_or(&path);
        let mut uri = String::from("file:");
        #[cfg(windows)]
        if path.as_bytes().get(1) == Some(&b':') {
            uri.push_str("///");
        }
        for byte in path.as_bytes() {
            if byte.is_ascii_alphanumeric() || b"/:-._~".contains(byte) {
                uri.push(char::from(*byte));
            } else {
                use std::fmt::Write;
                let _ = write!(uri, "%{byte:02X}");
            }
        }
        uri.push_str("?immutable=1");
        let root = db.parent().ok_or_else(invalid)?.to_path_buf();
        Ok(Self {
            inner: Arc::new(StoreInner {
                committed: Arc::default(),
                pending_parts: Arc::default(),
                writes_enabled: Arc::new(AtomicBool::new(false)),
                config: StoreConfig::new(root),
                tx: Mutex::new(None),
                writer_handle: Mutex::new(None),
                shutdown_lock: Mutex::new(()),
                read_pool: ReadPool::open_with_flags(Path::new(&uri), 1, true)?,
                offline_missing_blobs: AtomicU64::new(0),
            }),
        })
    }

    pub fn root_dir(&self) -> &Path {
        &self.inner.config.root_dir
    }

    /// Called only on the keeper's irreversible GO (after port/MCP readiness).
    pub fn activate_hot_writer(&self) {
        self.inner.writes_enabled.store(true, Ordering::Release);
    }

    pub fn read_pool_size(&self) -> usize {
        READ_POOL_SIZE
    }

    pub(crate) fn ensure_writable(&self) -> Result<(), StoreError> {
        if !self.inner.writes_enabled.load(Ordering::Acquire) {
            return Err(StoreError::ChannelClosed);
        }
        let guard = self.inner.tx.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            return Err(StoreError::ChannelClosed);
        }
        Ok(())
    }

    pub(crate) fn disk_budget(&self) -> DiskSpaceBudget {
        self.inner.config.disk_budget()
    }

    pub fn disk_space_status(&self) -> Result<DiskSpaceStatus, StoreError> {
        let available_bytes = match self.inner.config.simulated_free_bytes {
            Some(v) => v,
            None => available_disk_bytes(&self.inner.config.root_dir)?,
        };
        Ok(DiskSpaceStatus {
            available_bytes,
            warning_below_threshold: available_bytes < self.inner.config.warn_free_bytes,
            fail_closed: available_bytes < self.inner.config.fail_closed_free_bytes,
        })
    }

    #[track_caller]
    pub fn read_with<F, T>(&self, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&Connection) -> Result<T, StoreError>,
    {
        self.inner.read_pool.with_conn(Location::caller(), f)
    }

    #[track_caller]
    pub fn write_with<F, T>(&self, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&Transaction<'_>, &Path) -> Result<T, StoreError> + Send + 'static,
        T: Send + 'static,
    {
        self.write_with_config(move |tx, cfg, _created| f(tx, &cfg.root_dir))
    }

    #[track_caller]
    pub(crate) fn write_with_config<F, T>(&self, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&Transaction<'_>, &StoreConfig, &mut Vec<PathBuf>) -> Result<T, StoreError> + Send + 'static,
        T: Send + 'static,
    {
        if !self.inner.writes_enabled.load(Ordering::Acquire) {
            return Err(StoreError::ChannelClosed);
        }
        let at = Location::caller();
        let asked = Instant::now();
        let slot: Arc<Mutex<Option<T>>> = Arc::new(Mutex::new(None));
        let slot_writer = Arc::clone(&slot);
        let (ack_tx, ack_rx) = sync_channel(1);

        let sender =
            self.inner.tx.lock().unwrap_or_else(|e| e.into_inner()).clone().ok_or(StoreError::ChannelClosed)?;
        sender
            .send(StoreCommand::WriteTx {
                op: Box::new(move |tx, cfg, created| {
                    let val = f(tx, cfg, created)?;
                    *slot_writer.lock().expect("slot mutex poisoned") = Some(val);
                    Ok(())
                }),
                ack: ack_tx,
            })
            .map_err(|_| StoreError::ChannelClosed)?;

        let acked = ack_rx.recv().map_err(|_| StoreError::ChannelClosed);
        if let Some(line) = slow_write_line(asked.elapsed(), at) {
            report_slow(line);
        }
        acked??;
        let out = slot.lock().expect("slot mutex poisoned").take().ok_or(StoreError::ChannelClosed)?;
        Ok(out)
    }

    /// Process-local invalidation token, including writes outside the dispatcher.
    pub fn write_generation(&self) -> u64 {
        self.inner.committed.load(Ordering::Acquire)
    }

    /// Enqueue a replayable SQL-only stream operation, not an arbitrary side
    /// effect. The completion runs on the writer and must not block or re-enter.
    pub fn enqueue_stream_write(
        &self,
        op: impl Fn(&Transaction<'_>) -> Result<(), StoreError> + Send + 'static,
        done: impl FnOnce(Result<(), StoreError>) + Send + 'static,
    ) -> Result<(), StoreError> {
        if !self.inner.writes_enabled.load(Ordering::Acquire) {
            return Err(StoreError::ChannelClosed);
        }
        let sender =
            self.inner.tx.lock().unwrap_or_else(|e| e.into_inner()).clone().ok_or(StoreError::ChannelClosed)?;
        let pending = Arc::clone(&self.inner.pending_parts);
        pending.fetch_add(1, Ordering::Release);
        if sender
            .send(StoreCommand::Stream(StreamWrite {
                op: Box::new(op),
                done: Some(Box::new(done)),
                pending: Arc::clone(&pending),
                queued: Instant::now(),
            }))
            .is_err()
        {
            // Dropping the rejected write has already reported the failure and lowered the counter.
            return Err(StoreError::ChannelClosed);
        }
        Ok(())
    }

    /// Fence queued parts without checkpointing the WAL. Ordinary writes
    /// already act as a fence by virtue of their position in the same FIFO.
    pub fn flush_stream_parts(&self) -> Result<(), StoreError> {
        if self.inner.pending_parts.load(Ordering::Acquire) == 0 {
            return Ok(());
        }
        let (ack, done) = sync_channel(1);
        let sender =
            self.inner.tx.lock().unwrap_or_else(|e| e.into_inner()).clone().ok_or(StoreError::ChannelClosed)?;
        sender.send(StoreCommand::Barrier(ack)).map_err(|_| StoreError::ChannelClosed)?;
        done.recv().map_err(|_| StoreError::ChannelClosed)
    }

    pub fn flush(&self) -> Result<(), StoreError> {
        if !self.inner.writes_enabled.load(Ordering::Acquire) {
            return Err(StoreError::ChannelClosed);
        }
        let (ack_tx, ack_rx) = sync_channel(1);
        let sender =
            self.inner.tx.lock().unwrap_or_else(|e| e.into_inner()).clone().ok_or(StoreError::ChannelClosed)?;
        sender.send(StoreCommand::Flush { ack: ack_tx }).map_err(|_| StoreError::ChannelClosed)?;
        ack_rx.recv().map_err(|_| StoreError::ChannelClosed)?
    }

    pub fn shutdown(&self) -> Result<(), StoreError> {
        let _shutdown_guard = self.inner.shutdown_lock.lock().unwrap_or_else(|e| e.into_inner());
        // Release read-only pool connections (which map SHM under mmap_size) before
        // checkpointing and closing the writer so SQLite unlinks -wal/-shm cleanly.
        self.inner.read_pool.close();
        let sender = self.inner.tx.lock().unwrap_or_else(|e| e.into_inner()).take();
        let checkpoint_res = if let Some(tx) = sender {
            let (ack_tx, ack_rx) = sync_channel(1);
            if tx.send(StoreCommand::Shutdown { ack: ack_tx }).is_err() {
                Err(StoreError::ChannelClosed)
            } else {
                match ack_rx.recv() {
                    Ok(res) => res,
                    Err(_) => Err(StoreError::ChannelClosed),
                }
            }
        } else {
            Ok(())
        };

        if let Some(handle) = self.inner.writer_handle.lock().unwrap_or_else(|e| e.into_inner()).take() {
            handle.join().map_err(|payload| StoreError::WriterPanicked(panic_message(payload)))??;
        }

        checkpoint_res
    }

    pub fn register_device(
        &self,
        device_id: DeviceId,
        label: impl Into<String>,
        client_kind: impl Into<String>,
        token_hash: impl Into<String>,
        scopes: &[DeviceScope],
        created_at_ms: i64,
    ) -> Result<(), StoreError> {
        let label = label.into();
        let client_kind = client_kind.into();
        let token_hash = token_hash.into();
        if device_id.as_str().trim().is_empty()
            || label.trim().is_empty()
            || client_kind.trim().is_empty()
            || token_hash.trim().is_empty()
        {
            return Err(StoreError::InvalidArgument(
                "device_id, label, client_kind, and token_hash must not be empty".to_owned(),
            ));
        }
        let scopes_json = serde_json::to_string(scopes)?;
        self.write_with_config(move |tx, _, _| {
            tx.execute(
                "INSERT INTO device (id, label, client_kind, token_hash, scopes_json, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET
                   label = excluded.label,
                   client_kind = excluded.client_kind,
                   token_hash = excluded.token_hash,
                   scopes_json = excluded.scopes_json,
                   auth_revision = device.auth_revision + 1",
                params![device_id.as_str(), label, client_kind, token_hash, scopes_json, created_at_ms],
            )?;
            Ok(())
        })
    }

    pub fn create_workspace(
        &self,
        workspace_id: WorkspaceId,
        path_display: impl Into<String>,
        path_key: impl Into<String>,
        created_at_ms: i64,
    ) -> Result<(), StoreError> {
        let path_display = path_display.into();
        let path_key_raw = path_key.into();
        if workspace_id.as_str().trim().is_empty() || path_display.trim().is_empty() {
            return Err(StoreError::InvalidArgument("workspace_id and path_display must not be empty".to_owned()));
        }
        let normalized_key = normalize_workspace_path_key(&path_key_raw)?;
        self.write_with_config(move |tx, _, _| {
            let existing_by_id: Option<String> = tx
                .query_row("SELECT path_key FROM workspace WHERE id = ?1", params![workspace_id.as_str()], |row| {
                    row.get(0)
                })
                .optional()?;
            if let Some(existing_key) = existing_by_id {
                let norm_existing = normalize_workspace_path_key(&existing_key)?;
                if norm_existing == normalized_key {
                    return Ok(());
                }
                return Err(StoreError::InvalidArgument(format!(
                    "workspace {} already exists with path_key {}, cannot rebind to {}",
                    workspace_id, existing_key, normalized_key
                )));
            }

            let mut ws_stmt = tx.prepare("SELECT id, path_key FROM workspace")?;
            let mut rows = ws_stmt.query([])?;
            while let Some(row) = rows.next()? {
                let existing_id: String = row.get(0)?;
                let existing_key: String = row.get(1)?;
                if normalize_workspace_path_key(&existing_key).map(|k| k == normalized_key).unwrap_or(false) {
                    return Err(StoreError::InvalidArgument(format!(
                        "workspace path_key {} already bound to workspace {}",
                        normalized_key, existing_id
                    )));
                }
            }

            tx.execute(
                "INSERT INTO workspace (id, path_display, path_key, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                params![workspace_id.as_str(), path_display, normalized_key, created_at_ms],
            )?;
            Ok(())
        })
    }

    pub fn create_session(&self, req: CreateSessionRequest) -> Result<CommandOutcome<CreateSessionResult>, StoreError> {
        if req.session_id.as_str().trim().is_empty()
            || req.workspace_id.as_str().trim().is_empty()
            || req.event_id.as_str().trim().is_empty()
        {
            return Err(StoreError::InvalidArgument(
                "session_id, workspace_id, and event_id must not be empty".to_owned(),
            ));
        }
        let features_str = serde_json::to_string(&req.features_json)?;
        let policy_str = serde_json::to_string(&req.policy_json)?;
        let settings_str = serde_json::to_string(&req.settings_json)?;
        let tier_str = tier_to_str(req.baseline_tier);

        self.write_with_config(move |tx, _, _| {
            if let Some(cmd) = &req.command {
                if let Some(replayed) = check_command_dedupe::<CreateSessionResult>(tx, cmd)? {
                    return Ok(replayed);
                }
                if let Some(expected) = cmd.expected_seq {
                    let actual: u64 = tx
                        .query_row(
                            "SELECT last_seq FROM stream WHERE id = ?1",
                            params![req.session_id.as_str()],
                            |row| row.get::<_, i64>(0),
                        )
                        .optional()?
                        .unwrap_or(0) as u64;
                    if expected != 0 || actual != 0 {
                        return Err(StoreError::RevisionConflict {
                            stream_id: req.session_id.to_string(),
                            expected_seq: expected,
                            actual_seq: actual,
                        });
                    }
                }
            }

            tx.execute(
                "INSERT INTO stream (id, kind, last_seq) VALUES (?1, 'session', 1)",
                params![req.session_id.as_str()],
            )?;
            tx.execute(
                "INSERT INTO session (
                    id, workspace_id, title, baseline_tier, active_tier,
                    backend_id, model_id, features_json, policy_json, settings_json,
                    state, created_at_ms, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6, ?7, ?8, ?9, 'idle', ?10, ?10)",
                params![
                    req.session_id.as_str(),
                    req.workspace_id.as_str(),
                    req.title,
                    tier_str,
                    req.backend_id,
                    req.model_id,
                    features_str,
                    policy_str,
                    settings_str,
                    req.created_at_ms
                ],
            )?;
            tx.execute(
                "INSERT INTO event (
                    event_id, stream_id, seq, type, event_version, at_ms, payload_json
                 ) VALUES (?1, ?2, 1, 'session.created', 1, ?3, ?4)",
                params![req.event_id.as_str(), req.session_id.as_str(), req.created_at_ms, "{}"],
            )?;
            let gseq = tx.last_insert_rowid() as u64;
            let res = CreateSessionResult { session_id: req.session_id.clone(), seq: 1, gseq };

            if let Some(cmd) = &req.command {
                record_command_dedupe(tx, cmd, gseq, &res)?;
            }

            Ok(CommandOutcome { replayed: false, accepted_gseq: gseq, result: res })
        })
    }

    pub fn append_event_idempotent(
        &self,
        cmd: IdempotentCommand,
        req: AppendEventRequest,
    ) -> Result<CommandOutcome<AppendEventResult>, StoreError> {
        let payload_str = serde_json::to_string(&req.payload_json)?;
        self.write_with_config(move |tx, _, _| {
            if let Some(replayed) = check_command_dedupe::<AppendEventResult>(tx, &cmd)? {
                return Ok(replayed);
            }

            let current_seq: Option<i64> = tx
                .query_row_cached("SELECT last_seq FROM stream WHERE id = ?1", params![req.stream_id.as_str()], |row| {
                    row.get(0)
                })
                .optional()?;

            let Some(current_seq_i64) = current_seq else {
                return Err(StoreError::NotFound { entity: "stream", id: req.stream_id.to_string() });
            };
            let current_seq = current_seq_i64 as u64;

            if let Some(expected_seq) = cmd.expected_seq {
                if current_seq != expected_seq {
                    return Err(StoreError::RevisionConflict {
                        stream_id: req.stream_id.to_string(),
                        expected_seq,
                        actual_seq: current_seq,
                    });
                }
            }

            let next_seq = current_seq + 1;
            tx.execute_cached(
                "UPDATE stream SET last_seq = ?1 WHERE id = ?2",
                params![next_seq as i64, req.stream_id.as_str()],
            )?;
            tx.execute_cached(
                "INSERT INTO event (
                    event_id, stream_id, seq, type, event_version, at_ms,
                    operation_id, run_id, payload_json
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    req.event_id.as_str(),
                    req.stream_id.as_str(),
                    next_seq as i64,
                    req.event_type,
                    req.event_version as i64,
                    req.at_ms,
                    req.operation_id.as_ref().map(|v| v.as_str()),
                    req.run_id.as_ref().map(|v| v.as_str()),
                    payload_str,
                ],
            )?;
            let gseq = tx.last_insert_rowid() as u64;
            link_event_blobs_in_tx(tx, req.event_id.as_str(), &req.payload_json)?;

            let result = AppendEventResult {
                event_id: req.event_id.clone(),
                stream_id: req.stream_id.clone(),
                seq: next_seq,
                gseq,
            };
            record_command_dedupe(tx, &cmd, gseq, &result)?;

            Ok(CommandOutcome { replayed: false, accepted_gseq: gseq, result })
        })
    }

    /// Write durable snapshots and the records that reference them in one transaction.
    pub fn write_with_snapshot_blobs<F, T>(&self, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&Transaction<'_>, &mut dyn FnMut(&[u8]) -> Result<BlobRef, StoreError>) -> Result<T, StoreError>
            + Send
            + 'static,
        T: Send + 'static,
    {
        self.write_with_config(move |tx, cfg, created| {
            let now = now_unix_ms();
            f(tx, &mut |bytes| {
                let snapshot = BlobRef::from_bytes(bytes, "application/octet-stream");
                // Reuse valid snapshots even when the store is below its new-write disk reserve.
                if let Ok(Some(stored)) = get_blob_with_conn(tx, &cfg.root_dir, &snapshot.blake3) {
                    if stored == bytes {
                        return Ok(snapshot);
                    }
                    if bytes.len() <= crate::INLINE_BLOB_THRESHOLD {
                        // The normal writer trusts existing inline blobs; repair a damaged one.
                        tx.execute(
                            "UPDATE blob SET storage='inline', inline_data=?1, relpath=NULL
                             WHERE hash=?2 AND storage='inline'",
                            (bytes, &snapshot.blake3),
                        )?;
                    }
                }
                put_blob_with_ref_in_tx_with_budget(tx, &cfg.root_dir, bytes, snapshot, now, cfg.disk_budget(), created)
            })
        })
    }

    pub fn put_blob(&self, bytes: &[u8], media_type: impl Into<String>) -> Result<BlobRef, StoreError> {
        self.ensure_writable()?;
        let media_type = media_type.into();
        let now_ms = now_unix_ms();
        let staged =
            stage_blob_outside_tx(&self.inner.config.root_dir, bytes, &media_type, self.inner.config.disk_budget())?;
        self.write_with_config(move |tx, cfg, created| {
            commit_staged_blob_in_tx(tx, &cfg.root_dir, staged, now_ms, created)
        })
    }

    pub fn offline_missing_blobs(&self) -> u64 {
        self.inner.offline_missing_blobs.load(Ordering::Relaxed)
    }

    pub fn get_blob(&self, hash: &str) -> Result<Option<Vec<u8>>, StoreError> {
        let root_dir = self.inner.config.root_dir.clone();
        // Only query SQLite metadata under the read-pool connection; perform external
        // filesystem reads after returning the connection so slow disk I/O never starves ReadPool.
        let row: Option<(String, Option<Vec<u8>>, Option<String>)> = self.read_with(|conn| {
            Ok(conn
                .query_row_cached(
                    "SELECT storage, inline_data, relpath FROM blob WHERE hash = ?1",
                    params![hash],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?)
        })?;
        let result: Result<Option<Vec<u8>>, StoreError> = match row {
            None => Ok(None),
            Some((storage, inline_data, relpath)) => match storage.as_str() {
                "inline" => Ok(inline_data),
                "file" => {
                    let rel = relpath
                        .ok_or_else(|| StoreError::InvalidArgument(format!("missing relpath for file blob {hash}")))?;
                    if self.inner.read_pool.quiet {
                        // A supplied database must not redirect offline replay to arbitrary local files.
                        let resolved = root_dir
                            .canonicalize()
                            .ok()
                            .zip(root_dir.join("blobs").canonicalize().ok())
                            .zip(root_dir.join(&rel).canonicalize().ok())
                            .and_then(|((root, base), path)| {
                                (base.starts_with(&root) && path.starts_with(&base) && path.is_file()).then_some(path)
                            });
                        match resolved {
                            Some(path) => Ok(Some(fs::read(path)?)),
                            None => Ok(None),
                        }
                    } else {
                        Ok(Some(fs::read(root_dir.join(rel))?))
                    }
                }
                "evicted" => Ok(None),
                other => Err(StoreError::InvalidArgument(format!("unknown blob storage kind: {other}"))),
            },
        };
        if self.inner.read_pool.quiet && matches!(&result, Ok(None)) {
            self.inner.offline_missing_blobs.fetch_add(1, Ordering::Relaxed);
        }
        result
    }

    pub fn get_blob_meta(&self, hash: &str) -> Result<Option<BlobRecord>, StoreError> {
        self.read_with(|conn| get_blob_meta_with_conn(conn, hash))
    }

    pub fn link_event_blob(&self, event_id: &str, blob_hash: &str, purpose: &str) -> Result<(), StoreError> {
        let ev = event_id.to_owned();
        let hash = blob_hash.to_owned();
        let purp = purpose.to_owned();
        self.write_with(move |tx, _| link_event_blob_in_tx(tx, &ev, &hash, &purp))
    }

    pub fn issue_evidence_handle(
        &self,
        session_id: &str,
        blob_hash: &str,
        meta: EvidenceHandleMeta,
    ) -> Result<String, StoreError> {
        let sid = session_id.to_owned();
        let hash = blob_hash.to_owned();
        self.write_with(move |tx, _| issue_evidence_handle_in_tx(tx, &sid, &hash, &meta))
    }

    pub fn read_evidence_slice(
        &self,
        session_id: &str,
        blob_hash: &str,
        offset: usize,
        limit: Option<usize>,
    ) -> Result<EvidenceSlice, StoreError> {
        self.read_evidence_slice_metered(session_id, blob_hash, offset, limit, "ref", None)
    }

    pub fn read_evidence_slice_metered(
        &self,
        session_id: &str,
        blob_hash: &str,
        offset: usize,
        limit: Option<usize>,
        caller: &str,
        max_session_bytes: Option<usize>,
    ) -> Result<EvidenceSlice, StoreError> {
        let root_dir = self.inner.config.root_dir.clone();
        let sid = session_id.to_owned();
        let hash = blob_hash.to_owned();
        let caller = caller.to_owned();
        self.read_with(|conn| {
            verify_evidence_file(conn, &root_dir, hash.trim());
            Ok(())
        })?;
        self.write_with(move |tx, _| {
            read_evidence_slice_in_tx(tx, &root_dir, &sid, &hash, offset, limit, &caller, max_session_bytes)
        })
    }

    pub fn read_evidence_slice_by_handle(
        &self,
        req: EvidenceSliceRequest<'_>,
    ) -> Result<HandleEvidenceSlice, StoreError> {
        let root_dir = self.inner.config.root_dir.clone();
        let session_id = req.session_id.to_owned();
        let handle = req.handle.to_owned();
        let anchor = req.anchor;
        let offset = req.offset;
        let limit = req.limit;
        let caller = req.caller.to_owned();
        let max_handle_bytes = req.max_handle_bytes;
        let max_session_bytes = req.max_session_bytes;
        self.read_with(|conn| {
            let hash: Option<String> = conn
                .query_row_cached(
                    "SELECT blob_hash FROM evidence_handle WHERE handle = ?1 AND session_id = ?2",
                    params![handle.trim(), session_id.trim()],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(hash) = hash {
                verify_evidence_file(conn, &root_dir, &hash);
            }
            Ok(())
        })?;
        self.write_with(move |tx, _| {
            read_evidence_slice_by_handle_in_tx(
                tx,
                &root_dir,
                &EvidenceSliceRequest {
                    session_id: &session_id,
                    handle: &handle,
                    anchor,
                    offset,
                    limit,
                    caller: &caller,
                    max_handle_bytes,
                    max_session_bytes,
                },
            )
        })
    }

    pub fn evidence_read_meter(&self, session_id: &str) -> Result<Option<Value>, StoreError> {
        let key = format!("evidence_read_meter:{}", session_id.trim());
        self.read_with(|conn| {
            let raw: Option<String> = conn
                .query_row_cached("SELECT value_json FROM meta WHERE key = ?1", params![key], |r| r.get(0))
                .optional()?;
            match raw {
                Some(s) => Ok(Some(serde_json::from_str(&s)?)),
                None => Ok(None),
            }
        })
    }

    pub fn record_message(&self, req: RecordMessageRequest) -> Result<RecordMessageResult, StoreError> {
        if req.message_id.as_str().trim().is_empty()
            || req.session_id.as_str().trim().is_empty()
            || req.event_id.as_str().trim().is_empty()
        {
            return Err(StoreError::InvalidArgument(
                "message_id, session_id, and event_id must not be empty".to_owned(),
            ));
        }
        if !matches!(req.role.as_str(), "user" | "assistant" | "tool" | "system_squash") {
            return Err(StoreError::InvalidArgument(format!("invalid message role: {}", req.role)));
        }

        self.ensure_writable()?;
        let staged_body = stage_blob_outside_tx(
            &self.inner.config.root_dir,
            &req.body_bytes,
            &req.media_type,
            self.inner.config.disk_budget(),
        )?;
        let RecordMessageRequest {
            message_id,
            session_id,
            run_id,
            role,
            skeletal_summary,
            is_pinned,
            complete,
            at_ms,
            event_id,
            ..
        } = req;

        self.write_with_config(move |tx, cfg, created| {
            let current_seq: i64 = tx
                .query_row("SELECT last_seq FROM stream WHERE id = ?1", params![session_id.as_str()], |row| row.get(0))
                .optional()?
                .ok_or_else(|| StoreError::NotFound { entity: "stream", id: session_id.to_string() })?;

            let body_ref = commit_staged_blob_in_tx(tx, &cfg.root_dir, staged_body, at_ms, created)?;

            let next_seq = current_seq + 1;
            tx.execute("UPDATE stream SET last_seq = ?1 WHERE id = ?2", params![next_seq, session_id.as_str()])?;

            tx.execute(
                "INSERT INTO event (
                    event_id, stream_id, seq, type, event_version, at_ms, run_id, payload_json
                 ) VALUES (?1, ?2, ?3, 'message.finalized', 1, ?4, ?5, ?6)",
                params![
                    event_id.as_str(),
                    session_id.as_str(),
                    next_seq,
                    at_ms,
                    run_id.as_ref().map(|v| v.as_str()),
                    "{}"
                ],
            )?;
            let gseq = tx.last_insert_rowid() as u64;

            tx.execute(
                "INSERT INTO message (
                    id, session_id, run_id, role, finalized_seq, body_hash,
                    skeletal_summary, is_pinned, complete, source_event_id
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    message_id.as_str(),
                    session_id.as_str(),
                    run_id.as_ref().map(|v| v.as_str()),
                    role,
                    next_seq,
                    body_ref.blake3,
                    skeletal_summary,
                    i64::from(is_pinned),
                    i64::from(complete),
                    event_id.as_str(),
                ],
            )?;

            Ok(RecordMessageResult { message_id, seq: next_seq as u64, gseq, body_ref })
        })
    }

    pub fn create_checkpoint(&self, req: CreateCheckpointRequest) -> Result<CheckpointId, StoreError> {
        if req.checkpoint_id.as_str().trim().is_empty() || req.session_id.as_str().trim().is_empty() {
            return Err(StoreError::InvalidArgument("checkpoint_id and session_id must not be empty".to_owned()));
        }
        self.ensure_writable()?;
        let context_spec_bytes = serde_json::to_vec(&req.context_spec_json)?;
        let staged_spec = stage_blob_outside_tx(
            &self.inner.config.root_dir,
            &context_spec_bytes,
            "application/json",
            self.inner.config.disk_budget(),
        )?;
        self.write_with_config(move |tx, cfg, created| {
            let session_exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM session WHERE id = ?1)",
                params![req.session_id.as_str()],
                |row| row.get::<_, i64>(0),
            )? != 0;
            if !session_exists {
                return Err(StoreError::NotFound { entity: "session", id: req.session_id.to_string() });
            }

            crate::part_compaction::materialize_seq(tx, req.session_id.as_str(), req.through_seq)?;
            let actual_gseq: Option<i64> = tx
                .query_row(
                    "SELECT gseq FROM event WHERE stream_id = ?1 AND seq = ?2",
                    params![req.session_id.as_str(), req.through_seq as i64],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(actual_gseq) = actual_gseq else {
                return Err(StoreError::NotFound {
                    entity: "event",
                    id: format!("{}:{}", req.session_id, req.through_seq),
                });
            };
            if actual_gseq as u64 != req.through_gseq {
                return Err(StoreError::InvalidArgument(format!(
                    "checkpoint through_gseq {} does not match event ({}, {}) gseq {}",
                    req.through_gseq, req.session_id, req.through_seq, actual_gseq
                )));
            }

            let spec_ref = commit_staged_blob_in_tx(tx, &cfg.root_dir, staged_spec, req.created_at_ms, created)?;

            tx.execute(
                "INSERT INTO checkpoint (
                    id, session_id, through_seq, through_gseq, epoch_no,
                    basis_checkpoint_id, context_spec_hash, context_hash,
                    file_change_cut, is_tx_start, has_applied_writes, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    req.checkpoint_id.as_str(),
                    req.session_id.as_str(),
                    req.through_seq as i64,
                    req.through_gseq as i64,
                    req.epoch_no,
                    req.basis_checkpoint_id.as_ref().map(|v| v.as_str()),
                    spec_ref.blake3,
                    req.context_hash,
                    req.file_change_cut as i64,
                    i64::from(req.is_tx_start),
                    i64::from(req.has_applied_writes),
                    req.created_at_ms,
                ],
            )?;

            if req.is_tx_start {
                tx.execute(
                    "UPDATE session
                     SET active_checkpoint_id = ?1, tx_start_checkpoint_id = ?1, updated_at_ms = ?2
                     WHERE id = ?3",
                    params![req.checkpoint_id.as_str(), req.created_at_ms, req.session_id.as_str()],
                )?;
            } else {
                tx.execute(
                    "UPDATE session SET active_checkpoint_id = ?1, updated_at_ms = ?2 WHERE id = ?3",
                    params![req.checkpoint_id.as_str(), req.created_at_ms, req.session_id.as_str()],
                )?;
            }

            Ok(req.checkpoint_id)
        })
    }

    pub fn record_file_change(&self, req: RecordFileChangeRequest) -> Result<u64, StoreError> {
        self.record_file_change_with_origin(req, None)
    }

    /// Record the prospective bridge owner in the same transaction as the pre-write row.
    /// It may never become a durable job if the execution finishes in the foreground.
    pub fn record_file_change_with_origin(
        &self,
        req: RecordFileChangeRequest,
        origin: Option<(JobId, RunId)>,
    ) -> Result<u64, StoreError> {
        validate_file_change_params(&req)?;
        let normalized_path_key = normalize_workspace_path_key(&req.path_key)?;
        self.ensure_writable()?;

        let mut stage_budget = self.inner.config.disk_budget();
        let staged_before = match req.before_bytes.as_deref() {
            Some(bytes) => {
                let staged = stage_blob_outside_tx(
                    &self.inner.config.root_dir,
                    bytes,
                    "application/octet-stream",
                    stage_budget,
                )?;
                if staged.staged_new_file() {
                    if let Some(sim) = stage_budget.simulated_free_bytes.as_mut() {
                        *sim = sim.saturating_sub(bytes.len() as u64);
                    }
                }
                Some(staged)
            }
            None => None,
        };
        let (after_same_as_before, staged_after) = match req.after_bytes.as_deref() {
            Some(bytes) => {
                let after_ref = BlobRef::from_bytes(bytes, "application/octet-stream");
                if staged_before.as_ref().is_some_and(|b| b.blob_ref().blake3 == after_ref.blake3) {
                    (true, None)
                } else {
                    let staged =
                        stage_blob_with_ref_outside_tx(&self.inner.config.root_dir, bytes, after_ref, stage_budget)?;
                    (false, Some(staged))
                }
            }
            None => (false, None),
        };
        let RecordFileChangeRequest {
            change_id,
            workspace_id,
            session_id,
            call_id,
            source_checkpoint_id,
            path_display,
            operation,
            unified_diff,
            phase,
            event_id,
            at_ms,
            ..
        } = req;

        self.write_with_config(move |tx, cfg, created| {
            let session_ws: Option<String> = tx
                .query_row_cached(
                    "SELECT workspace_id FROM session WHERE id = ?1",
                    params![session_id.as_str()],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(session_ws) = session_ws else {
                return Err(StoreError::NotFound { entity: "session", id: session_id.to_string() });
            };
            if session_ws != workspace_id.as_str() {
                return Err(StoreError::InvalidArgument(format!(
                    "session {} belongs to workspace {}, not {}",
                    session_id, session_ws, workspace_id
                )));
            }

            let current_seq: i64 = tx
                .query_row_cached("SELECT last_seq FROM stream WHERE id = ?1", params![session_id.as_str()], |row| {
                    row.get(0)
                })
                .optional()?
                .ok_or_else(|| StoreError::NotFound { entity: "stream", id: session_id.to_string() })?;

            let (before_exists, before_blob_hash, before_blake3) = match staged_before {
                Some(staged) => {
                    let blob = commit_staged_blob_in_tx(tx, &cfg.root_dir, staged, at_ms, created)?;
                    (1i64, Some(blob.blake3.clone()), Some(blob.blake3))
                }
                None => (0i64, None, None),
            };

            let (after_exists, after_blob_hash, after_blake3) = if after_same_as_before {
                (1i64, before_blob_hash.clone(), before_blake3.clone())
            } else {
                match staged_after {
                    Some(staged) => {
                        let blob = commit_staged_blob_in_tx(tx, &cfg.root_dir, staged, at_ms, created)?;
                        (1i64, Some(blob.blake3.clone()), Some(blob.blake3))
                    }
                    None => (0i64, None, None),
                }
            };

            let next_seq = current_seq + 1;
            tx.execute_cached("UPDATE stream SET last_seq = ?1 WHERE id = ?2", params![next_seq, session_id.as_str()])?;

            let mut fc_payload = serde_json::json!({
                "change_id": change_id.as_str(),
                "workspace_id": workspace_id.as_str(),
                "path_key": &normalized_path_key,
                "phase": phase.as_str(),
                "before_blake3": &before_blake3,
                "after_blake3": &after_blake3,
                "call_id": call_id.as_ref().map(|c| c.as_str()),
            });
            if phase == "applied" {
                describe_applied_change(&mut fc_payload, &path_display, &unified_diff);
            }
            let metadata = if let Some((job, run)) = origin {
                fc_payload["bridge_job_id"] = serde_json::json!(job);
                fc_payload["origin_run_id"] = serde_json::json!(run);
                serde_json::json!({"bridge_job_id":job,"origin_run_id":run}).to_string()
            } else {
                "{}".to_owned()
            };
            let fc_payload = fc_payload.to_string();
            tx.execute_cached(
                "INSERT INTO event (
                    event_id, stream_id, seq, type, event_version, at_ms, payload_json
                 ) VALUES (?1, ?2, ?3, 'file.change', 1, ?4, ?5)",
                params![event_id.as_str(), session_id.as_str(), next_seq, at_ms, fc_payload],
            )?;
            let gseq = tx.last_insert_rowid() as u64;
            let completed_gseq: Option<i64> = match phase.as_str() {
                "applied" | "restored" => Some(gseq as i64),
                _ => None,
            };

            tx.execute_cached(
                "INSERT INTO file_change (
                    id, workspace_id, call_id, source_checkpoint_id, path_display, path_key,
                    operation, before_exists, before_blob_hash, before_blake3,
                    after_exists, after_blob_hash, after_blake3,
                    unified_diff, metadata_json, phase, prepared_gseq, completed_gseq
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
                params![
                    change_id.as_str(),
                    workspace_id.as_str(),
                    call_id.as_ref().map(|v| v.as_str()),
                    source_checkpoint_id.as_ref().map(|v| v.as_str()),
                    path_display,
                    normalized_path_key,
                    operation,
                    before_exists,
                    before_blob_hash,
                    before_blake3,
                    after_exists,
                    after_blob_hash,
                    after_blake3,
                    unified_diff,
                    metadata,
                    phase,
                    gseq as i64,
                    completed_gseq,
                ],
            )?;

            if phase == "applied" {
                crate::team::notice_applied_change(
                    tx,
                    session_id.as_str(),
                    &normalized_path_key,
                    before_blake3.as_deref(),
                    after_blake3.as_deref(),
                )?;
            }

            Ok(gseq)
        })
    }

    pub fn query_revert_plan(
        &self,
        session_id: &SessionId,
        target_checkpoint_id: &CheckpointId,
        mode: RevertMode,
    ) -> Result<RevertPlanQueryResult, StoreError> {
        self.read_with(|conn| query_revert_plan(conn, session_id, target_checkpoint_id, mode))
    }

    pub fn get_stream_last_seq(&self, stream_id: &str) -> Result<Option<u64>, StoreError> {
        self.read_with(|conn| get_stream_last_seq(conn, stream_id))
    }

    pub fn list_events(&self, stream_id: &str, after_seq: u64, limit: u32) -> Result<Vec<EventRecord>, StoreError> {
        self.flush_stream_parts()?;
        self.read_with(|conn| list_events(conn, stream_id, after_seq, limit))
    }

    pub fn update_file_change_preflight_status(
        &self,
        change_ids: &[ChangeId],
        preflight_status: &str,
    ) -> Result<usize, StoreError> {
        if !matches!(preflight_status, "passed" | "failed" | "skipped" | "not_run") {
            return Err(StoreError::InvalidArgument(format!("invalid preflight_status: {preflight_status}")));
        }
        self.update_file_change_preflight_results(
            change_ids.iter().map(|id| (id.clone(), preflight_status.to_owned())).collect(),
        )
    }

    /// Commit mixed syntax outcomes in one transaction, not one per file.
    pub fn update_file_change_preflight_results(&self, updates: Vec<(ChangeId, String)>) -> Result<usize, StoreError> {
        if updates.is_empty() {
            return Ok(0);
        }
        self.write_with(move |tx, _| {
            let mut updated = 0usize;
            let mut stmt = tx.prepare_cached("UPDATE file_change SET preflight_status = ?1 WHERE id = ?2")?;
            for (id, status) in &updates {
                if !matches!(status.as_str(), "passed" | "failed" | "skipped" | "not_run") {
                    return Err(StoreError::InvalidArgument(format!("invalid preflight_status: {status}")));
                }
                updated += stmt.execute(params![status, id.as_str()])?;
            }
            Ok(updated)
        })
    }

    pub fn complete_prepared_file_change(&self, req: CompletePreparedFileChangeRequest) -> Result<u64, StoreError> {
        if req.change_id.as_str().trim().is_empty()
            || req.session_id.as_str().trim().is_empty()
            || req.event_id.as_str().trim().is_empty()
        {
            return Err(StoreError::InvalidArgument(
                "change_id, session_id, and event_id must not be empty".to_owned(),
            ));
        }

        self.ensure_writable()?;
        let after_has = req.after_bytes.is_some();
        let staged_after = match req.after_bytes.as_deref() {
            Some(bytes) => Some(stage_blob_outside_tx(
                &self.inner.config.root_dir,
                bytes,
                "application/octet-stream",
                self.inner.config.disk_budget(),
            )?),
            None => None,
        };
        let CompletePreparedFileChangeRequest { change_id, session_id, unified_diff, event_id, at_ms, .. } = req;

        self.write_with_config(move |tx, cfg, created| {
            let existing: Option<(String, String, String, String, Option<String>, Option<String>, String)> = tx
                .query_row_cached(
                    "SELECT workspace_id, path_key, operation, phase, before_blake3, call_id, path_display
                     FROM file_change WHERE id = ?1",
                    params![change_id.as_str()],
                    |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?))
                    },
                )
                .optional()?;
            let Some((fc_ws, fc_path_key, operation, phase, fc_before_blake3, fc_call_id, fc_path_display)) = existing
            else {
                return Err(StoreError::NotFound { entity: "file_change", id: change_id.to_string() });
            };
            if phase != "prepared" {
                return Err(StoreError::InvalidArgument(format!(
                    "file_change {} is in phase '{}', expected 'prepared'",
                    change_id, phase
                )));
            }

            let session_ws: Option<String> = tx
                .query_row_cached(
                    "SELECT workspace_id FROM session WHERE id = ?1",
                    params![session_id.as_str()],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(session_ws) = session_ws else {
                return Err(StoreError::NotFound { entity: "session", id: session_id.to_string() });
            };
            if session_ws != fc_ws {
                return Err(StoreError::InvalidArgument(format!(
                    "session {} belongs to workspace {}, not {}",
                    session_id, session_ws, fc_ws
                )));
            }

            match (operation.as_str(), after_has) {
                ("create" | "replace", true) | ("delete", false) => {}
                _ => {
                    return Err(StoreError::InvalidArgument(format!(
                        "invalid after_bytes presence ({after_has}) for applied operation {operation}"
                    )));
                }
            }

            let current_seq: i64 = tx
                .query_row_cached("SELECT last_seq FROM stream WHERE id = ?1", params![session_id.as_str()], |row| {
                    row.get(0)
                })
                .optional()?
                .ok_or_else(|| StoreError::NotFound { entity: "stream", id: session_id.to_string() })?;

            let (after_exists, after_blob_hash, after_blake3) = match staged_after {
                Some(staged) => {
                    let blob = commit_staged_blob_in_tx(tx, &cfg.root_dir, staged, at_ms, created)?;
                    (1i64, Some(blob.blake3.clone()), Some(blob.blake3))
                }
                None => (0i64, None, None),
            };

            let next_seq = current_seq + 1;
            tx.execute_cached("UPDATE stream SET last_seq = ?1 WHERE id = ?2", params![next_seq, session_id.as_str()])?;
            let mut applied_payload = serde_json::json!({
                "change_id": change_id.as_str(),
                "workspace_id": &fc_ws,
                "path_key": &fc_path_key,
                "phase": "applied",
                "before_blake3": &fc_before_blake3,
                "after_blake3": &after_blake3,
                "call_id": &fc_call_id,
            });
            describe_applied_change(&mut applied_payload, &fc_path_display, &unified_diff);
            let applied_payload = applied_payload.to_string();
            tx.execute_cached(
                "INSERT INTO event (
                    event_id, stream_id, seq, type, event_version, at_ms, payload_json
                 ) VALUES (?1, ?2, ?3, 'file.change', 1, ?4, ?5)",
                params![event_id.as_str(), session_id.as_str(), next_seq, at_ms, applied_payload],
            )?;
            let gseq = tx.last_insert_rowid() as u64;

            tx.execute_cached(
                "UPDATE file_change
                 SET after_exists = ?1,
                     after_blob_hash = ?2,
                     after_blake3 = ?3,
                     unified_diff = ?4,
                     phase = 'applied',
                     completed_gseq = ?5,
                     attributed_gseq = ?5
                 WHERE id = ?6 AND phase = 'prepared'",
                params![after_exists, after_blob_hash, after_blake3, unified_diff, gseq as i64, change_id.as_str(),],
            )?;
            crate::team::notice_applied_change(
                tx,
                session_id.as_str(),
                &fc_path_key,
                fc_before_blake3.as_deref(),
                after_blake3.as_deref(),
            )?;
            Ok(gseq)
        })
    }

    pub fn mark_prepared_file_change_uncertain(
        &self,
        change_id: &ChangeId,
        session_id: &SessionId,
        event_id: &EventId,
        at_ms: i64,
    ) -> Result<bool, StoreError> {
        let change_str = change_id.as_str().to_owned();
        let sess_str = session_id.as_str().to_owned();
        let ev_str = event_id.as_str().to_owned();
        self.write_with(move |tx, _| {
            let meta: Option<(String, String, Option<String>, Option<String>)> = tx
                .query_row_cached(
                    "SELECT workspace_id, path_key, before_blake3, call_id
                     FROM file_change WHERE id = ?1 AND phase = 'prepared'",
                    params![change_str],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?;
            let Some((fc_ws, fc_path_key, fc_before_blake3, fc_call_id)) = meta else {
                return Ok(false);
            };
            let changed = tx.execute_cached(
                "UPDATE file_change SET phase = 'uncertain' WHERE id = ?1 AND phase = 'prepared'",
                params![change_str],
            )?;
            if changed == 0 {
                return Ok(false);
            }
            let current_seq: Option<i64> = tx
                .query_row_cached("SELECT last_seq FROM stream WHERE id = ?1", params![sess_str], |row| row.get(0))
                .optional()?;
            if let Some(seq) = current_seq {
                let next_seq = seq + 1;
                tx.execute_cached("UPDATE stream SET last_seq = ?1 WHERE id = ?2", params![next_seq, sess_str])?;
                let unc_payload = serde_json::json!({
                    "change_id": &change_str,
                    "workspace_id": fc_ws,
                    "path_key": fc_path_key,
                    "phase": "uncertain",
                    "before_blake3": fc_before_blake3,
                    "call_id": fc_call_id,
                })
                .to_string();
                tx.execute_cached(
                    "INSERT INTO event (
                        event_id, stream_id, seq, type, event_version, at_ms, payload_json
                     ) VALUES (?1, ?2, ?3, 'file.change', 1, ?4, ?5)",
                    params![ev_str, sess_str, next_seq, at_ms, unc_payload],
                )?;
            }
            Ok(true)
        })
    }

    /// 删除尚处于 'prepared' 阶段的 file_change 行，并在同一事务内往原会话事件流追加一条配对的
    /// 'file.change.aborted' 终止事件，以遵循 SPEC 1.4 仅追加事件日志契约并保持 seq 连续性。
    pub fn delete_prepared_file_change(&self, change_id: &ChangeId) -> Result<bool, StoreError> {
        let id = change_id.as_str().to_owned();
        let (deleted, blob_files) = self.write_with(move |tx, root| {
            let prep_row: Option<(
                String,
                String,
                Option<String>,
                Option<String>,
                i64,
                String,
                i64,
                Option<String>,
                Option<String>,
            )> = tx
                .query_row_cached(
                    "SELECT fc.workspace_id, fc.path_key, fc.before_blake3, fc.call_id,
                            fc.prepared_gseq, e.stream_id, e.at_ms,
                            fc.before_blob_hash, fc.after_blob_hash
                     FROM file_change fc
                     JOIN event e ON e.gseq = fc.prepared_gseq
                     WHERE fc.id = ?1 AND fc.phase = 'prepared'",
                    params![id],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                            row.get(6)?,
                            row.get(7)?,
                            row.get(8)?,
                        ))
                    },
                )
                .optional()?;
            let Some((
                fc_ws,
                fc_path_key,
                fc_before_blake3,
                fc_call_id,
                prepared_gseq,
                stream_id,
                prepared_at_ms,
                fc_before_blob_hash,
                fc_after_blob_hash,
            )) = prep_row
            else {
                return Ok((false, Vec::new()));
            };
            let deleted =
                tx.execute_cached("DELETE FROM file_change WHERE id = ?1 AND phase = 'prepared'", params![id])?;
            if deleted == 0 {
                return Ok((false, Vec::new()));
            }
            // The deleted row was the only durable reference to its snapshot blobs; nothing
            // else (session deletion included) can find them once it is gone.
            let mut blob_files = Vec::new();
            for hash in fc_before_blob_hash.into_iter().chain(fc_after_blob_hash) {
                crate::session_cleanup::delete_unreferenced_blob_in_tx(tx, root, hash, &mut blob_files)?;
            }
            let current_seq: Option<i64> = tx
                .query_row_cached("SELECT last_seq FROM stream WHERE id = ?1", params![stream_id], |row| row.get(0))
                .optional()?;
            if let Some(seq) = current_seq {
                let next_seq = seq + 1;
                tx.execute_cached("UPDATE stream SET last_seq = ?1 WHERE id = ?2", params![next_seq, stream_id])?;
                let now_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(prepared_at_ms);
                let ev_id = format!("ev-fc-abort-{id}-{next_seq}");
                let payload_str = serde_json::json!({
                    "change_id": id,
                    "workspace_id": fc_ws,
                    "path_key": fc_path_key,
                    "phase": "aborted",
                    "prior_phase": "prepared",
                    "prepared_gseq": prepared_gseq,
                    "before_blake3": fc_before_blake3,
                    "call_id": fc_call_id,
                    "aborted": true,
                    "reason": "prepared_aborted",
                })
                .to_string();
                tx.execute_cached(
                    "INSERT INTO event (
                        event_id, stream_id, seq, type, event_version, at_ms, payload_json
                     ) VALUES (?1, ?2, ?3, 'file.change.aborted', 1, ?4, ?5)",
                    params![ev_id, stream_id, next_seq, now_ms, payload_str],
                )?;
            }
            Ok((true, blob_files))
        })?;
        self.remove_unreferenced_blob_files(blob_files);
        Ok(deleted)
    }

    pub fn get_file_change_status(&self, change_id: &ChangeId) -> Result<Option<(String, String)>, StoreError> {
        self.read_with(|conn| {
            conn.query_row(
                "SELECT phase, preflight_status FROM file_change WHERE id = ?1",
                params![change_id.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(StoreError::from)
        })
    }

    pub fn count_file_changes_in_phase(&self, workspace_id: &WorkspaceId, phase: &str) -> Result<usize, StoreError> {
        self.read_with(|conn| {
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM file_change WHERE workspace_id = ?1 AND phase = ?2",
                params![workspace_id.as_str(), phase],
                |row| row.get(0),
            )?;
            Ok(count as usize)
        })
    }
}

fn validate_file_change_params(req: &RecordFileChangeRequest) -> Result<(), StoreError> {
    if req.change_id.as_str().trim().is_empty()
        || req.workspace_id.as_str().trim().is_empty()
        || req.session_id.as_str().trim().is_empty()
        || req.path_display.trim().is_empty()
        || req.path_key.trim().is_empty()
        || req.event_id.as_str().trim().is_empty()
    {
        return Err(StoreError::InvalidArgument("file_change identifiers and paths must not be empty".to_owned()));
    }
    let before_exists = req.before_bytes.is_some();
    let after_exists = req.after_bytes.is_some();
    match (req.phase.as_str(), req.operation.as_str()) {
        ("prepared" | "uncertain", "create") if !before_exists && !after_exists => Ok(()),
        ("prepared" | "uncertain", "replace" | "delete") if before_exists && !after_exists => {
            Ok(())
        }
        ("applied", "create") if !before_exists && after_exists => Ok(()),
        ("applied", "replace") if before_exists && after_exists => Ok(()),
        ("applied", "delete") if before_exists && !after_exists => Ok(()),
        ("restored", "create") if !before_exists && after_exists => Ok(()),
        ("restored", "replace") if after_exists => Ok(()),
        ("restored", "delete") if before_exists && !after_exists => Ok(()),
        ("prepared" | "uncertain" | "applied" | "restored", "create" | "replace" | "delete") => {
            Err(StoreError::InvalidArgument(format!(
                "invalid file_change before/after combination for phase={} operation={}: before_exists={}, after_exists={}",
                req.phase, req.operation, before_exists, after_exists
            )))
        }
        ("prepared" | "uncertain" | "applied" | "restored", other) => Err(
            StoreError::InvalidArgument(format!("invalid file_change operation: {other}")),
        ),
        (other, _) => Err(StoreError::InvalidArgument(format!(
            "invalid file_change phase: {other}"
        ))),
    }
}

/// Lets a client list a change without the tool result, which may be truncated or not replayed:
/// the path as the user spells it (path_key is lower case on Windows) and the size of the edit.
fn describe_applied_change(payload: &mut Value, path_display: &str, unified_diff: &str) {
    // Everything before the first hunk is a file header, not an edit.
    let hunks = || unified_diff.lines().skip_while(|line| !line.starts_with("@@ "));
    payload["path"] = path_display.into();
    payload["lines_added"] = hunks().filter(|line| line.starts_with('+')).count().into();
    payload["lines_removed"] = hunks().filter(|line| line.starts_with('-')).count().into();
}

pub(crate) fn normalize_workspace_path_key(raw: &str) -> Result<String, StoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StoreError::InvalidArgument("workspace path_key must not be empty".to_owned()));
    }
    let mut s = trimmed.replace('\\', "/");
    while s.len() > 1 && s.ends_with('/') {
        if s.len() == 3 && s.as_bytes()[1] == b':' {
            break;
        }
        s.pop();
    }
    if cfg!(windows) {
        s = s.to_ascii_lowercase();
    }
    Ok(s)
}

fn check_command_dedupe<T: for<'de> Deserialize<'de>>(
    tx: &Transaction<'_>,
    cmd: &IdempotentCommand,
) -> Result<Option<CommandOutcome<T>>, StoreError> {
    let existing: Option<(String, String, String, i64)> = tx
        .query_row_cached(
            "SELECT method, params_hash, accepted_result_json, accepted_gseq
             FROM command_dedupe
             WHERE device_id = ?1 AND command_id = ?2",
            params![cmd.device_id.as_str(), cmd.command_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;

    let Some((method, params_hash, accepted_result_json, accepted_gseq)) = existing else {
        return Ok(None);
    };

    if method != cmd.method || params_hash != cmd.params_hash {
        return Err(StoreError::CommandConflict {
            device_id: cmd.device_id.to_string(),
            command_id: cmd.command_id.to_string(),
        });
    }

    let result: T = serde_json::from_str(&accepted_result_json)?;
    Ok(Some(CommandOutcome { replayed: true, accepted_gseq: accepted_gseq as u64, result }))
}

fn record_command_dedupe<T: Serialize>(
    tx: &Transaction<'_>,
    cmd: &IdempotentCommand,
    accepted_gseq: u64,
    result: &T,
) -> Result<(), StoreError> {
    let result_json = serde_json::to_string(result)?;
    tx.execute_cached(
        "INSERT INTO command_dedupe (
            device_id, command_id, method, params_hash, accepted_result_json, accepted_gseq, created_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            cmd.device_id.as_str(),
            cmd.command_id.as_str(),
            cmd.method,
            cmd.params_hash,
            result_json,
            accepted_gseq as i64,
            cmd.created_at_ms,
        ],
    )?;
    Ok(())
}

fn tier_to_str(tier: Tier) -> &'static str {
    match tier {
        Tier::Low => "low",
        Tier::Med => "med",
        Tier::High => "high",
        Tier::XHigh => "xhigh",
    }
}

fn now_unix_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

#[cfg(test)]
mod slow_log_tests {
    use super::*;

    #[test]
    fn stream_writes_share_a_transaction_and_flush_before_the_next_command() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(StoreConfig::new(dir.path())).unwrap();
        let (go, gate) = sync_channel(1);
        let (ready, wait) = sync_channel(1);
        let writer = store.clone();
        let init = thread::spawn(move || {
            writer.write_with(move |tx, _| {
                tx.execute_batch("CREATE TABLE parts(n INTEGER PRIMARY KEY)")?;
                ready.send(()).unwrap();
                gate.recv().unwrap();
                Ok(())
            })
        });
        wait.recv().unwrap();
        let (sent, received) = sync_channel(10);
        let enqueue = |n: i64| {
            let ack = sent.clone();
            store
                .enqueue_stream_write(
                    move |tx| {
                        tx.execute("INSERT INTO parts VALUES(?1)", [n])?;
                        Ok(())
                    },
                    move |result| ack.send(result.is_ok()).unwrap(),
                )
                .unwrap();
        };
        for n in 0..8 {
            enqueue(n);
        }
        go.send(()).unwrap();
        init.join().unwrap().unwrap();
        store.flush_stream_parts().unwrap();
        assert_eq!(store.write_generation(), 2);
        for _ in 0..8 {
            assert!(received.recv().unwrap());
        }
        enqueue(7);
        enqueue(8);
        let count = store
            .write_with(|tx, _| Ok(tx.query_row("SELECT count(*) FROM parts", [], |r| r.get::<_, i64>(0))?))
            .unwrap();
        assert_eq!(count, 9);
        assert!(!received.recv().unwrap());
        assert!(received.recv().unwrap());
    }

    #[test]
    fn isolated_stream_write_is_committed_without_a_followup_command() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(StoreConfig::new(dir.path())).unwrap();
        let (done, wait) = sync_channel(1);
        store
            .enqueue_stream_write(
                |tx| {
                    tx.execute_batch("CREATE TABLE stream_probe(n INTEGER); INSERT INTO stream_probe VALUES (17)")?;
                    Ok(())
                },
                move |result| {
                    let _ = done.send(result);
                },
            )
            .unwrap();
        wait.recv_timeout(Duration::from_secs(3)).unwrap().unwrap();
        let n =
            store.read_with(|db| Ok(db.query_row("SELECT n FROM stream_probe", [], |r| r.get::<_, i64>(0))?)).unwrap();
        assert_eq!(n, 17);
    }

    #[test]
    fn writer_panic_rolls_back_and_existing_clone_uses_new_thread() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(StoreConfig::new(dir.path())).unwrap();
        let other = store.clone();
        let original = store.write_with(|_, _| Ok(thread::current().id())).unwrap();
        let result: Result<(), _> = store.write_with(|tx, _| {
            tx.execute_batch("CREATE TABLE panic_probe(value INTEGER)")?;
            panic!("writer probe");
        });
        assert!(matches!(result, Err(StoreError::ChannelClosed)));
        let replacement = other
            .write_with(|tx, _| {
                tx.execute_batch("CREATE TABLE panic_probe(value INTEGER); INSERT INTO panic_probe VALUES(7)")?;
                assert_eq!(tx.query_row("PRAGMA foreign_keys", [], |row| row.get::<_, i64>(0))?, 1);
                Ok(thread::current().id())
            })
            .unwrap();
        assert_ne!(original, replacement);
        assert_eq!(
            store.read_with(|c| Ok(c.query_row("SELECT value FROM panic_probe", [], |r| r.get::<_, i64>(0))?)).unwrap(),
            7
        );
        store.shutdown().unwrap();
        Store::open_hot(StoreConfig::new(dir.path())).unwrap().shutdown().unwrap();
    }

    #[test]
    fn manual_vacuum_only_operates_on_an_existing_database() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Store::vacuum_database(dir.path()).is_err());
        let store = Store::open(StoreConfig::new(dir.path())).unwrap();
        store.write_with(|tx, _| {
            tx.execute_batch("CREATE TABLE vacuum_probe(value BLOB); INSERT INTO vacuum_probe VALUES(zeroblob(200000)); DELETE FROM vacuum_probe")?;
            Ok(())
        }).unwrap();
        let free =
            || store.read_with(|db| Ok(db.query_row("PRAGMA freelist_count", [], |r| r.get::<_, i64>(0))?)).unwrap();
        assert!(free() > 0);
        Store::vacuum_database(dir.path()).unwrap();
        assert_eq!(free(), 0);
    }

    #[test]
    fn slow_read_line_reports_wait_or_hold_with_call_site() {
        let at = Location::caller();
        let ms = Duration::from_millis;
        assert_eq!(slow_read_line(ms(99), ms(249), 4, at), None);
        let waited = slow_read_line(ms(100), ms(0), 4, at).unwrap();
        assert!(waited.starts_with("Store read slow: wait_ms=100 hold_ms=0 pool=4 at="), "{waited}");
        assert!(waited.contains(file!()), "{waited}");
        assert!(slow_read_line(ms(0), ms(250), 4, at).unwrap().contains("hold_ms=250"));
        assert_eq!(slow_write_line(ms(499), at), None);
        assert!(slow_write_line(ms(500), at).unwrap().starts_with("Store write slow: total_ms=500 at="));
    }

    #[test]
    fn slow_read_and_write_are_reported_at_the_call_site() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(StoreConfig::new(dir.path())).unwrap();
        let pause = |limit: Duration| {
            thread::sleep(limit + Duration::from_millis(20));
            Ok(())
        };
        // The log names the line of the call, so the call and line!() must share one.
        let (read_line, _) = (line!(), store.read_with(|_| pause(SLOW_READ_HOLD)).unwrap());
        let (write_line, _) = (line!(), store.write_with(move |_, _| pause(SLOW_WRITE_TOTAL)).unwrap());
        let (fast_line, _) = (line!(), store.read_with(|_| Ok(())).unwrap());
        let lines = SLOW_LINES.lock().unwrap().clone();
        let here = |line: u32| format!("at={}:{line}", file!());
        assert!(
            lines.iter().any(|l| l.starts_with("Store read slow: wait_ms=0 hold_ms=") && l.ends_with(&here(read_line))),
            "{lines:#?}"
        );
        assert!(
            lines.iter().any(|l| l.starts_with("Store write slow: total_ms=") && l.ends_with(&here(write_line))),
            "{lines:#?}"
        );
        // Other tests of this process may log slow calls of their own.
        assert!(!lines.iter().any(|l| l.ends_with(&here(fast_line))), "fast reads stay silent: {lines:#?}");
        store.shutdown().unwrap();
    }

    #[test]
    fn a_background_checkpoint_does_not_hold_up_writers_while_it_copies_the_wal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("database.sqlite");
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; PRAGMA synchronous=NORMAL; CREATE TABLE t(v BLOB);").unwrap();
        writer.busy_timeout(Duration::ZERO).unwrap();
        // How much of one checkpoint of a 32 MB WAL a writer spends locked out; None if the probe got in its way.
        let locked_out = || {
            writer.execute_batch("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<2000) INSERT INTO t SELECT randomblob(16000) FROM n;").unwrap();
            let conn = Connection::open(&path).unwrap();
            conn.busy_timeout(Duration::ZERO).unwrap();
            let started = Instant::now();
            let checkpoint = thread::spawn(move || checkpoint_in_background(&conn));
            let mut blocked = Duration::ZERO;
            while !checkpoint.is_finished() {
                let asked = Instant::now();
                let refused = writer.execute_batch("BEGIN IMMEDIATE; ROLLBACK;").is_err();
                thread::sleep(Duration::from_millis(1));
                if refused {
                    blocked += asked.elapsed();
                }
            }
            let total = started.elapsed();
            checkpoint.join().unwrap().ok().map(|()| blocked.as_secs_f64() / total.as_secs_f64())
        };
        // Best of a few rounds, because a loaded machine can stall any one of them.
        let shares: Vec<f64> = (0..6).filter_map(|_| locked_out()).take(3).collect();
        assert!(
            shares.iter().any(|share| *share < 0.5),
            "share of the checkpoint in which writes were refused: {shares:?}"
        );
        assert_eq!(
            fs::metadata(dir.path().join("database.sqlite-wal")).unwrap().len(),
            0,
            "the WAL is still truncated"
        );
    }

    const MIB: u64 = 1024 * 1024;

    fn insert_quarter_mib(conn: &Connection) {
        conn.execute("INSERT INTO t VALUES (zeroblob(262144))", []).unwrap();
    }

    #[test]
    fn a_large_log_is_copied_back_although_commits_keep_coming() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("database.sqlite");
        let writer = open_writer(&db, true, 0).unwrap();
        writer.execute_batch("PRAGMA journal_mode = WAL; CREATE TABLE t(v BLOB);").unwrap();
        for _ in 0..16 {
            insert_quarter_mib(&writer);
        }
        let db_len = || fs::metadata(&db).unwrap().len();
        assert!(db_len() < MIB, "nothing has been copied back yet");

        // Only the busy limit can act: signals never pause for long, and a quiet period would find nothing to cut.
        let limits = WalLimits { check_every: 8, truncate_bytes: u64::MAX, busy_bytes: MIB };
        let checkpointer = Connection::open(&db).unwrap();
        let committed = AtomicU64::new(16);
        let (signal, activity) = sync_channel(1);
        let copied = thread::scope(|scope| {
            let wal = dir.path().join("database.sqlite-wal");
            let committed = &committed;
            scope.spawn(move || run_periodic_checkpoint(checkpointer, &wal, activity, committed, limits));
            let deadline = Instant::now() + Duration::from_secs(30);
            while db_len() < 4 * MIB && Instant::now() < deadline {
                let _ = signal.try_send(());
                thread::sleep(Duration::from_millis(5));
            }
            drop(signal);
            db_len()
        });
        assert!(copied >= 4 * MIB, "the log was not copied back: database has {copied} bytes");
    }

    #[test]
    fn the_writer_itself_keeps_the_log_bounded_without_any_pause() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("database.sqlite");
        let writer = open_writer(&db, true, 256).unwrap();
        writer.execute_batch("PRAGMA journal_mode = WAL; CREATE TABLE t(v BLOB);").unwrap();
        for _ in 0..32 {
            insert_quarter_mib(&writer);
        }
        let log = fs::metadata(dir.path().join("database.sqlite-wal")).unwrap().len();
        assert!(log < 3 * MIB, "8 MiB of commits left a log of {log} bytes");
    }

    #[test]
    fn a_rejected_stream_write_does_not_break_the_pending_counter() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(StoreConfig::new(dir.path())).unwrap();
        // A sender whose receiver is gone: what callers hold once the writer thread has ended.
        *store.inner.tx.lock().unwrap() = Some(sync_channel(1).0);
        assert!(store.enqueue_stream_write(|_| Ok(()), |_| {}).is_err());
        assert_eq!(store.inner.pending_parts.load(Ordering::Acquire), 0);
        store.flush_stream_parts().expect("nothing is pending, so reads need no writer");
    }

    #[test]
    fn queued_writes_fail_while_a_panicked_writer_cannot_reopen_the_database() {
        let (commands, rx) = sync_channel(1);
        let (ack, acked) = sync_channel(1);
        commands.send(StoreCommand::Flush { ack }).unwrap();
        let mut failures = 2;
        let reopened = reopen_writer(&rx, &mut None, || {
            if failures > 0 {
                failures -= 1;
                return Err(StoreError::ChannelClosed);
            }
            Ok(Connection::open_in_memory()?)
        });
        assert!(reopened.is_ok(), "the writer must come back once the database can be opened");
        assert!(acked.recv().is_err(), "a queued write must get an error, not wait");
    }

    #[test]
    fn shutdown_ends_the_wait_for_an_unavailable_database() {
        let (commands, rx) = sync_channel(1);
        let (ack, acked) = sync_channel(1);
        commands.send(StoreCommand::Shutdown { ack }).unwrap();
        let ended = reopen_writer(&rx, &mut None, || Err(StoreError::ChannelClosed));
        ended.unwrap_err().expect("the shutdown request is handed back").send(Ok(())).unwrap();
        assert!(acked.recv().unwrap().is_ok());
    }

    #[test]
    fn checkpoint_retry_backoff_grows_exponentially_and_caps() {
        let mut backoff = None;
        let expected_ms = [500, 1_000, 2_000, 4_000, 8_000, 16_000, 30_000, 30_000];
        for ms in expected_ms {
            let next = next_checkpoint_backoff(backoff);
            assert_eq!(next, Duration::from_millis(ms));
            backoff = Some(next);
        }
        let now = Instant::now();
        assert_eq!(checkpoint_wait_duration(now, None), CHECKPOINT_IDLE);
        assert_eq!(checkpoint_wait_duration(now, Some(now + Duration::from_millis(50))), CHECKPOINT_IDLE);
        assert_eq!(checkpoint_wait_duration(now, Some(now + Duration::from_secs(4))), Duration::from_secs(4));
    }
}
