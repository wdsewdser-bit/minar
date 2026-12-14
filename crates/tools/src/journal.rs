//! 两阶段 BLAKE3 快照日志与外部修改防覆盖回滚（W04）。
//! Two-phase BLAKE3 snapshot journal and external-modification-safe rollback (W04).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use harness_store::{
    AppendEventRequest, CompletePreparedFileChangeRequest, CreateSessionRequest, IdempotentCommand,
    RecordFileChangeRequest, Store, StoreError,
};
use harness_types::{
    BlobRef, ChangeId, CommandId, DeviceId, EventId, JobId, RejectionCode, RunId, SessionId,
    StreamId, Tier, WorkspaceId,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::files::{
    atomic_remove_file, atomic_write_bytes, compute_blake3, is_reparse_or_symlink, WorkspacePath,
};
use crate::preflight::{PreflightOutcome, PreflightStatus};
use crate::ToolsError;

/// 工具审计复用发起输入的真实设备，不制造已配对设备 / Attribute tool audit to the real input device, not a synthetic paired device.
pub(crate) fn input_device(store:&Store,session:&str)->Option<DeviceId>{
    store.read_with(|c|{let mut q=c.prepare("SELECT json_extract(payload_json,'$.device_id') FROM event WHERE stream_id=?1 AND type='input.enqueued' AND json_type(payload_json,'$.device_id')='text' ORDER BY seq DESC LIMIT 1")?;let mut rows=q.query([session])?;Ok(if let Some(r)=rows.next()?{r.get::<_,Option<String>>(0)?}else{None})}).ok().flatten().map(DeviceId::new)
}

// Internal events need a device row for command_dedupe, not a login credential.
fn internal_tool_device(store: &Store, at_ms: i64) -> Result<DeviceId, StoreError> {
    const ID: &str = "internal:harness-tools";
    store.write_with(move |tx, _| {
        tx.execute(
            "INSERT INTO device (id, label, client_kind, token_hash, scopes_json, created_at_ms, revoked_at_ms)
             VALUES (?1, 'harness-tools', 'internal', ?1, '[]', ?2, ?2)
             ON CONFLICT(id) DO NOTHING",
            (ID, at_ms),
        )?;
        Ok(DeviceId::new(ID))
    })
}

pub(crate) fn audit_device(
    store: &Store,
    attached: Option<&DeviceId>,
    session_id: &SessionId,
    at_ms: i64,
) -> Result<DeviceId, StoreError> {
    match attached.cloned().or_else(|| input_device(store, session_id.as_str())) {
        Some(id) => Ok(id),
        None => internal_tool_device(store, at_ms),
    }
}

static JOURNAL_SEQ: AtomicU64 = AtomicU64::new(1);
/// Opaque typed prefix + RFC 9562 UUIDv7. Never derive identity from database rows,
/// PID, or a counter that can reset after rollback/restart. Entropy failure is fatal.
/// 不查询数据库最大值；时钟回拨仍单调，同毫秒内递增 74 位随机尾部。
#[derive(Default)]
struct UuidV7State {
    millis: u64,
    random: u128,
    initialized: bool,
}

impl UuidV7State {
    fn next(&mut self, observed_millis: u64) -> u128 {
        const RANDOM_MASK: u128 = (1_u128 << 74) - 1;
        if !self.initialized || observed_millis > self.millis {
            let mut bytes = [0_u8; 16];
            getrandom::getrandom(&mut bytes).expect("UUIDv7 requires OS entropy");
            self.millis = observed_millis;
            self.random = u128::from_be_bytes(bytes) & RANDOM_MASK;
            self.initialized = true;
        } else if self.random < RANDOM_MASK {
            self.random += 1;
        } else {
            // Exhausting 2^74 values in one millisecond is unrealistic; do not wrap.
            self.millis = self.millis.checked_add(1).expect("UUIDv7 timestamp exhausted");
            self.random = 0;
        }
        assert!(self.millis < (1_u64 << 48), "UUIDv7 timestamp exceeds 48 bits");
        ((self.millis as u128) << 80) | (7_u128 << 76)
            | ((self.random >> 62) << 64) | (2_u128 << 62)
            | (self.random & ((1_u128 << 62) - 1))
    }
}

pub(crate) fn persistent_id(prefix: &str, _legacy_seq: u64) -> String {
    static STATE: std::sync::Mutex<UuidV7State> = std::sync::Mutex::new(UuidV7State {
        millis: 0, random: 0, initialized: false,
    });
    let millis = SystemTime::now().duration_since(UNIX_EPOCH)
        .expect("UUIDv7 clock precedes Unix epoch").as_millis();
    let id = STATE.lock().expect("UUIDv7 allocator poisoned")
        .next(u64::try_from(millis).expect("UUIDv7 timestamp overflow"));
    let hex = format!("{id:032x}");
    format!("{prefix}-{}-{}-{}-{}-{}", &hex[..8], &hex[8..12],
        &hex[12..16], &hex[16..20], &hex[20..])
}

/// 文件变更操作类型 / File change operation kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeOperation {
    Create,
    Replace,
    Delete,
}

impl ChangeOperation {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Replace => "replace",
            Self::Delete => "delete",
        }
    }
}

/// 两阶段变更生命周期状态 / Two-phase file change lifecycle phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangePhase {
    /// 第一阶段完成：写前快照已落盘进 harness-store，尚未写工作区文件。
    /// Phase 1 done: pre-write snapshot persisted in harness-store before touching workspace disk.
    Prepared,
    /// 第二阶段完成：工作区文件已写入且写后摘要已记录。
    /// Phase 2 done: workspace file written and post-write digest recorded.
    Applied,
    /// 写入中途异常，状态不确定（禁止自动覆盖）。
    /// Write failed mid-flight; state uncertain (must not blindly overwrite).
    Uncertain,
    /// 已回滚至写前快照 / Restored back to pre-write snapshot.
    Restored,
}

impl ChangePhase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Prepared => "prepared",
            Self::Applied => "applied",
            Self::Uncertain => "uncertain",
            Self::Restored => "restored",
        }
    }
}

/// 可选绑定的 store 会话上下文，用于同步写入 SQLite file_change 审计表。
/// Optional store session context for mirroring records into SQLite file_change table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionContext {
    pub workspace_id: WorkspaceId,
    pub session_id: SessionId,
    pub device_id: Option<DeviceId>,
}

/// 单条文件快照日志记录 / Single journaled file change record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalEntry {
    pub change_id: ChangeId,
    pub batch_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bridge_origin: Option<(JobId, RunId)>,
    pub path_display: String,
    pub path_key: String,
    pub abs_path: PathBuf,
    pub operation: ChangeOperation,
    pub before_blob: Option<BlobRef>,
    pub after_blob: Option<BlobRef>,
    pub unified_diff: String,
    pub phase: ChangePhase,
    /// Outcome for this file's final batch state (aggregate for cross-file checkers).
    pub preflight_status: PreflightStatus,
}

/// 回滚过程中检测到的外部修改冲突 / External modification conflict detected during rollback.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackConflict {
    pub code: RejectionCode,
    pub change_id: ChangeId,
    pub path_display: String,
    pub expected_after_blake3: Option<String>,
    pub actual_disk_blake3: Option<String>,
    pub reason: String,
}

/// 批次或单步回滚结果 / Result summary of a journal rollback.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackReport {
    pub restored_paths: Vec<String>,
    pub conflicts: Vec<RollbackConflict>,
    pub all_restored: bool,
}

/// 基于 harness-store 的两阶段写前快照日志 / Two-phase pre-write snapshot journal backed by harness-store.
pub struct ChangeJournal {
    store: Store,
    session_ctx: Option<SessionContext>,
    entries: Vec<JournalEntry>,
}

impl ChangeJournal {
    /// 创建复用 harness-store blob 存储的变更日志 / Create a change journal backed by harness-store.
    pub fn new(store: Store) -> Self {
        Self {
            store,
            session_ctx: None,
            entries: Vec::new(),
        }
    }

    pub(crate) fn fork_empty(&self) -> Self {
        Self { store: self.store.clone(), session_ctx: self.session_ctx.clone(), entries: Vec::new() }
    }

    /// 创建绑定指定会话上下文的变更日志 / Create a journal bound to an existing workspace/session.
    pub fn with_session(store: Store, workspace_id: WorkspaceId, session_id: SessionId) -> Self {
        Self {
            store,
            session_ctx: Some(SessionContext {
                workspace_id,
                session_id,
                device_id: None,
            }),
            entries: Vec::new(),
        }
    }

    /// 绑定已存在的 workspace/session，使每次 Prepared/Applied/Uncertain/Restored 同步写入 file_change 表。
    /// Attach an existing workspace/session so Prepared/Applied/Uncertain/Restored mirror into file_change.
    pub fn attach_session(&mut self, workspace_id: WorkspaceId, session_id: SessionId) {
        self.session_ctx = Some(SessionContext {
            workspace_id,
            session_id,
            device_id: None,
        });
    }

    /// 绑定已存在的 workspace/session 与 device_id，同时支持预检事件持久化。
    /// Attach workspace/session plus device_id so preflight events can also be appended idempotently.
    pub fn attach_session_with_device(
        &mut self,
        workspace_id: WorkspaceId,
        session_id: SessionId,
        device_id: DeviceId,
    ) {
        self.session_ctx = Some(SessionContext {
            workspace_id,
            session_id,
            device_id: Some(device_id),
        });
    }

    /// 在 store 中引导创建默认设备/工作区/会话，并绑定审计上下文。
    /// Bootstrap default device/workspace/session rows in store and attach audit context.
    pub fn bootstrap_default_session(
        &mut self,
        workspace_root: &Path,
    ) -> Result<(WorkspaceId, SessionId), ToolsError> {
        let seq = JOURNAL_SEQ.fetch_add(1, Ordering::Relaxed);
        let workspace_id = WorkspaceId::new(crate::journal::persistent_id(&format!("tools-ws-{seq}"), JOURNAL_SEQ.fetch_add(1, Ordering::Relaxed)));
        let session_id = SessionId::new(crate::journal::persistent_id(&format!("tools-sess-{seq}"), JOURNAL_SEQ.fetch_add(1, Ordering::Relaxed)));
        let now_ms = now_unix_ms();

        let root_display = workspace_root.to_string_lossy().replace('\\', "/");
        let root_key = if cfg!(windows) {
            root_display.to_ascii_lowercase()
        } else {
            root_display.clone()
        };

        let device_id = internal_tool_device(&self.store, now_ms)?;
        self.store
            .create_workspace(workspace_id.clone(), root_display, root_key, now_ms)?;
        self.store.create_session(CreateSessionRequest {
            session_id: session_id.clone(),
            workspace_id: workspace_id.clone(),
            title: "harness-tools session".to_owned(),
            baseline_tier: Tier::Med,
            backend_id: "tools".to_owned(),
            model_id: "tools".to_owned(),
            features_json: json!({}),
            policy_json: json!({}),
            settings_json: json!({}),
            created_at_ms: now_ms,
            event_id: EventId::new(crate::journal::persistent_id(&format!("ev-tools-sess-{seq}"), JOURNAL_SEQ.fetch_add(1, Ordering::Relaxed))),
            command: None,
        })?;

        self.attach_session_with_device(workspace_id.clone(), session_id.clone(), device_id);
        Ok((workspace_id, session_id))
    }

    /// 访问底层 Store / Access the underlying harness-store handle.
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// 获取全部日志记录 / Slice of all recorded journal entries.
    pub fn entries(&self) -> &[JournalEntry] {
        &self.entries
    }

    pub(crate) fn restore_keeper_entries(&mut self, entries: Vec<JournalEntry>) {
        assert!(self.entries.is_empty(), "restore only into a fresh keeper fork");
        self.entries = entries;
    }

    /// 从 harness-store 读回指定 BLAKE3 哈希的快照字节 / Read snapshot bytes from harness-store by BLAKE3 hash.
    pub fn load_snapshot_bytes(&self, blake3_hash: &str) -> Result<Option<Vec<u8>>, ToolsError> {
        Ok(self.store.get_blob(blake3_hash)?)
    }

    /// 第一阶段：写入工作区磁盘前，先将写前内容通过 harness-store 持久化为 BLAKE3 快照，
    /// 若已绑定会话，同时落一条 phase = 'prepared' 的 file_change 审计记录。
    /// Phase 1: Persist pre-write BLAKE3 blob in harness-store and record file_change phase='prepared'
    /// (when session attached) before touching workspace disk.
    pub fn prepare_change(
        &mut self,
        batch_id: Option<u64>,
        wp: &WorkspacePath,
        operation: ChangeOperation,
        before_bytes: Option<&[u8]>,
    ) -> Result<usize, ToolsError> {
        self.prepare_change_with_origin(batch_id, wp, operation, before_bytes, None)
    }

    pub(crate) fn prepare_change_with_origin(
        &mut self, batch_id: Option<u64>, wp: &WorkspacePath, operation: ChangeOperation,
        before_bytes: Option<&[u8]>, bridge_origin: Option<(JobId, RunId)>,
    ) -> Result<usize, ToolsError> {
        let before_blob = match before_bytes {
            Some(bytes) => Some(self.store.put_blob(bytes, "application/octet-stream")?),
            None => None,
        };
        let seq = JOURNAL_SEQ.fetch_add(1, Ordering::Relaxed);
        let change_id = ChangeId::new(crate::journal::persistent_id(&format!("chg-{seq}"), JOURNAL_SEQ.fetch_add(1, Ordering::Relaxed)));

        if let Some(ctx) = &self.session_ctx {
            let ev_seq = JOURNAL_SEQ.fetch_add(1, Ordering::Relaxed);
            self.store.record_file_change_with_origin(RecordFileChangeRequest {
                change_id: change_id.clone(),
                workspace_id: ctx.workspace_id.clone(),
                session_id: ctx.session_id.clone(),
                call_id: None,
                source_checkpoint_id: None,
                path_display: wp.display.clone(),
                path_key: wp.key.clone(),
                operation: operation.as_str().to_owned(),
                before_bytes: before_bytes.map(|b| b.to_vec()),
                after_bytes: None,
                unified_diff: String::new(),
                phase: ChangePhase::Prepared.as_str().to_owned(),
                event_id: EventId::new(crate::journal::persistent_id(&format!("ev-fc-prep-{ev_seq}"), JOURNAL_SEQ.fetch_add(1, Ordering::Relaxed))),
                at_ms: now_unix_ms(),
            }, bridge_origin.clone())?;
        }

        self.entries.push(JournalEntry {
            change_id,
            batch_id,
            bridge_origin,
            path_display: wp.display.clone(),
            path_key: wp.key.clone(),
            abs_path: wp.abs.clone(),
            operation,
            before_blob,
            after_blob: None,
            unified_diff: String::new(),
            phase: ChangePhase::Prepared,
            preflight_status: PreflightStatus::NotRun,
        });
        Ok(self.entries.len() - 1)
    }

    /// 写盘成功后立即在内存中标记 Applied 与 after_blob（无失败路径，确保后续 store 报错也能触发回滚）。
    /// Immediately mark entry Applied in memory after disk write succeeds (infallible so batch rollback never misses it).
    pub fn mark_applied_in_memory(
        &mut self,
        entry_idx: usize,
        after_blob: BlobRef,
        unified_diff: String,
    ) {
        if let Some(entry) = self.entries.get_mut(entry_idx) {
            entry.after_blob = Some(after_blob);
            entry.unified_diff = unified_diff;
            entry.phase = ChangePhase::Applied;
        }
    }

    /// 删除类变更落盘后标 Applied：没有 after 快照，回滚时据此认定磁盘上应当不存在该文件。
    /// Mark a delete Applied: no after blob, so rollback expects the file to be absent.
    pub fn mark_deleted_in_memory(&mut self, entry_idx: usize, unified_diff: String) {
        if let Some(entry) = self.entries.get_mut(entry_idx) {
            entry.after_blob = None;
            entry.unified_diff = unified_diff;
            entry.phase = ChangePhase::Applied;
        }
    }

    /// 将已落盘的 Applied 变更持久化进 harness-store（原地终结 prepared 行至 applied，无残留 prepared）。
    /// Persist Applied state in harness-store by transitioning prepared -> applied in-place.
    pub fn persist_applied_in_store(
        &self,
        entry_idx: usize,
        before_bytes: Option<&[u8]>,
        after_bytes: Option<&[u8]>,
        unified_diff: &str,
    ) -> Result<(), ToolsError> {
        if let Some(bytes) = after_bytes {
            self.store.put_blob(bytes, "application/octet-stream")?;
        }

        if let Some(ctx) = &self.session_ctx {
            let entry = &self.entries[entry_idx];
            let ev_seq = JOURNAL_SEQ.fetch_add(1, Ordering::Relaxed);
            let event_id = EventId::new(crate::journal::persistent_id(&format!("ev-fc-{ev_seq}"), JOURNAL_SEQ.fetch_add(1, Ordering::Relaxed)));
            let now_ms = now_unix_ms();
            match self.store.complete_prepared_file_change(
                CompletePreparedFileChangeRequest {
                    change_id: entry.change_id.clone(),
                    session_id: ctx.session_id.clone(),
                    after_bytes: after_bytes.map(|b| b.to_vec()),
                    unified_diff: unified_diff.to_owned(),
                    event_id: event_id.clone(),
                    at_ms: now_ms,
                },
            ) {
                Ok(_) => {}
                Err(StoreError::NotFound { entity: "file_change", .. }) => {
                    self.store.record_file_change_with_origin(RecordFileChangeRequest {
                        change_id: entry.change_id.clone(),
                        workspace_id: ctx.workspace_id.clone(),
                        session_id: ctx.session_id.clone(),
                        call_id: None,
                        source_checkpoint_id: None,
                        path_display: entry.path_display.clone(),
                        path_key: entry.path_key.clone(),
                        operation: entry.operation.as_str().to_owned(),
                        before_bytes: before_bytes.map(|b| b.to_vec()),
                        after_bytes: after_bytes.map(|b| b.to_vec()),
                        unified_diff: unified_diff.to_owned(),
                        phase: ChangePhase::Applied.as_str().to_owned(),
                        event_id,
                        at_ms: now_ms,
                    }, entry.bridge_origin.clone())?;
                }
                Err(err) => return Err(ToolsError::Store(err)),
            }
        }

        Ok(())
    }

    /// rename 前置 CAS 检出 STALE_REVISION 中止时清理 prepared 记录（内存 + SQLite），并在事件流追加配对终止事件（file.change.aborted）。
    /// Clean up prepared record in memory and SQLite on STALE_REVISION abort, emitting a paired terminal event.
    pub fn abort_prepared_change(&mut self, entry_idx: usize) {
        let Some(entry) = self.entries.get(entry_idx).cloned() else {
            return;
        };
        if self.session_ctx.is_some() {
            let _ = self.store.delete_prepared_file_change(&entry.change_id);
        }
        if entry_idx + 1 == self.entries.len() {
            self.entries.pop();
        } else {
            self.entries.remove(entry_idx);
        }
    }

    /// 兼容旧调用的二阶段提交辅助方法：先标内存 Applied，再持久化到 store。
    /// Two-step helper: mark Applied in memory first, then persist to harness-store.
    pub fn commit_change(
        &mut self,
        entry_idx: usize,
        before_bytes: Option<&[u8]>,
        after_bytes: Option<&[u8]>,
        unified_diff: String,
    ) -> Result<(), ToolsError> {
        if let Some(bytes) = after_bytes {
            let after_blob = BlobRef::from_bytes(bytes, "application/octet-stream");
            self.mark_applied_in_memory(entry_idx, after_blob, unified_diff.clone());
        } else if let Some(entry) = self.entries.get_mut(entry_idx) {
            entry.unified_diff = unified_diff.clone();
            entry.phase = ChangePhase::Applied;
        }
        self.persist_applied_in_store(entry_idx, before_bytes, after_bytes, &unified_diff)
    }

    /// 若写盘阶段失败，将内存与 SQLite 审计记录同时标为 uncertain（尽最大努力落盘）。
    /// Mark entry uncertain both in memory and in SQLite file_change (best-effort) on disk write failure.
    pub fn mark_uncertain(&mut self, entry_idx: usize) {
        let Some(entry) = self.entries.get_mut(entry_idx) else {
            return;
        };
        entry.phase = ChangePhase::Uncertain;
        let cloned = entry.clone();

        if let Some(ctx) = &self.session_ctx {
            let seq = JOURNAL_SEQ.fetch_add(1, Ordering::Relaxed);
            let ev_id = EventId::new(crate::journal::persistent_id(&format!("ev-fc-uncertain-{seq}"), JOURNAL_SEQ.fetch_add(1, Ordering::Relaxed)));
            let now_ms = now_unix_ms();
            let transitioned = self
                .store
                .mark_prepared_file_change_uncertain(
                    &cloned.change_id,
                    &ctx.session_id,
                    &ev_id,
                    now_ms,
                )
                .unwrap_or(false);
            if !transitioned {
                let before_bytes = cloned
                    .before_blob
                    .as_ref()
                    .and_then(|b| self.store.get_blob(&b.blake3).ok().flatten());
                let _ = self.store.record_file_change_with_origin(RecordFileChangeRequest {
                    change_id: ChangeId::new(format!("{}-uncertain-{seq}", cloned.change_id.as_str())),
                    workspace_id: ctx.workspace_id.clone(),
                    session_id: ctx.session_id.clone(),
                    call_id: None,
                    source_checkpoint_id: None,
                    path_display: cloned.path_display,
                    path_key: cloned.path_key,
                    operation: cloned.operation.as_str().to_owned(),
                    before_bytes,
                    after_bytes: None,
                    unified_diff: String::new(),
                    phase: ChangePhase::Uncertain.as_str().to_owned(),
                    event_id: ev_id,
                    at_ms: now_ms,
                }, cloned.bridge_origin);
            }
        }
    }

    /// 更新指定日志索引的预检状态；若绑定了会话上下文，同时追加一条 file.preflight 持久化事件。
    /// Each change inherits the batch outcome; a check may span files or stop before reaching one.
    pub fn set_preflight_status(
        &mut self,
        batch_id: u64,
        indices: &[usize],
        outcome: &PreflightOutcome,
    ) {
        self.set_preflight_results(batch_id, indices, outcome, None);
    }

    pub(crate) fn set_preflight_results(
        &mut self,
        batch_id: u64,
        indices: &[usize],
        outcome: &PreflightOutcome,
        files: Option<&HashMap<String, PreflightStatus>>,
    ) {
        let mut updates = Vec::with_capacity(indices.len());
        for &idx in indices {
            if let Some(entry) = self.entries.get_mut(idx) {
                entry.preflight_status = files.map_or(outcome.status, |map| {
                    map.get(&entry.path_display).copied().unwrap_or(PreflightStatus::Skipped)
                });
                updates.push((entry.change_id.clone(), entry.preflight_status.as_str().to_owned()));
            }
        }
        if let Some(ctx) = &self.session_ctx {
            let _ = self.store.update_file_change_preflight_results(updates);
            let seq = JOURNAL_SEQ.fetch_add(1, Ordering::Relaxed);
            let now_ms = now_unix_ms();
            let Ok(device_id) = audit_device(&self.store, ctx.device_id.as_ref(), &ctx.session_id, now_ms) else {
                return;
            };
            let payload_json = json!({
                "batch_id": batch_id,
                "status": outcome.status.as_str(),
                "tier1_status": outcome.tier1_status.as_str(),
                "tier2_status": outcome.tier2_status.as_str(),
                "allow_squash": outcome.allow_squash,
                "diagnostics": outcome.diagnostics,
            });
            let (params_hash, _) = compute_blake3(payload_json.to_string().as_bytes());
            let _ = self.store.append_event_idempotent(
                IdempotentCommand {
                    device_id,
                    command_id: CommandId::new(crate::journal::persistent_id(&format!("cmd-preflight-{batch_id}-{seq}"), JOURNAL_SEQ.fetch_add(1, Ordering::Relaxed))),
                    method: "file.preflight".to_owned(),
                    params_hash,
                    expected_seq: None,
                    created_at_ms: now_ms,
                },
                AppendEventRequest {
                    event_id: EventId::new(crate::journal::persistent_id(&format!("ev-preflight-{batch_id}-{seq}"), JOURNAL_SEQ.fetch_add(1, Ordering::Relaxed))),
                    stream_id: StreamId::new(ctx.session_id.as_str()),
                    event_type: "file.preflight".to_owned(),
                    event_version: 1,
                    at_ms: now_ms,
                    operation_id: None,
                    run_id: None,
                    payload_json,
                },
            );
        }
    }

    /// 按 batch_id 显式回滚已落地的批次写入（供将来 Rewind/撤销使用，保留外部修改防覆盖）。
    /// Explicitly roll back a committed batch by batch_id using preserved snapshots (for Rewind/undo).
    pub fn rollback_batch(&mut self, batch_id: u64) -> Result<RollbackReport, ToolsError> {
        let indices: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(idx, e)| {
                if e.batch_id == Some(batch_id) && e.phase == ChangePhase::Applied {
                    Some(idx)
                } else {
                    None
                }
            })
            .collect();
        if indices.is_empty() {
            return Err(ToolsError::InvalidArgument(format!(
                "no applied journal entries found for batch_id {batch_id}"
            )));
        }
        self.rollback_entries(&indices)
    }

    /// 按 path_key 聚合并逆序回滚指定日志索引列表：
    /// 1) 同文件同批多次变更只校验最后一次的 after_blake3，并一步直接恢复到第一次变更前的 before_blob；
    /// 2) 若磁盘文件被替换为目录/符号链接/无法读取或哈希不匹配，均记为 RESTORE_EXTERNAL_MODIFIED 并继续恢复其余无冲突文件。
    ///
    /// Aggregate by path_key and roll back entries in reverse order:
    /// 1) For multiple edits to one file, verify disk against the last after_blake3 and restore directly to the first before_blob;
    /// 2) If disk target became a dir/symlink/unreadable or hash differs, record RESTORE_EXTERNAL_MODIFIED and continue restoring others.
    pub fn rollback_entries(&mut self, indices: &[usize]) -> Result<RollbackReport, ToolsError> {
        // 按首次在逆序遍历中出现的顺序聚合同路径条目（确保顺序确定且每路径只恢复一次）。
        // Group applied indices by path_key in reverse encounter order (oldest -> newest within each group).
        let mut group_order: Vec<String> = Vec::new();
        let mut groups: HashMap<String, Vec<usize>> = HashMap::new();

        for &idx in indices.iter().rev() {
            let Some(entry) = self.entries.get(idx) else {
                continue;
            };
            if entry.phase != ChangePhase::Applied {
                continue;
            }
            if !groups.contains_key(&entry.path_key) {
                group_order.push(entry.path_key.clone());
            }
            groups.entry(entry.path_key.clone()).or_default().push(idx);
        }

        let mut restored_paths = Vec::new();
        let mut conflicts = Vec::new();

        for key in group_order {
            let mut idxs = groups.remove(&key).unwrap_or_default();
            // 转为时间正序：[oldest, ..., newest] / Sort chronologically: [oldest, ..., newest].
            idxs.reverse();
            let first = self.entries[idxs[0]].clone();
            let last = self.entries[*idxs.last().unwrap()].clone();
            let expected_after_blake3 = last.after_blob.as_ref().map(|b| b.blake3.clone());

            // 使用 symlink_metadata 检查目标，防止被替换为目录或符号链接时中止整个回滚。
            // Inspect via symlink_metadata so dir/symlink/permission anomalies become conflicts instead of aborting.
            let disk_state: Result<Option<(Vec<u8>, String)>, String> =
                match fs::symlink_metadata(&last.abs_path) {
                    Ok(meta) => {
                        if is_reparse_or_symlink(&meta) {
                            Err("target on disk was replaced by a symlink/reparse point".to_owned())
                        } else if meta.is_dir() {
                            Err("target on disk was replaced by a directory".to_owned())
                        } else if !meta.is_file() {
                            Err("target on disk is not a regular file".to_owned())
                        } else {
                            match fs::read(&last.abs_path) {
                                Ok(bytes) => {
                                    let (hash, _) = compute_blake3(&bytes);
                                    Ok(Some((bytes, hash)))
                                }
                                Err(err) => Err(format!("failed to read target on disk: {err}")),
                            }
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    Err(err) => Err(format!("failed to stat target on disk: {err}")),
                };

            let actual_disk_bytes = match disk_state {
                Ok(Some((bytes, hash))) => {
                    if Some(hash.as_str()) != expected_after_blake3.as_deref() {
                        conflicts.push(RollbackConflict {
                            code: RejectionCode::RestoreExternalModified,
                            change_id: last.change_id.clone(),
                            path_display: last.path_display.clone(),
                            expected_after_blake3,
                            actual_disk_blake3: Some(hash),
                            reason: "RESTORE_EXTERNAL_MODIFIED: target file on disk no longer matches after_blake3".to_owned(),
                        });
                        continue;
                    }
                    Some(bytes)
                }
                Ok(None) => {
                    if expected_after_blake3.is_some() {
                        conflicts.push(RollbackConflict {
                            code: RejectionCode::RestoreExternalModified,
                            change_id: last.change_id.clone(),
                            path_display: last.path_display.clone(),
                            expected_after_blake3,
                            actual_disk_blake3: None,
                            reason: "RESTORE_EXTERNAL_MODIFIED: target file was deleted externally"
                                .to_owned(),
                        });
                        continue;
                    }
                    None
                }
                Err(reason) => {
                    conflicts.push(RollbackConflict {
                        code: RejectionCode::RestoreExternalModified,
                        change_id: last.change_id.clone(),
                        path_display: last.path_display.clone(),
                        expected_after_blake3,
                        actual_disk_blake3: None,
                        reason: format!("RESTORE_EXTERNAL_MODIFIED: {reason}"),
                    });
                    continue;
                }
            };

            let restored_before_bytes = match &first.before_blob {
                Some(before_ref) => {
                    let bytes = self
                        .store
                        .get_blob(&before_ref.blake3)?
                        .ok_or_else(|| {
                            ToolsError::InvalidArgument(format!(
                                "missing pre-write snapshot blob {} in harness-store",
                                before_ref.blake3
                            ))
                        })?;
                    let (actual_hash, _) = compute_blake3(&bytes);
                    if actual_hash != before_ref.blake3 {
                        return Err(ToolsError::InvalidArgument(format!(
                            "snapshot blob {} corrupted: got {}",
                            before_ref.blake3, actual_hash
                        )));
                    }
                    // On Unix a rollback of an unchanged tool edit also leaves the inode alone.
                    if !cfg!(unix) || actual_disk_bytes.as_deref() != Some(bytes.as_slice()) {
                        atomic_write_bytes(&first.abs_path, &bytes)?;
                    }
                    Some(bytes)
                }
                None => {
                    atomic_remove_file(&first.abs_path)?;
                    None
                }
            };

            for idx in idxs {
                if let Some(entry_mut) = self.entries.get_mut(idx) {
                    entry_mut.phase = ChangePhase::Restored;
                }
            }
            restored_paths.push(last.path_display.clone());

            if let Some(ctx) = &self.session_ctx {
                let seq = JOURNAL_SEQ.fetch_add(1, Ordering::Relaxed);
                let restore_op = match first.before_blob {
                    Some(_) => ChangeOperation::Replace,
                    None => ChangeOperation::Delete,
                };
                self.store.record_file_change(RecordFileChangeRequest {
                    change_id: ChangeId::new(format!("{}-restore-{seq}", last.change_id.as_str())),
                    workspace_id: ctx.workspace_id.clone(),
                    session_id: ctx.session_id.clone(),
                    call_id: None,
                    source_checkpoint_id: None,
                    path_display: last.path_display.clone(),
                    path_key: last.path_key.clone(),
                    operation: restore_op.as_str().to_owned(),
                    before_bytes: actual_disk_bytes,
                    after_bytes: restored_before_bytes,
                    unified_diff: String::new(),
                    phase: ChangePhase::Restored.as_str().to_owned(),
                    event_id: EventId::new(crate::journal::persistent_id(&format!("ev-fc-restore-{seq}"), JOURNAL_SEQ.fetch_add(1, Ordering::Relaxed))),
                    at_ms: now_unix_ms(),
                })?;
            }
        }

        Ok(RollbackReport {
            restored_paths,
            all_restored: conflicts.is_empty(),
            conflicts,
        })
    }
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod uuidv7_tests {
    use super::*;

    #[test]
    fn r2_uuidv7_same_millisecond_and_clock_rollback_are_monotonic() {
        let mut state = UuidV7State::default();
        let mut previous = state.next(1_800_000_000_000);
        let mut history = std::collections::BTreeSet::from([previous]);
        for millis in std::iter::repeat_n(1_800_000_000_000, 10_000)
            .chain(std::iter::repeat_n(1_799_000_000_000, 10_000)) {
            let id = state.next(millis);
            assert!(id > previous);
            assert!(history.insert(id), "new ID must never have appeared in history");
            assert_eq!((id >> 76) & 0xf, 7);
            assert_eq!((id >> 62) & 3, 2);
            previous = id;
        }
    }

    #[test]
    fn r2_uuidv7_concurrent_allocations_never_reuse_any_historical_id() {
        let mut history = std::collections::BTreeSet::new();
        for _ in 0..2 {
            let workers: Vec<_> = (0..8).map(|_| std::thread::spawn(|| {
                (0..1_000).map(|_| persistent_id("same-prefix", 0)).collect::<Vec<_>>()
            })).collect();
            for worker in workers {
                for id in worker.join().unwrap() {
                    let uuid = &id["same-prefix-".len()..];
                    assert_eq!(uuid.len(), 36);
                    assert_eq!(&uuid[14..15], "7");
                    assert!(matches!(&uuid[19..20], "8" | "9" | "a" | "b"));
                    assert!(history.insert(id), "new ID must never have appeared in history");
                }
            }
        }
        assert_eq!(history.len(), 16_000);
    }
}
