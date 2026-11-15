use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use harness_types::{
    BlobRef, CallId, ChangeId, CheckpointId, CommandId, DeviceId, DeviceScope, EventId,
    MessageId, OperationId, RevertMode, RunId, SessionId, StreamId, Tier, WorkspaceId,
};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::blobs::{
    get_blob_meta_with_conn, get_blob_with_conn, put_blob_in_tx, BlobRecord,
    INLINE_BLOB_THRESHOLD,
};
use crate::migrate::apply_migrations;
use crate::queries::{
    get_stream_last_seq, list_events, query_revert_plan, search_messages, EventRecord,
    MessageSearchHit, RevertPlanQueryResult, SearchMessagesQuery,
};
use crate::StoreError;

pub const DEFAULT_QUEUE_CAPACITY: usize = 256;
pub const READ_POOL_SIZE: usize = 2;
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageSearchEntry {
    pub message_id: MessageId,
    pub session_id: SessionId,
    pub seq: u64,
    pub skeletal_text: String,
    pub rationale_text: String,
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

enum StoreCommand {
    WriteTx {
        op: Box<dyn FnOnce(&Transaction<'_>, &Path) -> Result<(), StoreError> + Send>,
        ack: SyncSender<Result<(), StoreError>>,
    },
    Flush {
        ack: SyncSender<Result<(), StoreError>>,
    },
    Shutdown {
        ack: SyncSender<Result<(), StoreError>>,
    },
}

struct ReadPool {
    conns: Mutex<Vec<Connection>>,
    cv: Condvar,
}

impl ReadPool {
    fn open(db_path: &Path, size: usize) -> Result<Self, StoreError> {
        let mut conns = Vec::with_capacity(size);
        for _ in 0..size {
            let conn = Connection::open_with_flags(
                db_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            conn.execute_batch(
                "PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000; PRAGMA query_only = ON;",
            )?;
            conns.push(conn);
        }
        Ok(Self {
            conns: Mutex::new(conns),
            cv: Condvar::new(),
        })
    }

    fn with_conn<F, T>(&self, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&Connection) -> Result<T, StoreError>,
    {
        let mut guard = self.conns.lock().expect("read pool mutex poisoned");
        while guard.is_empty() {
            guard = self.cv.wait(guard).expect("read pool condvar poisoned");
        }
        let conn = guard.pop().expect("non-empty read pool");
        drop(guard);

        let res = f(&conn);

        let mut guard = self.conns.lock().expect("read pool mutex poisoned");
        guard.push(conn);
        self.cv.notify_one();
        res
    }
}

struct StoreInner {
    config: StoreConfig,
    tx: Mutex<Option<SyncSender<StoreCommand>>>,
    writer_handle: Mutex<Option<JoinHandle<()>>>,
    read_pool: ReadPool,
}

impl Drop for StoreInner {
    fn drop(&mut self) {
        let sender = self.tx.lock().expect("tx mutex poisoned").take();
        if let Some(tx) = sender {
            let (ack_tx, ack_rx) = sync_channel(1);
            if tx.send(StoreCommand::Shutdown { ack: ack_tx }).is_ok() {
                let _ = ack_rx.recv();
            }
        }
        if let Some(handle) = self
            .writer_handle
            .lock()
            .expect("writer handle mutex poisoned")
            .take()
        {
            let _ = handle.join();
        }
    }
}

#[derive(Clone)]
pub struct Store {
    inner: Arc<StoreInner>,
}

impl Store {
    pub fn open(config: StoreConfig) -> Result<Self, StoreError> {
        if config.queue_capacity == 0 {
            return Err(StoreError::InvalidArgument(
                "queue_capacity must be > 0".to_owned(),
            ));
        }

        fs::create_dir_all(&config.root_dir)?;
        fs::create_dir_all(config.root_dir.join("blobs"))?;
        fs::create_dir_all(config.root_dir.join("exports"))?;

        let db_path = config.root_dir.join("database.sqlite");
        let mut write_conn = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        write_conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA busy_timeout = 5000;",
        )?;
        apply_migrations(&mut write_conn)?;

        let read_pool = ReadPool::open(&db_path, READ_POOL_SIZE)?;
        let (tx, rx) = sync_channel::<StoreCommand>(config.queue_capacity);
        let root_for_thread = config.root_dir.clone();

        let handle = thread::Builder::new()
            .name("harness-store-writer".to_owned())
            .spawn(move || {
                let mut conn = write_conn;
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        StoreCommand::WriteTx { op, ack } => {
                            let res = (|| -> Result<(), StoreError> {
                                let tx = conn.transaction()?;
                                op(&tx, &root_for_thread)?;
                                tx.commit()?;
                                Ok(())
                            })();
                            let _ = ack.send(res);
                        }
                        StoreCommand::Flush { ack } => {
                            let res = conn
                                .execute_batch("PRAGMA wal_checkpoint(PASSIVE);")
                                .map_err(StoreError::from);
                            let _ = ack.send(res);
                        }
                        StoreCommand::Shutdown { ack } => {
                            let res = conn
                                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                                .map_err(StoreError::from);
                            let _ = ack.send(res);
                            break;
                        }
                    }
                }
            })?;

        Ok(Self {
            inner: Arc::new(StoreInner {
                config,
                tx: Mutex::new(Some(tx)),
                writer_handle: Mutex::new(Some(handle)),
                read_pool,
            }),
        })
    }

    pub fn root_dir(&self) -> &Path {
        &self.inner.config.root_dir
    }

    pub fn read_pool_size(&self) -> usize {
        READ_POOL_SIZE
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

    pub fn read_with<F, T>(&self, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&Connection) -> Result<T, StoreError>,
    {
        self.inner.read_pool.with_conn(f)
    }

    pub fn write_with<F, T>(&self, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&Transaction<'_>, &Path) -> Result<T, StoreError> + Send + 'static,
        T: Send + 'static,
    {
        let sender = {
            let guard = self.inner.tx.lock().expect("tx mutex poisoned");
            guard.clone().ok_or(StoreError::ChannelClosed)?
        };
        let slot: Arc<Mutex<Option<T>>> = Arc::new(Mutex::new(None));
        let slot_writer = Arc::clone(&slot);
        let (ack_tx, ack_rx) = sync_channel(1);

        sender
            .send(StoreCommand::WriteTx {
                op: Box::new(move |tx, root_dir| {
                    let val = f(tx, root_dir)?;
                    *slot_writer.lock().expect("slot mutex poisoned") = Some(val);
                    Ok(())
                }),
                ack: ack_tx,
            })
            .map_err(|_| StoreError::ChannelClosed)?;

        ack_rx.recv().map_err(|_| StoreError::ChannelClosed)??;
        let out = slot
            .lock()
            .expect("slot mutex poisoned")
            .take()
            .ok_or(StoreError::ChannelClosed)?;
        Ok(out)
    }

    pub fn flush(&self) -> Result<(), StoreError> {
        let sender = {
            let guard = self.inner.tx.lock().expect("tx mutex poisoned");
            guard.clone().ok_or(StoreError::ChannelClosed)?
        };
        let (ack_tx, ack_rx) = sync_channel(1);
        sender
            .send(StoreCommand::Flush { ack: ack_tx })
            .map_err(|_| StoreError::ChannelClosed)?;
        ack_rx.recv().map_err(|_| StoreError::ChannelClosed)?
    }

    pub fn shutdown(&self) -> Result<(), StoreError> {
        let sender = self.inner.tx.lock().expect("tx mutex poisoned").take();
        if let Some(tx) = sender {
            let (ack_tx, ack_rx) = sync_channel(1);
            let _ = tx.send(StoreCommand::Shutdown { ack: ack_tx });
            let _ = ack_rx.recv();
        }
        if let Some(handle) = self
            .inner
            .writer_handle
            .lock()
            .expect("writer handle mutex poisoned")
            .take()
        {
            let _ = handle.join();
        }
        Ok(())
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
        let scopes_json = serde_json::to_string(scopes)?;
        self.write_with(move |tx, _| {
            tx.execute(
                "INSERT INTO device (id, label, client_kind, token_hash, scopes_json, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET
                   label = excluded.label,
                   scopes_json = excluded.scopes_json",
                params![
                    device_id.as_str(),
                    label,
                    client_kind,
                    token_hash,
                    scopes_json,
                    created_at_ms
                ],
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
        let path_key = path_key.into();
        self.write_with(move |tx, _| {
            tx.execute(
                "INSERT INTO workspace (id, path_display, path_key, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(id) DO NOTHING",
                params![workspace_id.as_str(), path_display, path_key, created_at_ms],
            )?;
            Ok(())
        })
    }

    pub fn create_session(
        &self,
        req: CreateSessionRequest,
    ) -> Result<CommandOutcome<CreateSessionResult>, StoreError> {
        let features_str = serde_json::to_string(&req.features_json)?;
        let policy_str = serde_json::to_string(&req.policy_json)?;
        let settings_str = serde_json::to_string(&req.settings_json)?;
        let tier_str = tier_to_str(req.baseline_tier);

        self.write_with(move |tx, _| {
            if let Some(cmd) = &req.command {
                if let Some(replayed) =
                    check_command_dedupe::<CreateSessionResult>(tx, cmd)?
                {
                    return Ok(replayed);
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
                params![
                    req.event_id.as_str(),
                    req.session_id.as_str(),
                    req.created_at_ms,
                    "{}"
                ],
            )?;
            let gseq = tx.last_insert_rowid() as u64;
            let res = CreateSessionResult {
                session_id: req.session_id.clone(),
                seq: 1,
                gseq,
            };

            if let Some(cmd) = &req.command {
                record_command_dedupe(tx, cmd, gseq, &res)?;
            }

            Ok(CommandOutcome {
                replayed: false,
                accepted_gseq: gseq,
                result: res,
            })
        })
    }

    pub fn append_event_idempotent(
        &self,
        cmd: IdempotentCommand,
        req: AppendEventRequest,
    ) -> Result<CommandOutcome<AppendEventResult>, StoreError> {
        let payload_str = serde_json::to_string(&req.payload_json)?;
        self.write_with(move |tx, _| {
            if let Some(replayed) =
                check_command_dedupe::<AppendEventResult>(tx, &cmd)?
            {
                return Ok(replayed);
            }

            let current_seq: Option<i64> = tx
                .query_row(
                    "SELECT last_seq FROM stream WHERE id = ?1",
                    params![req.stream_id.as_str()],
                    |row| row.get(0),
                )
                .optional()?;

            let Some(current_seq_i64) = current_seq else {
                return Err(StoreError::NotFound {
                    entity: "stream",
                    id: req.stream_id.to_string(),
                });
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
            tx.execute(
                "UPDATE stream SET last_seq = ?1 WHERE id = ?2",
                params![next_seq as i64, req.stream_id.as_str()],
            )?;
            tx.execute(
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

            let result = AppendEventResult {
                event_id: req.event_id.clone(),
                stream_id: req.stream_id.clone(),
                seq: next_seq,
                gseq,
            };
            record_command_dedupe(tx, &cmd, gseq, &result)?;

            Ok(CommandOutcome {
                replayed: false,
                accepted_gseq: gseq,
                result,
            })
        })
    }

    pub fn put_blob(
        &self,
        bytes: &[u8],
        media_type: impl Into<String>,
    ) -> Result<BlobRef, StoreError> {
        let status = self.disk_space_status()?;
        if bytes.len() > INLINE_BLOB_THRESHOLD && status.fail_closed {
            return Err(StoreError::StorageFull {
                available_bytes: status.available_bytes,
                required_bytes: bytes.len() as u64,
            });
        }
        let owned = bytes.to_vec();
        let media_type = media_type.into();
        let now_ms = now_unix_ms();
        self.write_with(move |tx, root_dir| {
            put_blob_in_tx(tx, root_dir, &owned, &media_type, now_ms)
        })
    }

    pub fn get_blob(&self, hash: &str) -> Result<Option<Vec<u8>>, StoreError> {
        let root_dir = self.inner.config.root_dir.clone();
        self.read_with(|conn| get_blob_with_conn(conn, &root_dir, hash))
    }

    pub fn get_blob_meta(&self, hash: &str) -> Result<Option<BlobRecord>, StoreError> {
        self.read_with(|conn| get_blob_meta_with_conn(conn, hash))
    }

    pub fn record_message(&self, req: RecordMessageRequest) -> Result<RecordMessageResult, StoreError> {
        self.write_with(move |tx, root_dir| {
            let body_ref = put_blob_in_tx(
                tx,
                root_dir,
                &req.body_bytes,
                &req.media_type,
                req.at_ms,
            )?;

            let current_seq: i64 = tx
                .query_row(
                    "SELECT last_seq FROM stream WHERE id = ?1",
                    params![req.session_id.as_str()],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or_else(|| StoreError::NotFound {
                    entity: "stream",
                    id: req.session_id.to_string(),
                })?;
            let next_seq = current_seq + 1;
            tx.execute(
                "UPDATE stream SET last_seq = ?1 WHERE id = ?2",
                params![next_seq, req.session_id.as_str()],
            )?;

            tx.execute(
                "INSERT INTO event (
                    event_id, stream_id, seq, type, event_version, at_ms, run_id, payload_json
                 ) VALUES (?1, ?2, ?3, 'message.finalized', 1, ?4, ?5, ?6)",
                params![
                    req.event_id.as_str(),
                    req.session_id.as_str(),
                    next_seq,
                    req.at_ms,
                    req.run_id.as_ref().map(|v| v.as_str()),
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
                    req.message_id.as_str(),
                    req.session_id.as_str(),
                    req.run_id.as_ref().map(|v| v.as_str()),
                    req.role,
                    next_seq,
                    body_ref.blake3,
                    req.skeletal_summary,
                    i64::from(req.is_pinned),
                    i64::from(req.complete),
                    req.event_id.as_str(),
                ],
            )?;

            tx.execute(
                "INSERT INTO message_search (message_id, session_id, seq, skeletal_text, rationale_text)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    req.message_id.as_str(),
                    req.session_id.as_str(),
                    next_seq,
                    req.skeletal_summary,
                    req.rationale_text,
                ],
            )?;

            Ok(RecordMessageResult {
                message_id: req.message_id,
                seq: next_seq as u64,
                gseq,
                body_ref,
            })
        })
    }

    pub fn index_message_search_batch(
        &self,
        entries: Vec<MessageSearchEntry>,
    ) -> Result<usize, StoreError> {
        self.write_with(move |tx, _| {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO message_search (message_id, session_id, seq, skeletal_text, rationale_text)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for entry in &entries {
                stmt.execute(params![
                    entry.message_id.as_str(),
                    entry.session_id.as_str(),
                    entry.seq as i64,
                    entry.skeletal_text,
                    entry.rationale_text,
                ])?;
            }
            Ok(entries.len())
        })
    }

    pub fn create_checkpoint(&self, req: CreateCheckpointRequest) -> Result<CheckpointId, StoreError> {
        let context_spec_bytes = serde_json::to_vec(&req.context_spec_json)?;
        self.write_with(move |tx, root_dir| {
            let spec_ref = put_blob_in_tx(
                tx,
                root_dir,
                &context_spec_bytes,
                "application/json",
                req.created_at_ms,
            )?;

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

            tx.execute(
                "UPDATE session SET active_checkpoint_id = ?1, updated_at_ms = ?2 WHERE id = ?3",
                params![
                    req.checkpoint_id.as_str(),
                    req.created_at_ms,
                    req.session_id.as_str()
                ],
            )?;

            Ok(req.checkpoint_id)
        })
    }

    pub fn record_file_change(&self, req: RecordFileChangeRequest) -> Result<u64, StoreError> {
        self.write_with(move |tx, root_dir| {
            let (before_exists, before_blob_hash, before_blake3) = match &req.before_bytes {
                Some(bytes) => {
                    let blob = put_blob_in_tx(
                        tx,
                        root_dir,
                        bytes,
                        "application/octet-stream",
                        req.at_ms,
                    )?;
                    (1i64, Some(blob.blake3.clone()), Some(blob.blake3))
                }
                None => (0i64, None, None),
            };

            let (after_exists, after_blob_hash, after_blake3) = match &req.after_bytes {
                Some(bytes) => {
                    let blob = put_blob_in_tx(
                        tx,
                        root_dir,
                        bytes,
                        "application/octet-stream",
                        req.at_ms,
                    )?;
                    (1i64, Some(blob.blake3.clone()), Some(blob.blake3))
                }
                None => (0i64, None, None),
            };

            let current_seq: i64 = tx
                .query_row(
                    "SELECT last_seq FROM stream WHERE id = ?1",
                    params![req.session_id.as_str()],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or_else(|| StoreError::NotFound {
                    entity: "stream",
                    id: req.session_id.to_string(),
                })?;
            let next_seq = current_seq + 1;
            tx.execute(
                "UPDATE stream SET last_seq = ?1 WHERE id = ?2",
                params![next_seq, req.session_id.as_str()],
            )?;

            tx.execute(
                "INSERT INTO event (
                    event_id, stream_id, seq, type, event_version, at_ms, payload_json
                 ) VALUES (?1, ?2, ?3, 'file.change', 1, ?4, ?5)",
                params![
                    req.event_id.as_str(),
                    req.session_id.as_str(),
                    next_seq,
                    req.at_ms,
                    "{}"
                ],
            )?;
            let gseq = tx.last_insert_rowid() as u64;

            tx.execute(
                "INSERT INTO file_change (
                    id, workspace_id, call_id, source_checkpoint_id, path_display, path_key,
                    operation, before_exists, before_blob_hash, before_blake3,
                    after_exists, after_blob_hash, after_blake3,
                    unified_diff, metadata_json, phase, prepared_gseq, completed_gseq
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, '{}', ?15, ?16, ?16)",
                params![
                    req.change_id.as_str(),
                    req.workspace_id.as_str(),
                    req.call_id.as_ref().map(|v| v.as_str()),
                    req.source_checkpoint_id.as_ref().map(|v| v.as_str()),
                    req.path_display,
                    req.path_key,
                    req.operation,
                    before_exists,
                    before_blob_hash,
                    before_blake3,
                    after_exists,
                    after_blob_hash,
                    after_blake3,
                    req.unified_diff,
                    req.phase,
                    gseq as i64,
                ],
            )?;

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

    pub fn search_messages(
        &self,
        query: &SearchMessagesQuery,
    ) -> Result<Vec<MessageSearchHit>, StoreError> {
        self.read_with(|conn| search_messages(conn, query))
    }

    pub fn get_stream_last_seq(&self, stream_id: &str) -> Result<Option<u64>, StoreError> {
        self.read_with(|conn| get_stream_last_seq(conn, stream_id))
    }

    pub fn list_events(
        &self,
        stream_id: &str,
        after_seq: u64,
        limit: u32,
    ) -> Result<Vec<EventRecord>, StoreError> {
        self.read_with(|conn| list_events(conn, stream_id, after_seq, limit))
    }
}

fn check_command_dedupe<T: for<'de> Deserialize<'de>>(
    tx: &Transaction<'_>,
    cmd: &IdempotentCommand,
) -> Result<Option<CommandOutcome<T>>, StoreError> {
    let existing: Option<(String, String, String, i64)> = tx
        .query_row(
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
    Ok(Some(CommandOutcome {
        replayed: true,
        accepted_gseq: accepted_gseq as u64,
        result,
    }))
}

fn record_command_dedupe<T: Serialize>(
    tx: &Transaction<'_>,
    cmd: &IdempotentCommand,
    accepted_gseq: u64,
    result: &T,
) -> Result<(), StoreError> {
    let result_json = serde_json::to_string(result)?;
    tx.execute(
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
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(windows)]
fn available_disk_bytes(path: &Path) -> Result<u64, StoreError> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            lpDirectoryName: *const u16,
            lpFreeBytesAvailableToCaller: *mut u64,
            lpTotalNumberOfBytes: *mut u64,
            lpTotalNumberOfFreeBytes: *mut u64,
        ) -> i32;
    }

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free_available: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut total_free: u64 = 0;
    // SAFETY: wide is null-terminated UTF-16 and output pointers are valid stack locals.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_available,
            &mut total_bytes,
            &mut total_free,
        )
    };
    if ok == 0 {
        return Err(StoreError::Io(std::io::Error::last_os_error()));
    }
    Ok(free_available)
}

#[cfg(not(windows))]
fn available_disk_bytes(_path: &Path) -> Result<u64, StoreError> {
    Ok(u64::MAX)
}
