//! Snapshot-level Rewind-Squash, three-way revert (context/files/both), external conflict detection,
//! single-write-tx event persistence, and event-sourced state reconstruction (W17).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use harness_context::{
    assemble_rewind_squash, normalize_newlines, ChapterCard, HandoffInputUsage, HandoffReason,
    HotFileEntry, LedgerNoteEntry, PinnedItem, PreflightGateStatus, RewindSquashInput,
    SquashOutcome,
};
use harness_store::{FileChangeRecord, Store, StoreError, INLINE_BLOB_THRESHOLD};
use harness_tools::files::{
    atomic_remove_file, atomic_write_bytes_cas, file_write_lock, resolve_workspace_path,
};
use harness_tools::ToolsError;
use harness_types::events::{
    Block, ContextActivationReason, FileChangePhase, NoteSource, PersistentEvent, PinTargetKind,
    PreflightCompileStatus, Provenance, Role,
};
use harness_types::rpc::RevertMode;
use harness_types::{
    BlobRef, CallId, ChangeId, ChapterId, CheckpointId, EpochId, HarnessFeatures, Message,
    MessageId, NoteId, OperationId, RejectionCode, RejectionError, RunId, SessionId,
    WorkspaceId,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::actor::RuntimeError;
use crate::tower::{ContextAssemblyConfig, SkeletalHandoffResult, TowerEngine, TowerStateSnapshot};

static ID_SEQ: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_uid(prefix: &str) -> String {
    let ts_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let n = ID_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{ts_nanos:x}-{pid:x}-{n}")
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 三向回退目标定位方式 / Target locator for three-way revert.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum RevertTarget {
    Checkpoint(CheckpointId),
    Seq(u64),
    Turn(u64),
}

/// 对话回退时对目标点之后历史的处理方式 / Context handling mode on context/both revert.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "strategy", rename_all = "snake_case")]
pub enum ContextRevertMode {
    /// 直接截断到目标 seq（不额外插入折叠块）/ Truncate window strictly to <= target seq.
    Truncate,
    /// 截断目标 seq 之后的历史并追加一条 SystemSquash 摘要块 / Truncate and append a SystemSquash summary block.
    FoldToSquash {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
    },
}

impl Default for ContextRevertMode {
    fn default() -> Self {
        Self::FoldToSquash { summary: None }
    }
}

/// 独立 Store 回退执行请求 / Store-backed three-way revert execution request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevertRequest {
    pub session_id: SessionId,
    pub target: RevertTarget,
    pub mode: RevertMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_root: Option<PathBuf>,
    #[serde(default)]
    pub context_revert_mode: ContextRevertMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<OperationId>,
}

/// 单个文件的外部修改冲突报告（SPEC 1.8 RESTORE_EXTERNAL_MODIFIED）/ Per-file restore conflict report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRestoreConflict {
    pub change_id: ChangeId,
    pub path_display: String,
    pub path_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_after_blake3: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_disk_blake3: Option<String>,
    pub reason: String,
    pub code: RejectionCode,
}

/// 工作区文件回退报告 / Workspace file rollback report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRestoreReport {
    pub restored_paths: Vec<String>,
    pub restored_change_ids: Vec<ChangeId>,
    pub conflicts: Vec<FileRestoreConflict>,
    #[serde(default)]
    pub unrestored_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_io_error: Option<String>,
    pub all_restored: bool,
}

impl FileRestoreReport {
    /// 若存在冲突或中途 I/O 停止，生成确定的拒绝载荷 / Build deterministic rejection if conflicts or partial I/O errors exist.
    pub fn into_rejection(&self) -> Option<RejectionError> {
        if !self.conflicts.is_empty() {
            let paths: Vec<&str> = self
                .conflicts
                .iter()
                .map(|c| c.path_display.as_str())
                .collect();
            return Some(
                RejectionError::new(
                    RejectionCode::RestoreExternalModified,
                    format!(
                        "refused to overwrite externally modified file(s): {}",
                        paths.join(", ")
                    ),
                )
                .with_detail(json!({
                    "conflicts": self.conflicts,
                    "unrestored_paths": self.unrestored_paths,
                    "partial_io_error": self.partial_io_error,
                })),
            );
        }
        if let Some(ref err) = self.partial_io_error {
            return Some(
                RejectionError::new(
                    RejectionCode::OperationUncertain,
                    format!("partial file restore stopped after I/O error: {err}"),
                )
                .with_detail(json!({
                    "restored_paths": self.restored_paths,
                    "unrestored_paths": self.unrestored_paths,
                    "partial_io_error": err,
                })),
            );
        }
        None
    }
}

/// 三向回退执行结果 / Result of executing a three-way revert.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RevertOutcome {
    pub session_id: SessionId,
    pub mode: RevertMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_checkpoint_id: Option<CheckpointId>,
    pub target_through_seq: u64,
    pub target_file_change_cut: u64,
    pub epoch_no: u64,
    pub epoch_id: EpochId,
    pub truncated_message_ids: Vec<MessageId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub squash_message: Option<Message>,
    pub active_messages: Vec<Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_report: Option<FileRestoreReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejection: Option<RejectionError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_checkpoint: Option<CheckpointEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tower_state: Option<TowerStateSnapshot>,
    pub persisted_events: Vec<(u64, PersistentEvent)>,
    pub operation_id: OperationId,
}

/// Read-only output from the same journal/snapshot checks used by a revert.
#[derive(Clone, Debug, Serialize)]
pub struct RevertPreview {
    pub target_through_seq: String,
    pub target_checkpoint_id: Option<CheckpointId>,
    pub target_file_change_cut: String,
    pub mode: RevertMode,
    pub context_messages_removed: usize,
    pub context_messages_restored: usize,
    pub paths: Vec<RevertPreviewPath>,
    pub conflicts: Vec<RevertPreviewConflict>,
    pub path_count: usize,
    pub conflict_count: usize,
    pub fingerprint: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct RevertPreviewPath {
    pub path: String,
    pub action: &'static str,
}

#[derive(Clone, Debug, Serialize)]
pub struct RevertPreviewConflict {
    pub path: String,
    pub code: RejectionCode,
    pub reason: String,
}

/// 存入 context.activated.context_spec_ref 的自描述上下文纪元快照 / Self-describing context epoch spec blob.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContextSpecPayload {
    pub epoch_no: u64,
    pub epoch_id: EpochId,
    pub reason: ContextActivationReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_layer3_text: Option<String>,
    #[serde(default)]
    pub core_ledger_summary: String,
    #[serde(default)]
    pub pinned_items: Vec<PinnedItem>,
    #[serde(default)]
    pub notes: Vec<LedgerNoteEntry>,
    #[serde(default)]
    pub hot_files: Vec<HotFileEntry>,
    #[serde(default)]
    pub chapter_cards: Vec<ChapterCard>,
    #[serde(default)]
    pub recent_skeletal_history: Vec<Message>,
    #[serde(default)]
    pub active_messages: Vec<Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rewound_to_checkpoint_id: Option<CheckpointId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_change_cut: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_start_checkpoint_id: Option<CheckpointId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_prefix_blake3: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_canonical_blake3: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_cache_activity_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_canonical_input_usage: Option<HandoffInputUsage>,
}

/// 检查点索引条目 / Checkpoint index entry kept in memory and reconstructed from events.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointEntry {
    pub checkpoint_id: CheckpointId,
    pub through_seq: u64,
    pub through_gseq: u64,
    pub epoch_no: u64,
    pub file_change_cut: u64,
    pub is_tx_start: bool,
    pub context_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_checkpoint_ref: Option<String>,
    #[serde(default)]
    pub has_applied_writes: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preflight_status: Option<PreflightCompileStatus>,
}

/// Resolve a sealed checkpoint to the native anchor and the sequence of its seal.
/// An anchorless squash refers back to its basis; its own seal is not the native cut.
pub fn sealed_checkpoint_native_ref(
    store: &Store,
    session: &str,
    checkpoint: &str,
) -> Option<(String, u64)> {
    let mut checkpoint = checkpoint.to_owned();
    let mut before = None;
    loop {
        let (anchor, seq, hash) = store.read_with(|c| {
            let row = c.query_row(
                "SELECT json_extract(payload_json,'$.backend_checkpoint_ref'), seq,
                        json_extract(payload_json,'$.context_hash')
                 FROM event WHERE stream_id=?1 AND type='checkpoint.sealed'
                   AND json_extract(payload_json,'$.checkpoint_id')=?2
                 ORDER BY seq DESC LIMIT 1",
                (session, &checkpoint),
                |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, u64>(1)?, r.get::<_, String>(2)?)),
            )?;
            let crossed_handoff = c.query_row(
                "SELECT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND seq>?2 AND (
                   type='context.bridge_handoff' OR (type='context.activated'
                     AND json_extract(payload_json,'$.reason')='skeletal_handoff'))) ",
                (session, row.1), |r| r.get::<_, bool>(0),
            )?;
            Ok((!crossed_handoff).then_some(row))
        }).ok().flatten()?;
        if before.is_some_and(|upper| seq >= upper) || checkpoint.starts_with("ckpt-handoff") {
            return None;
        }
        if let Some(anchor) = anchor.filter(|a| !a.trim().is_empty()) {
            return Some((anchor, seq));
        }
        if !checkpoint.starts_with("ckpt-squash") {
            return None;
        }
        let spec: ContextSpecPayload = serde_json::from_slice(&store.get_blob(&hash).ok()??).ok()?;
        if spec.reason != ContextActivationReason::RewindSquash {
            return None;
        }
        checkpoint = spec.rewound_to_checkpoint_id?.0;
        before = Some(seq);
    }
}

/// RPC 与 Actor 使用相同的显式/隐式折叠边界 / RPC and actor share explicit/implicit squash boundary selection.
pub fn resolve_squash_checkpoint(
    checkpoints: &[CheckpointEntry], tx_start: Option<&CheckpointId>, target: Option<&CheckpointId>,
) -> Result<Option<CheckpointEntry>, RuntimeError> {
    if let Some(id) = target {
        return checkpoints.iter().find(|cp| &cp.checkpoint_id == id).cloned().map(Some)
            .ok_or_else(|| RuntimeError::NotFound(format!("checkpoint: {}", id.0)));
    }
    Ok(tx_start.and_then(|id| checkpoints.iter().find(|cp| &cp.checkpoint_id == id)).cloned()
        .or_else(|| checkpoints.iter().rev().find(|cp| ["ckpt-squash", "ckpt-handoff", "ckpt-revert"].iter()
            .any(|prefix| cp.checkpoint_id.0.starts_with(prefix))).cloned()))
}

/// 在线与事件重放共用的检查点索引更新 / Shared checkpoint index updates for live actors and replay.
pub fn apply_checkpoint_sealed(
    checkpoints: &mut Vec<CheckpointEntry>,
    active_checkpoint: &mut Option<CheckpointEntry>,
    tx_start_checkpoint: &mut Option<CheckpointEntry>,
    entry: CheckpointEntry,
) {
    if let Some(existing) = checkpoints
        .iter_mut()
        .find(|c| c.checkpoint_id == entry.checkpoint_id)
    {
        *existing = entry.clone();
    } else {
        checkpoints.push(entry.clone());
    }
    *active_checkpoint = Some(entry.clone());
    if entry.is_tx_start {
        *tx_start_checkpoint = Some(entry);
    }
}

/// 从事件流重建的文件变更状态 / Reconstructed file change tracking entry from event log.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChangeReplayState {
    pub change_id: ChangeId,
    pub workspace_id: WorkspaceId,
    pub path_key: String,
    pub phase: FileChangePhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_blake3: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_blake3: Option<String>,
    pub last_seq: u64,
}

/// 从事件与 Blob 完全重建的会话上下文状态 / Full session context state rebuilt purely from events & blobs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReconstructedSessionContext {
    pub session_id: SessionId,
    pub last_seq: u64,
    #[serde(default)]
    pub completed_turns: u64,
    pub tower_state: TowerStateSnapshot,
    pub window_messages: Vec<Message>,
    pub checkpoints: Vec<CheckpointEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_checkpoint_id: Option<CheckpointId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_start_checkpoint_id: Option<CheckpointId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_cache_activity_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_canonical_input_usage: Option<HandoffInputUsage>,
    pub file_changes: Vec<FileChangeReplayState>,
}

/// Store 级 Rewind-Squash 执行请求 / Store-backed Rewind-Squash execution request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoreRewindSquashRequest {
    pub session_id: SessionId,
    pub squash_input: RewindSquashInput,
    pub tower_state: TowerStateSnapshot,
    pub file_change_cut: u64,
    #[serde(default)]
    pub rebuild_layer3: bool,
    #[serde(default)]
    pub features: HarnessFeatures,
}

/// Store 级 Rewind-Squash 执行结果 / Result of Store-backed Rewind-Squash execution.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoreRewindSquashOutcome {
    pub outcome: SquashOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_checkpoint_id: Option<CheckpointId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_checkpoint: Option<CheckpointEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_tower_state: Option<TowerStateSnapshot>,
    pub persisted_events: Vec<(u64, PersistentEvent)>,
}

/// Store 级抽骨换窗结果 / Result of Store-backed skeletal handoff execution.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoreHandoffOutcome {
    pub handoff: SkeletalHandoffResult,
    pub sealed_checkpoint_id: CheckpointId,
    pub sealed_checkpoint: CheckpointEntry,
    pub persisted_events: Vec<(u64, PersistentEvent)>,
}

/// Pin 切换执行结果 / Result of toggling a permanent Pin.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PinToggleOutcome {
    pub session_id: SessionId,
    pub target_kind: PinTargetKind,
    pub target_id: String,
    pub pinned: bool,
    pub changed: bool,
    pub seq: u64,
    pub persisted_events: Vec<(u64, PersistentEvent)>,
}

/// 回合提交单写事务载荷 / Single-write-tx turn commit payload.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoreTurnCommitRequest {
    pub session_id: SessionId,
    pub run_id: RunId,
    pub messages: Vec<Message>,
    #[serde(default)]
    pub prior_window_messages: Vec<Message>,
    pub extracted_notes: Vec<LedgerNoteEntry>,
    pub checkpoint_id: CheckpointId,
    pub is_tx_start: bool,
    pub has_applied_writes: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preflight_status: Option<PreflightCompileStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark_tx_start_checkpoint_id: Option<CheckpointId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_cache_activity_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_canonical_input_usage: Option<HandoffInputUsage>,
    pub tower_state: TowerStateSnapshot,
    pub context_hash: String,
    pub at_ms: i64,
}

/// 回合提交单写事务结果 / Result of committing a turn to Store.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TurnCommitOutcome {
    pub(crate) job_wakes_resumed: bool,
    pub final_seq: u64,
    pub checkpoint: CheckpointEntry,
    pub persisted_events: Vec<(u64, PersistentEvent)>,
}

/// 目标微事务的真实文件变更与预检审计状态 / Real applied-writes & batch preflight audit for a micro-tx.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxAuditStatus {
    pub has_applied_file_writes: bool,
    pub preflight_status: PreflightGateStatus,
}

/// 恢复写入/删除及提交阶段的钩子（供同步竞态、中途 I/O 故障及事务失败补偿测试使用）。
/// Pre-apply & commit barrier hook for deterministic race, partial-I/O, and tx-failure compensation testing.
pub trait RestoreApplyHook: Send + Sync + 'static {
    fn before_apply(&self, abs_path: &Path) -> Result<(), std::io::Error>;

    fn before_store_commit(&self) -> Result<(), StoreError> {
        Ok(())
    }

    /// Test barrier after the transaction commits but before the completed intent is removed.
    fn after_store_commit(&self) {}

    fn before_compensate(&self, _abs_path: &Path) -> Result<(), std::io::Error> {
        Ok(())
    }
}

#[derive(Clone)]
struct PreparedFileRestore {
    change_ids: Vec<ChangeId>,
    path_display: String,
    path_key: String,
    abs_path: PathBuf,
    before_exists: bool,
    before_bytes: Option<Vec<u8>>,
    before_blake3: Option<String>,
    sampled_disk_blake3: Option<String>,
    sampled_disk_bytes: Option<Arc<[u8]>>,
    last_change_id: ChangeId,
}

#[derive(Clone)]
struct PlannedFileRestore {
    change_ids: Vec<ChangeId>,
    path_display: String,
    path_key: String,
    abs_path: PathBuf,
    before_exists: bool,
    before_bytes: Option<Vec<u8>>,
    before_blake3: Option<String>,
    last_after_blake3: Option<String>,
    pre_revert_disk_bytes: Option<Arc<[u8]>>,
    restored_disk_blake3: Option<String>,
    last_change_id: ChangeId,
}

// The event holds the commit state and pins snapshots without advancing a session's
// expected_seq. Keep paths in private store metadata, not in replayable event payloads.
const REWIND_JOURNAL: &str = "@rewind-recovery";
const REWIND_PENDING: &str = "rewind.intent.pending";
const REWIND_COMPLETE: &str = "rewind.intent.completed";
const REWIND_CONFLICT: &str = "rewind.intent.conflict";

fn rewind_intent_key(id: &str) -> String {
    format!("rewind_intent:{id}")
}

#[derive(Serialize, Deserialize)]
struct RewindIntent {
    session_id: SessionId,
    workspace_root: PathBuf,
    files: Vec<RewindIntentFile>,
    conflicts: Vec<RewindRecoveryConflict>,
}

#[derive(Serialize, Deserialize)]
struct RewindIntentFile {
    path: PathBuf,
    // The blob key is also the BLAKE3 of the pre-revert file. None means absent.
    original_blob: Option<String>,
    reverted_hash: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct RewindRecoveryConflict {
    path: PathBuf,
    reason: String,
}

fn persist_rewind_intent(
    store: &Store,
    session_id: &SessionId,
    workspace_root: &Path,
    prepared: &[PreparedFileRestore],
    now: i64,
) -> Result<Option<String>, RuntimeError> {
    let entries: Vec<_> = prepared.iter().filter_map(|file| {
        let reverted_hash = file.before_bytes.as_ref().and(file.before_blake3.as_ref());
        (file.sampled_disk_blake3.as_ref() != reverted_hash).then(|| (
            RewindIntentFile {
                path: file.abs_path.clone(),
                original_blob: file.sampled_disk_blake3.clone(),
                reverted_hash: reverted_hash.cloned(),
            },
            file.sampled_disk_bytes.clone(),
        ))
    }).collect();
    if entries.is_empty() {
        return Ok(None);
    }
    let workspace_root = workspace_root.canonicalize()?;
    let session_id = session_id.clone();
    let id = next_uid("ev-rewind-intent");
    Ok(Some(store.write_with_snapshot_blobs(move |tx, put_snapshot| {
        // Don't let a second rewind overlap one that may still need compensation.
        let pending: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND type=?2)",
            (REWIND_JOURNAL, REWIND_PENDING), |row| row.get(0),
        )?;
        if pending {
            return Err(StoreError::InvalidArgument("a previous file rewind still needs recovery".into()));
        }
        let mut intent = RewindIntent { session_id, workspace_root, files: Vec::new(), conflicts: Vec::new() };
        let mut hashes = BTreeSet::new();
        for (file, bytes) in entries {
            if let Some(bytes) = bytes {
                let hash = file.original_blob.as_deref().expect("sampled file hash");
                if hashes.insert(hash.to_owned()) && put_snapshot(&bytes)?.blake3 != hash {
                    return Err(StoreError::InvalidArgument("rewind snapshot does not match sampled hash".into()));
                }
            }
            intent.files.push(file);
        }
        tx.execute("INSERT OR IGNORE INTO stream(id,kind) VALUES (?1,'session')", [REWIND_JOURNAL])?;
        tx.execute("UPDATE stream SET last_seq=last_seq+1 WHERE id=?1", [REWIND_JOURNAL])?;
        tx.execute(
            "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
             SELECT ?1,id,last_seq,?2,1,?3,'{}' FROM stream WHERE id=?4",
            (&id, REWIND_PENDING, now, REWIND_JOURNAL),
        )?;
        tx.execute(
            "INSERT INTO meta(key,value_json) VALUES (?1,?2)",
            (rewind_intent_key(&id), serde_json::to_string(&intent)?),
        )?;
        for hash in hashes {
            tx.execute(
                "INSERT INTO event_blob(event_id,blob_hash,purpose) VALUES (?1,?2,'rewind-original')",
                (&id, &hash),
            )?;
        }
        Ok(id)
    })?))
}

fn clear_rewind_intent(store: &Store, id: &str, kind: &'static str) -> Result<(), StoreError> {
    let id = id.to_owned();
    store.write_with(move |tx, _| {
        tx.execute(
            "DELETE FROM event_blob WHERE event_id IN (SELECT event_id FROM event WHERE event_id=?1 AND type=?2)",
            (&id, kind),
        )?;
        if tx.execute("DELETE FROM event WHERE event_id=?1 AND type=?2", (&id, kind))? == 1 {
            tx.execute("DELETE FROM meta WHERE key=?1", [rewind_intent_key(&id)])?;
        }
        Ok(())
    })
}

// A conflict is terminal for this file; an I/O or snapshot failure is retried on the next startup.
fn recover_rewind_file(
    store: &Store,
    root: &Path,
    file: &RewindIntentFile,
) -> Result<Option<String>, RuntimeError> {
    let path = &file.path;
    let Some(path_text) = path.to_str() else {
        return Ok(Some("rewind target path is not UTF-8".into()));
    };
    match resolve_workspace_path(root, path_text) {
        Ok(resolved) if resolved.abs == *path => {}
        Ok(_) => return Ok(Some("rewind target now resolves to a different path".into())),
        Err(ToolsError::Io(err)) => return Err(err.into()),
        Err(err) => return Ok(Some(format!("unsafe rewind target: {err}"))),
    }
    let lock = file_write_lock(path)?;
    let guard = lock.lock().unwrap_or_else(|err| err.into_inner());
    let current = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && !is_reparse_or_symlink(&meta) => {
            Some(blake3::hash(&fs::read(path)?).to_hex().to_string())
        }
        Ok(_) => return Ok(Some("rewind target is no longer a regular file".into())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err.into()),
    };
    if current == file.original_blob {
        return Ok(None);
    }
    if current != file.reverted_hash {
        return Ok(Some(format!(
            "file changed after rewind: found {current:?}, expected {:?} or {:?}",
            file.original_blob, file.reverted_hash,
        )));
    }
    if let Some(hash) = &file.original_blob {
        drop(guard); // The write helper locks again and repeats the CAS right before rename.
        if file.reverted_hash.is_none() && !path.parent().is_some_and(Path::is_dir) {
            return Ok(Some("rewind target's parent directory disappeared".into()));
        }
        let bytes = store.get_blob(hash)?.ok_or_else(|| RuntimeError::NotFound(format!("rewind snapshot {hash}")))?;
        if blake3::hash(&bytes).to_hex().as_str() != hash {
            return Err(RuntimeError::Io(format!("rewind snapshot {hash} failed BLAKE3 verification")));
        }
        match atomic_write_bytes_cas(path, file.reverted_hash.as_deref(), &bytes) {
            Ok(()) => {}
            Err(err) if err.rejection_code() == Some(RejectionCode::StaleRevision) => {
                return Ok(Some(format!("rewind CAS conflict: {err}")));
            }
            Err(err) => return Err(err.into()),
        }
    } else {
        // Keep the hash check and delete under the same in-process path lock.
        atomic_remove_file(path)?;
    }
    Ok(None)
}

/// Run on cold startup, before sessions and workspace writers are resumed.
pub fn recover_interrupted_reverts(store: &Store) -> Result<(), StoreError> {
    let intents = store.read_with(|conn| {
        let mut stmt = conn.prepare(
            "SELECT e.event_id,e.type,m.value_json FROM event e
             LEFT JOIN meta m ON m.key='rewind_intent:'||e.event_id
             WHERE e.stream_id=?1 AND e.type IN (?2,?3) ORDER BY e.seq DESC",
        )?;
        let rows = stmt.query_map((REWIND_JOURNAL, REWIND_PENDING, REWIND_COMPLETE), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?))
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    })?;
    for (id, kind, payload) in intents {
        if kind == REWIND_COMPLETE {
            clear_rewind_intent(store, &id, REWIND_COMPLETE)?;
            continue;
        }
        let payload = payload.ok_or_else(|| StoreError::NotFound {
            entity: "rewind intent metadata",
            id: id.clone(),
        })?;
        let mut intent: RewindIntent = serde_json::from_str(&payload)?;
        let mut retry = Vec::new();
        for file in std::mem::take(&mut intent.files).into_iter().rev() {
            match recover_rewind_file(store, &intent.workspace_root, &file) {
                Ok(None) => {}
                Ok(Some(reason)) => {
                    tracing::warn!(intent_id = %id, session_id = %intent.session_id, path = %file.path.display(), %reason, "rewind recovery conflict");
                    intent.conflicts.push(RewindRecoveryConflict { path: file.path, reason });
                }
                Err(err) => {
                    tracing::warn!(intent_id = %id, path = %file.path.display(), %err, "rewind recovery will retry on next startup");
                    retry.push(file);
                }
            }
        }
        if retry.is_empty() && intent.conflicts.is_empty() {
            clear_rewind_intent(store, &id, REWIND_PENDING)?;
        } else {
            retry.reverse();
            intent.files = retry;
            let next_kind = if intent.files.is_empty() { REWIND_CONFLICT } else { REWIND_PENDING };
            let payload = serde_json::to_string(&intent)?;
            store.write_with(move |tx, _| {
                if tx.execute("UPDATE event SET type=?1 WHERE event_id=?2 AND type=?3",
                    (next_kind, &id, REWIND_PENDING))? == 1 {
                    tx.execute("UPDATE meta SET value_json=?1 WHERE key=?2", (&payload, rewind_intent_key(&id)))?;
                    if next_kind == REWIND_CONFLICT {
                        tx.execute("DELETE FROM event_blob WHERE event_id=?1", [&id])?;
                    }
                }
                Ok(())
            })?;
        }
    }
    Ok(())
}

#[derive(Clone)]
struct ResolvedTargetInfo {
    checkpoint_id: Option<CheckpointId>,
    through_seq: u64,
    through_gseq: Option<u64>,
    file_change_cut: u64,
    workspace_id: WorkspaceId,
}

fn write_external_blob_file(
    root_dir: &Path,
    b_ref: &BlobRef,
    bytes: &[u8],
) -> Result<(String, Option<PathBuf>), StoreError> {
    let relpath = format!("blobs/{}", b_ref.blake3);
    let blobs_dir = root_dir.join("blobs");
    fs::create_dir_all(&blobs_dir)?;
    let final_path = root_dir.join(&relpath);
    if final_path.exists() {
        return Ok((relpath, None));
    }
    let pid = std::process::id();
    let seq = ID_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = blobs_dir.join(format!(".tmp-{}-{pid}-{seq}", b_ref.blake3));
    let res = (|| -> Result<(), StoreError> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        match fs::rename(&tmp_path, &final_path) {
            Ok(()) => Ok(()),
            Err(_) if final_path.exists() => {
                let _ = fs::remove_file(&tmp_path);
                Ok(())
            }
            Err(e) => Err(StoreError::Io(e)),
        }
    })();
    if let Err(err) = res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok((relpath, Some(final_path)))
}

macro_rules! insert_blob_in_tx {
    ($tx:expr, $root_dir:expr, $bytes:expr, $media_type:expr, $now_ms:expr) => {{
        let bytes_ref: &[u8] = $bytes;
        let b_ref = BlobRef::from_bytes(bytes_ref, $media_type);
        if bytes_ref.len() <= INLINE_BLOB_THRESHOLD {
            $tx.execute(
                "INSERT OR IGNORE INTO blob (
                    hash, rev_short, byte_len, media_type, storage, inline_data, relpath, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, 'inline', ?5, NULL, ?6)",
                (
                    b_ref.blake3.as_str(),
                    b_ref.rev_short.as_str(),
                    b_ref.bytes as i64,
                    b_ref.media_type.as_str(),
                    bytes_ref,
                    $now_ms,
                ),
            )?;
        } else {
            let (relpath, _created) = write_external_blob_file($root_dir, &b_ref, bytes_ref)?;
            $tx.execute(
                "INSERT OR IGNORE INTO blob (
                    hash, rev_short, byte_len, media_type, storage, inline_data, relpath, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, 'file', NULL, ?5, ?6)",
                (
                    b_ref.blake3.as_str(),
                    b_ref.rev_short.as_str(),
                    b_ref.bytes as i64,
                    b_ref.media_type.as_str(),
                    relpath.as_str(),
                    $now_ms,
                ),
            )?;
        }
        Ok::<BlobRef, StoreError>(b_ref)
    }};
}

#[allow(clippy::too_many_arguments)]
fn build_context_spec_payload(
    state: &TowerStateSnapshot,
    reason: ContextActivationReason,
    active_messages: Vec<Message>,
    rewound_to_checkpoint_id: Option<CheckpointId>,
    through_seq: Option<u64>,
    file_change_cut: Option<u64>,
    tx_start_checkpoint_id: Option<CheckpointId>,
    last_cache_activity_ms: Option<i64>,
    last_canonical_input_usage: Option<HandoffInputUsage>,
) -> ContextSpecPayload {
    ContextSpecPayload {
        epoch_no: state.epoch_no,
        epoch_id: state.epoch_id.clone(),
        reason,
        sealed_layer3_text: state.sealed_layer3_text.clone(),
        core_ledger_summary: state.core_ledger_summary.clone(),
        pinned_items: state.pinned_items.clone(),
        notes: state.notes.clone(),
        hot_files: state.hot_files.clone(),
        chapter_cards: state.chapter_cards.clone(),
        recent_skeletal_history: state.recent_skeletal_history.clone(),
        active_messages,
        rewound_to_checkpoint_id,
        through_seq,
        file_change_cut,
        tx_start_checkpoint_id,
        last_prefix_blake3: state.last_prefix_blake3.clone(),
        last_canonical_blake3: state.last_canonical_blake3.clone(),
        last_cache_activity_ms,
        last_canonical_input_usage,
    }
}

macro_rules! append_persistent_event_in_tx {
    ($tx:expr, $stream_id:expr, $seq:expr, $event_id:expr, $at_ms:expr, $op_id:expr, $run_id:expr, $ev:expr) => {{
        let val = serde_json::to_value(&$ev)?;
        let ev_type = val
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| StoreError::InvalidArgument("missing event type tag".to_string()))?
            .to_string();
        let data_val = val.get("data").cloned().unwrap_or(Value::Null);
        let payload_str = serde_json::to_string(&data_val)?;
        $tx.execute(
            "INSERT INTO event (
                event_id, stream_id, seq, type, event_version, at_ms,
                operation_id, run_id, payload_json
             ) VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?7, ?8)",
            (
                $event_id,
                $stream_id,
                $seq as i64,
                ev_type.as_str(),
                $at_ms,
                $op_id,
                $run_id,
                payload_str.as_str(),
            ),
        )?;
        Ok::<u64, StoreError>($tx.last_insert_rowid() as u64)
    }};
}

fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

fn resolve_target_from_store(
    store: &Store,
    session_id: &SessionId,
    target: &RevertTarget,
) -> Result<ResolvedTargetInfo, RuntimeError> {
    let sid = session_id.0.clone();
    let target_cloned = target.clone();
    store
        .read_with(move |conn| {
            let snapshot = conn.unchecked_transaction()?;
            let conn = &*snapshot;
            let mut sess_stmt = conn.prepare(
                "SELECT s.workspace_id, st.last_seq
                 FROM session s
                 JOIN stream st ON st.id = s.id
                 WHERE s.id = ?1",
            )?;
            let mut sess_rows = sess_stmt.query((sid.as_str(),))?;
            let Some(sess_row) = sess_rows.next()? else {
                return Err(StoreError::NotFound {
                    entity: "session",
                    id: sid,
                });
            };
            let workspace_id = WorkspaceId::new(sess_row.get::<_, String>(0)?);
            let last_seq = sess_row.get::<_, i64>(1)? as u64;
            drop(sess_rows);
            drop(sess_stmt);

            match target_cloned {
                RevertTarget::Checkpoint(cp_id) => {
                    let mut stmt = conn.prepare(
                        "SELECT through_seq, file_change_cut, through_gseq
                         FROM checkpoint
                         WHERE id = ?1 AND session_id = ?2",
                    )?;
                    let mut rows = stmt.query((cp_id.as_str(), sid.as_str()))?;
                    let Some(row) = rows.next()? else {
                        return Err(StoreError::NotFound {
                            entity: "checkpoint",
                            id: cp_id.0,
                        });
                    };
                    Ok(ResolvedTargetInfo {
                        checkpoint_id: Some(cp_id),
                        through_seq: row.get::<_, i64>(0)? as u64,
                        file_change_cut: row.get::<_, i64>(1)? as u64,
                        through_gseq: Some(row.get::<_, i64>(2)? as u64),
                        workspace_id,
                    })
                }
                RevertTarget::Seq(target_seq) => {
                    if target_seq > last_seq {
                        return Err(StoreError::InvalidArgument(format!(
                            "target seq {target_seq} exceeds stream last_seq {last_seq}"
                        )));
                    }
                    let mut cp_stmt = conn.prepare(
                        "SELECT id, through_seq, file_change_cut, through_gseq
                         FROM checkpoint
                         WHERE session_id = ?1 AND through_seq = ?2
                         ORDER BY through_gseq DESC
                         LIMIT 1",
                    )?;
                    let mut cp_rows = cp_stmt.query((sid.as_str(), target_seq as i64))?;
                    if let Some(row) = cp_rows.next()? {
                        return Ok(ResolvedTargetInfo {
                            checkpoint_id: Some(CheckpointId(row.get::<_, String>(0)?)),
                            through_seq: row.get::<_, i64>(1)? as u64,
                            file_change_cut: row.get::<_, i64>(2)? as u64,
                            through_gseq: Some(row.get::<_, i64>(3)? as u64),
                            workspace_id,
                        });
                    }
                    drop(cp_rows);
                    drop(cp_stmt);

                    let cut_gseq = harness_store::part_compaction::gseq_at_seq(conn, sid.as_str(), target_seq)?;
                    Ok(ResolvedTargetInfo {
                        checkpoint_id: None,
                        through_seq: target_seq,
                        file_change_cut: cut_gseq,
                        through_gseq: Some(cut_gseq),
                        workspace_id,
                    })
                }
                RevertTarget::Turn(turn_no) => {
                    if turn_no == 0 {
                        return Ok(ResolvedTargetInfo {
                            checkpoint_id: None,
                            through_seq: 0,
                            file_change_cut: 0,
                            through_gseq: Some(0),
                            workspace_id,
                        });
                    }
                    let mut turn_stmt = conn.prepare(
                        "SELECT seq, gseq
                         FROM event
                         WHERE stream_id = ?1 AND type = 'run.finished'
                         ORDER BY seq ASC",
                    )?;
                    let mut rows = turn_stmt.query((sid.as_str(),))?;
                    let mut cuts: Vec<(u64, u64)> = Vec::new();
                    while let Some(r) = rows.next()? {
                        cuts.push((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64));
                    }
                    drop(rows);
                    drop(turn_stmt);

                    let idx = (turn_no as usize) - 1;
                    let Some(&(through_seq, cut_gseq)) = cuts.get(idx) else {
                        return Err(StoreError::NotFound {
                            entity: "turn",
                            id: turn_no.to_string(),
                        });
                    };

                    // 注意：目前没有生产调用方构造 Turn 目标（session.revert 只用 Seq/Checkpoint）。
                    // 这里取 through_seq >= 回合结束 的第一个检查点；若该回合结束后没建检查点，
                    // 会拿到后面回合的，文件切点随之偏后。接入前先确认检查点相对 run.finished 的位置并补测试。
                    // No production caller builds a Turn target yet. This picks the first checkpoint at or after
                    // the turn's end, which may belong to a later turn; verify and test before wiring it up.
                    let mut cp_stmt = conn.prepare(
                        "SELECT id, file_change_cut, through_gseq
                         FROM checkpoint
                         WHERE session_id = ?1 AND through_seq >= ?2
                         ORDER BY through_seq ASC, through_gseq ASC
                         LIMIT 1",
                    )?;
                    let mut cp_rows = cp_stmt.query((sid.as_str(), through_seq as i64))?;
                    if let Some(cp) = cp_rows.next()? {
                        let cp_id = CheckpointId(cp.get::<_, String>(0)?);
                        let cp_cut = cp.get::<_, i64>(1)? as u64;
                        let cp_gseq = cp.get::<_, i64>(2)? as u64;
                        return Ok(ResolvedTargetInfo {
                            checkpoint_id: Some(cp_id),
                            through_seq,
                            file_change_cut: cp_cut.max(cut_gseq),
                            through_gseq: Some(cp_gseq.max(cut_gseq)),
                            workspace_id,
                        });
                    }

                    Ok(ResolvedTargetInfo {
                        checkpoint_id: None,
                        through_seq,
                        file_change_cut: cut_gseq,
                        through_gseq: Some(cut_gseq),
                        workspace_id,
                    })
                }
            }
        })
        .map_err(RuntimeError::from)
}

// The prepared event identifies the writer. Ultra leads can own writable members
// whose writes never enter the root or lead stream. Follow durable session ancestry
// (not live jobs), stay in the workspace, and keep legacy global journal entries.
// Reuse the scope for both rewind candidates and forward-checkpoint protection.
// Materialize the workspace children so SQLite can index parents for the recursive join.
const REWIND_FILE_SOURCES: &str = "
    WITH RECURSIVE workspace_children(id, parent_id) AS MATERIALIZED (
        SELECT id, parent_session_id FROM session WHERE workspace_id = ?1 AND parent_session_id IS NOT NULL
    ), rewind_session_tree(id) AS (
        SELECT id FROM session WHERE id = ?3 AND workspace_id = ?1
        UNION
        SELECT child.id FROM workspace_children child
        JOIN rewind_session_tree parent ON child.parent_id = parent.id
    ), rewind_file_sources(id) AS (
        SELECT id FROM rewind_session_tree
        UNION ALL SELECT 'global'
    )";

fn query_file_changes_after_cut(
    store: &Store,
    workspace_id: &WorkspaceId,
    session_id: &SessionId,
    file_change_cut: u64,
) -> Result<Vec<FileChangeRecord>, RuntimeError> {
    let ws = workspace_id.0.clone();
    let sid = session_id.0.clone();
    store
        .read_with(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "{REWIND_FILE_SOURCES}
                 SELECT fc.id, fc.workspace_id, fc.call_id, fc.source_checkpoint_id,
                        fc.path_display, fc.path_key, fc.operation,
                        fc.before_exists, fc.before_blob_hash, fc.before_blake3,
                        fc.after_exists, fc.after_blob_hash, fc.after_blake3,
                        fc.phase, fc.prepared_gseq, fc.completed_gseq
                 FROM file_change fc
                 JOIN event e ON e.gseq = fc.prepared_gseq
                 WHERE fc.workspace_id = ?1
                   AND fc.phase != 'restored'
                   AND fc.checkpoint_gseq > ?2
                   AND e.stream_id IN (SELECT id FROM rewind_file_sources)
                 ORDER BY fc.prepared_gseq ASC, fc.id ASC",
            ))?;
            let mut rows = stmt.query((ws.as_str(), file_change_cut as i64, sid.as_str()))?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push(FileChangeRecord {
                    id: ChangeId::new(row.get::<_, String>(0)?),
                    workspace_id: WorkspaceId::new(row.get::<_, String>(1)?),
                    call_id: row.get::<_, Option<String>>(2)?.map(CallId::new),
                    source_checkpoint_id: row
                        .get::<_, Option<String>>(3)?
                        .map(CheckpointId::new),
                    path_display: row.get(4)?,
                    path_key: row.get(5)?,
                    operation: row.get(6)?,
                    before_exists: row.get::<_, i64>(7)? != 0,
                    before_blob_hash: row.get(8)?,
                    before_blake3: row.get(9)?,
                    after_exists: row.get::<_, i64>(10)? != 0,
                    after_blob_hash: row.get(11)?,
                    after_blake3: row.get(12)?,
                    phase: row.get(13)?,
                    prepared_gseq: row.get::<_, i64>(14)? as u64,
                    completed_gseq: row.get::<_, Option<i64>>(15)?.map(|v| v as u64),
                });
            }
            Ok(out)
        })
        .map_err(RuntimeError::from)
}

fn prepare_file_restores(
    store: &Store,
    workspace_root: &Path,
    records: &[FileChangeRecord],
) -> Result<(Vec<PreparedFileRestore>, Vec<FileRestoreConflict>), RuntimeError> {
    // 按 path_key 分组（BTreeMap 保证确定性顺序），保留各组时间正序 [oldest..newest]。
    let mut groups: BTreeMap<String, Vec<FileChangeRecord>> = BTreeMap::new();
    let mut non_applied: BTreeMap<String, Vec<FileChangeRecord>> = BTreeMap::new();

    for rec in records {
        if rec.phase == "applied" {
            groups.entry(rec.path_key.clone()).or_default().push(rec.clone());
        } else {
            non_applied
                .entry(rec.path_key.clone())
                .or_default()
                .push(rec.clone());
        }
    }

    let mut conflicts: Vec<FileRestoreConflict> = Vec::new();
    let mut blocked_keys: BTreeSet<String> = BTreeSet::new();

    for (path_key, recs) in &non_applied {
        blocked_keys.insert(path_key.clone());
        let last = &recs[recs.len() - 1];
        conflicts.push(FileRestoreConflict {
            change_id: last.id.clone(),
            path_display: last.path_display.clone(),
            path_key: path_key.clone(),
            expected_after_blake3: last.after_blake3.clone(),
            actual_disk_blake3: None,
            reason: format!(
                "file_change '{}' is in phase '{}' (not applied); refusing blind overwrite",
                last.id, last.phase
            ),
            code: if last.phase == "uncertain" {
                RejectionCode::OperationUncertain
            } else {
                RejectionCode::RestoreExternalModified
            },
        });
    }

    let mut prepared: Vec<PreparedFileRestore> = Vec::new();

    for (path_key, mut group) in groups {
        if blocked_keys.contains(&path_key) {
            continue;
        }
        group.sort_by(|a, b| a.prepared_gseq.cmp(&b.prepared_gseq).then_with(|| a.id.cmp(&b.id)));
        let first = &group[0];
        let last = &group[group.len() - 1];
        if let Some(pair) = group.windows(2).find(|pair| {
            pair[0].after_exists != pair[1].before_exists || pair[0].after_blake3 != pair[1].before_blake3
        }) {
            conflicts.push(FileRestoreConflict {
                change_id: last.id.clone(),
                path_display: last.path_display.clone(),
                path_key,
                expected_after_blake3: last.after_blake3.clone(),
                actual_disk_blake3: None,
                reason: format!("discontinuous file change journal between {} and {}; refusing overwrite", pair[0].id, pair[1].id),
                code: RejectionCode::RestoreExternalModified,
            });
            continue;
        }

        let wp = match resolve_workspace_path(workspace_root, &last.path_display) {
            Ok(wp) => wp,
            Err(err) => {
                conflicts.push(FileRestoreConflict {
                    change_id: last.id.clone(),
                    path_display: last.path_display.clone(),
                    path_key,
                    expected_after_blake3: last.after_blake3.clone(),
                    actual_disk_blake3: None,
                    reason: format!("unsafe or unresolvable restore path: {err}"),
                    code: RejectionCode::RestoreExternalModified,
                });
                continue;
            }
        };

        // 对目标磁盘文件执行只读预检与外部修改冲突检测，并采样回退前原内容供事务失败时进程内 CAS 补偿。
        let disk_check: Result<Option<(String, Vec<u8>)>, String> = match fs::symlink_metadata(&wp.abs) {
            Ok(meta) => {
                if is_reparse_or_symlink(&meta) {
                    Err("target on disk was replaced by a symlink or reparse point".to_string())
                } else if meta.is_dir() {
                    Err("target on disk was replaced by a directory".to_string())
                } else if !meta.is_file() {
                    Err("target on disk is not a regular file".to_string())
                } else {
                    match fs::read(&wp.abs) {
                        Ok(bytes) => {
                            let h = blake3::hash(&bytes).to_hex().to_string();
                            Ok(Some((h, bytes)))
                        }
                        Err(e) => Err(format!("failed to read disk file: {e}")),
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("failed to inspect disk metadata: {e}")),
        };

        let (sampled_disk_blake3, sampled_disk_bytes) = match disk_check {
            Err(reason) => {
                conflicts.push(FileRestoreConflict {
                    change_id: last.id.clone(),
                    path_display: last.path_display.clone(),
                    path_key,
                    expected_after_blake3: last.after_blake3.clone(),
                    actual_disk_blake3: None,
                    reason,
                    code: RejectionCode::RestoreExternalModified,
                });
                continue;
            }
            Ok(Some((actual_hash, actual_bytes))) => {
                if !last.after_exists {
                    conflicts.push(FileRestoreConflict {
                        change_id: last.id.clone(),
                        path_display: last.path_display.clone(),
                        path_key,
                        expected_after_blake3: None,
                        actual_disk_blake3: Some(actual_hash),
                        reason: "file was deleted by agent but recreated externally on disk"
                            .to_string(),
                        code: RejectionCode::RestoreExternalModified,
                    });
                    continue;
                }
                if last.after_blake3.as_deref() != Some(actual_hash.as_str()) {
                    conflicts.push(FileRestoreConflict {
                        change_id: last.id.clone(),
                        path_display: last.path_display.clone(),
                        path_key,
                        expected_after_blake3: last.after_blake3.clone(),
                        actual_disk_blake3: Some(actual_hash),
                        reason: "external modification detected: disk BLAKE3 differs from recorded after_blake3".to_string(),
                        code: RejectionCode::RestoreExternalModified,
                    });
                    continue;
                }
                (Some(actual_hash), Some(Arc::from(actual_bytes)))
            }
            Ok(None) => {
                if last.after_exists {
                    conflicts.push(FileRestoreConflict {
                        change_id: last.id.clone(),
                        path_display: last.path_display.clone(),
                        path_key,
                        expected_after_blake3: last.after_blake3.clone(),
                        actual_disk_blake3: None,
                        reason: "external deletion detected: expected file on disk is missing"
                            .to_string(),
                        code: RejectionCode::RestoreExternalModified,
                    });
                    continue;
                }
                (None, None)
            }
        };

        // 动盘之前先把所有前置快照 Blob 加载并完成 BLAKE3 完整性校验；任一失败则零盘改动返回 Err。
        let before_bytes = if first.before_exists {
            let hash = first.before_blob_hash.as_deref().ok_or_else(|| {
                RuntimeError::InvalidArgument(format!(
                    "file_change '{}' missing before_blob_hash",
                    first.id
                ))
            })?;
            let bytes = store.get_blob(hash)?.ok_or_else(|| {
                RuntimeError::NotFound(format!("missing pre-write snapshot blob '{hash}'"))
            })?;
            let actual_blob_hash = blake3::hash(&bytes).to_hex().to_string();
            if Some(actual_blob_hash.as_str()) != first.before_blake3.as_deref() {
                return Err(RuntimeError::InvalidArgument(format!(
                    "snapshot blob '{hash}' corrupted (got {actual_blob_hash})"
                )));
            }
            Some(bytes)
        } else {
            None
        };

        prepared.push(PreparedFileRestore {
            change_ids: group.iter().map(|r| r.id.clone()).collect(),
            path_display: last.path_display.clone(),
            path_key,
            abs_path: wp.abs,
            before_exists: first.before_exists,
            before_bytes,
            before_blake3: first.before_blake3.clone(),
            sampled_disk_blake3,
            sampled_disk_bytes,
            last_change_id: last.id.clone(),
        });
    }

    Ok((prepared, conflicts))
}

fn apply_prepared_file_restores(
    prepared: Vec<PreparedFileRestore>,
    mut conflicts: Vec<FileRestoreConflict>,
    hook: Option<&dyn RestoreApplyHook>,
) -> (Vec<PlannedFileRestore>, FileRestoreReport) {
    let mut planned: Vec<PlannedFileRestore> = Vec::new();
    let mut restored_paths: Vec<String> = Vec::new();
    let mut restored_change_ids: Vec<ChangeId> = Vec::new();
    let mut unrestored_paths: Vec<String> = Vec::new();
    let mut partial_io_error: Option<String> = None;

    for (idx, item) in prepared.iter().enumerate() {
        if let Some(h) = hook {
            if let Err(err) = h.before_apply(&item.abs_path) {
                partial_io_error = Some(err.to_string());
                unrestored_paths.extend(prepared[idx..].iter().map(|p| p.path_display.clone()));
                break;
            }
        }

        match &item.before_bytes {
            Some(bytes) => {
                match atomic_write_bytes_cas(
                    &item.abs_path,
                    item.sampled_disk_blake3.as_deref(),
                    bytes,
                ) {
                    Ok(()) => {}
                    Err(ToolsError::Rejection(rej))
                        if rej.code == RejectionCode::StaleRevision =>
                    {
                        let actual_disk_blake3 = rej
                            .detail
                            .as_ref()
                            .and_then(|d| d.get("actual_blake3"))
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned)
                            .or_else(|| {
                                fs::read(&item.abs_path)
                                    .ok()
                                    .map(|b| blake3::hash(&b).to_hex().to_string())
                            });
                        conflicts.push(FileRestoreConflict {
                            change_id: item.last_change_id.clone(),
                            path_display: item.path_display.clone(),
                            path_key: item.path_key.clone(),
                            expected_after_blake3: item.sampled_disk_blake3.clone(),
                            actual_disk_blake3,
                            reason: format!("CAS check failed before restore write: {}", rej.message),
                            code: RejectionCode::RestoreExternalModified,
                        });
                        continue;
                    }
                    Err(err) => {
                        partial_io_error = Some(err.to_string());
                        unrestored_paths
                            .extend(prepared[idx..].iter().map(|p| p.path_display.clone()));
                        break;
                    }
                }
            }
            None => {
                // Keep recheck + delete indivisible with respect to other in-process writers.
                let lock = match file_write_lock(&item.abs_path) {
                    Ok(lock) => lock,
                    Err(err) => {
                        partial_io_error = Some(err.to_string());
                        unrestored_paths.extend(prepared[idx..].iter().map(|p| p.path_display.clone()));
                        break;
                    }
                };
                let _path_guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                // 删除分支执行前再复核文件存在性、类型与 BLAKE3 哈希。
                match fs::symlink_metadata(&item.abs_path) {
                    Ok(meta) => {
                        if is_reparse_or_symlink(&meta) || meta.is_dir() || !meta.is_file() {
                            conflicts.push(FileRestoreConflict {
                                change_id: item.last_change_id.clone(),
                                path_display: item.path_display.clone(),
                                path_key: item.path_key.clone(),
                                expected_after_blake3: item.sampled_disk_blake3.clone(),
                                actual_disk_blake3: None,
                                reason: "target changed into non-regular file before delete"
                                    .to_string(),
                                code: RejectionCode::RestoreExternalModified,
                            });
                            continue;
                        }
                        let cur_bytes = match fs::read(&item.abs_path) {
                            Ok(b) => b,
                            Err(err) => {
                                partial_io_error = Some(err.to_string());
                                unrestored_paths
                                    .extend(prepared[idx..].iter().map(|p| p.path_display.clone()));
                                break;
                            }
                        };
                        let cur_hash = blake3::hash(&cur_bytes).to_hex().to_string();
                        if item.sampled_disk_blake3.as_deref() != Some(cur_hash.as_str()) {
                            conflicts.push(FileRestoreConflict {
                                change_id: item.last_change_id.clone(),
                                path_display: item.path_display.clone(),
                                path_key: item.path_key.clone(),
                                expected_after_blake3: item.sampled_disk_blake3.clone(),
                                actual_disk_blake3: Some(cur_hash),
                                reason: "external modification detected right before file delete"
                                    .to_string(),
                                code: RejectionCode::RestoreExternalModified,
                            });
                            continue;
                        }
                        if let Err(err) = atomic_remove_file(&item.abs_path) {
                            partial_io_error = Some(err.to_string());
                            unrestored_paths
                                .extend(prepared[idx..].iter().map(|p| p.path_display.clone()));
                            break;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        if item.sampled_disk_blake3.is_some() {
                            conflicts.push(FileRestoreConflict {
                                change_id: item.last_change_id.clone(),
                                path_display: item.path_display.clone(),
                                path_key: item.path_key.clone(),
                                expected_after_blake3: item.sampled_disk_blake3.clone(),
                                actual_disk_blake3: None,
                                reason: "target file disappeared externally right before delete"
                                    .to_string(),
                                code: RejectionCode::RestoreExternalModified,
                            });
                            continue;
                        }
                    }
                    Err(err) => {
                        partial_io_error = Some(err.to_string());
                        unrestored_paths
                            .extend(prepared[idx..].iter().map(|p| p.path_display.clone()));
                        break;
                    }
                }
            }
        }

        restored_paths.push(item.path_display.clone());
        restored_change_ids.extend(item.change_ids.iter().cloned());
        let restored_disk_blake3 = if item.before_bytes.is_some() {
            item.before_blake3.clone()
        } else {
            None
        };
        planned.push(PlannedFileRestore {
            change_ids: item.change_ids.clone(),
            path_display: item.path_display.clone(),
            path_key: item.path_key.clone(),
            abs_path: item.abs_path.clone(),
            before_exists: item.before_exists,
            before_bytes: None,
            before_blake3: item.before_blake3.clone(),
            last_after_blake3: item.sampled_disk_blake3.clone(),
            pre_revert_disk_bytes: item.sampled_disk_bytes.clone(),
            restored_disk_blake3,
            last_change_id: item.last_change_id.clone(),
        });
    }

    let all_restored = conflicts.is_empty() && partial_io_error.is_none();
    let report = FileRestoreReport {
        restored_paths,
        restored_change_ids,
        conflicts,
        unrestored_paths,
        partial_io_error,
        all_restored,
    };
    (planned, report)
}

/// 进程内补偿回滚：当 SQLite 事务提交失败时，用 CAS 把已恢复的磁盘文件写回/删回回退前原状。
/// In-process CAS compensation when the final SQLite commit fails after files were restored.
fn compensate_restored_files(
    planned: &[PlannedFileRestore],
    hook: Option<&dyn RestoreApplyHook>,
) -> Vec<(String, String)> {
    let mut failures = Vec::new();
    for item in planned.iter().rev() {
        if let Some(h) = hook {
            if let Err(err) = h.before_compensate(&item.abs_path) {
                failures.push((item.path_display.clone(), err.to_string()));
                continue;
            }
        }
        match &item.pre_revert_disk_bytes {
            Some(orig_bytes) => {
                if let Err(err) = atomic_write_bytes_cas(
                    &item.abs_path,
                    item.restored_disk_blake3.as_deref(),
                    orig_bytes,
                ) {
                    failures.push((item.path_display.clone(), err.to_string()));
                }
            }
            None => {
                // 回退前磁盘原本无此文件（例如 agent 删除后由回退重建）；补偿需在 CAS 校验后删除它。
                let lock = match file_write_lock(&item.abs_path) {
                    Ok(lock) => lock,
                    Err(err) => {
                        failures.push((item.path_display.clone(), err.to_string()));
                        continue;
                    }
                };
                let _path_guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                match fs::symlink_metadata(&item.abs_path) {
                    Ok(meta) => {
                        if is_reparse_or_symlink(&meta) || meta.is_dir() || !meta.is_file() {
                            failures.push((
                                item.path_display.clone(),
                                "target changed into non-regular file before compensation delete"
                                    .to_string(),
                            ));
                            continue;
                        }
                        match fs::read(&item.abs_path) {
                            Ok(cur_bytes) => {
                                let cur_hash = blake3::hash(&cur_bytes).to_hex().to_string();
                                if item.restored_disk_blake3.as_deref() != Some(cur_hash.as_str()) {
                                    failures.push((
                                        item.path_display.clone(),
                                        format!(
                                            "CAS mismatch before compensation delete: expected {:?}, got {cur_hash}",
                                            item.restored_disk_blake3
                                        ),
                                    ));
                                    continue;
                                }
                                if let Err(err) = atomic_remove_file(&item.abs_path) {
                                    failures.push((item.path_display.clone(), err.to_string()));
                                }
                            }
                            Err(err) => {
                                failures.push((item.path_display.clone(), err.to_string()));
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        // 回退本身也让该路径保持缺失（agent 新建后又删除）时，缺失即回退前状态。
                        if item.restored_disk_blake3.is_some() {
                            failures.push((
                                item.path_display.clone(),
                                "restored file disappeared externally before compensation delete"
                                    .to_string(),
                            ));
                        }
                    }
                    Err(err) => {
                        failures.push((item.path_display.clone(), err.to_string()));
                    }
                }
            }
        }
    }
    failures
}

#[allow(dead_code)]
fn execute_disk_file_restore(
    store: &Store,
    workspace_root: &Path,
    records: &[FileChangeRecord],
) -> Result<(Vec<PlannedFileRestore>, FileRestoreReport), RuntimeError> {
    let (prepared, conflicts) = prepare_file_restores(store, workspace_root, records)?;
    Ok(apply_prepared_file_restores(prepared, conflicts, None))
}

/// 在 Store 中执行三向回退（仅对话 / 仅文件 / 同步两者），全部经单写事务记事件并可从事件重建。
/// Execute three-way revert (ContextOnly, FilesOnly, Both) backed by single-write-tx event logging.
pub fn execute_store_revert(
    store: &Store,
    req: &RevertRequest,
    context_cfg: &ContextAssemblyConfig,
    features: &HarnessFeatures,
) -> Result<RevertOutcome, RuntimeError> {
    execute_store_revert_with_hook(store, req, context_cfg, features, None)
}

/// 带同步屏障/故障注入钩子的三向回退入口（供竞态与中途 I/O 失败测试使用）。
/// Three-way revert with an optional pre-apply hook for deterministic race and partial-I/O testing.
pub fn execute_store_revert_with_hook(
    store: &Store,
    req: &RevertRequest,
    context_cfg: &ContextAssemblyConfig,
    features: &HarnessFeatures,
    hook: Option<Arc<dyn RestoreApplyHook>>,
) -> Result<RevertOutcome, RuntimeError> {
    Ok(execute_store_revert_inner(store, req, Some((context_cfg, features)), hook, None)?
        .expect("applying a revert returns an outcome"))
}

/// Validate the same plan used by apply, without changing disk or context.
pub fn preflight_store_revert(store: &Store, req: &RevertRequest) -> Result<(), RuntimeError> {
    execute_store_revert_inner(store, req, None, None, None).map(|_| ())
}

/// Observe the exact planned target and file conflicts, without opening any writer.
pub fn preview_store_revert(store: &Store, req: &RevertRequest) -> Result<RevertPreview, RuntimeError> {
    let mut result = None;
    execute_store_revert_inner(store, req, None, None, Some(&mut result))?;
    Ok(result.expect("successful preview returns its plan"))
}

fn execute_store_revert_inner(
    store: &Store,
    req: &RevertRequest,
    apply: Option<(&ContextAssemblyConfig, &HarnessFeatures)>,
    hook: Option<Arc<dyn RestoreApplyHook>>,
    preview: Option<&mut Option<RevertPreview>>,
) -> Result<Option<RevertOutcome>, RuntimeError> {
    let resolved = resolve_target_from_store(store, &req.session_id, &req.target)?;

    // 预检前置：动磁盘之前校验 expected_seq 与流存在性。
    if let Some(exp) = req.expected_seq {
        let sid_chk = req.session_id.0.clone();
        let current_seq = store.read_with(move |conn| {
            let mut s_stmt = conn.prepare("SELECT last_seq FROM stream WHERE id = ?1")?;
            let mut s_rows = s_stmt.query((sid_chk.as_str(),))?;
            let Some(s_row) = s_rows.next()? else {
                return Err(StoreError::NotFound {
                    entity: "stream",
                    id: sid_chk,
                });
            };
            Ok(s_row.get::<_, i64>(0)? as u64)
        })?;
        if current_seq != exp {
            return Err(StoreError::RevisionConflict {
                stream_id: req.session_id.0.clone(),
                expected_seq: exp,
                actual_seq: current_seq,
            }
            .into());
        }
    }

    let do_files = matches!(req.mode, RevertMode::FilesOnly | RevertMode::Both);
    let do_context = matches!(req.mode, RevertMode::ContextOnly | RevertMode::Both);

    // 预检前置：加载并校验全部快照 Blob 与磁盘只读哈希，任一缺失或损坏则零盘改动失败。
    let prepared_files = if do_files {
        let unreachable: bool = store.read_with(|c| Ok(c.query_row(
            &format!("{REWIND_FILE_SOURCES}
             SELECT EXISTS(SELECT 1 FROM file_change fc JOIN event source ON source.gseq=fc.prepared_gseq
             WHERE fc.workspace_id=?1 AND fc.phase='restored' AND fc.completed_gseq>?2
             AND source.stream_id IN (SELECT id FROM rewind_file_sources)
             AND fc.checkpoint_gseq <= ?2)"),
             (resolved.workspace_id.as_str(), resolved.file_change_cut, req.session_id.as_str()), |r| r.get(0),
         )?))?;
        if unreachable {
            return Err(RuntimeError::InvalidArgument("UNREACHABLE_FILE_CHECKPOINT: target includes already restored writes".into()));
        }
        let ws_root = req.workspace_root.as_deref().ok_or_else(|| {
            RuntimeError::InvalidArgument(
                "workspace_root is required for files_only or both revert".to_string(),
            )
        })?;
        let records = query_file_changes_after_cut(
            store,
            &resolved.workspace_id,
            &req.session_id,
            resolved.file_change_cut,
        )?;
        Some(prepare_file_restores(store, ws_root, &records)?)
    } else {
        None
    };

    // 预检前置：先读取完整上下文与目标切点快照历史，确保切点/Blob 无误再动磁盘。
    let latest_ctx = reconstruct_session_context_up_to(store, &req.session_id, None, None)?;
    let prev_epoch_id = latest_ctx.tower_state.epoch_id.clone();
    let restored_backend_ref = resolved.checkpoint_id.as_ref().and_then(|id| latest_ctx.checkpoints.iter().find(|c| &c.checkpoint_id == id)).and_then(|c| c.backend_checkpoint_ref.clone());

    let mut truncated_message_ids = Vec::new();
    let mut base_active_messages = latest_ctx.window_messages.clone();
    let mut squash_template: Option<Message> = None;
    let mut rebuilt_tower_state = latest_ctx.tower_state.clone();
    let mut restored_canonical_usage = latest_ctx.last_canonical_input_usage;

    if do_context {
        let target_ctx = reconstruct_session_context_up_to(
            store,
            &req.session_id,
            Some(resolved.through_seq),
            resolved.through_gseq,
        )?;
        restored_canonical_usage = target_ctx.last_canonical_input_usage;
        truncated_message_ids = latest_ctx
            .window_messages
            .iter()
            .filter(|m| m.seq > resolved.through_seq)
            .map(|m| m.id.clone())
            .collect();
        base_active_messages = target_ctx.window_messages.clone();

        if let ContextRevertMode::FoldToSquash { ref summary } = req.context_revert_mode {
            let fold_count = truncated_message_ids.len();
            if fold_count > 0 || summary.is_some() {
                let text = summary.clone().unwrap_or_else(|| {
                    format!(
                        "已回退至 seq #{}（截断并折叠 {} 条后续消息）",
                        resolved.through_seq, fold_count
                    )
                });
                let norm = normalize_newlines(&text);
                let squash_block = Block::SystemSquash {
                    summary: norm.clone(),
                    squashed_through_seq: resolved.through_seq,
                };
                let msg = Message {
                    id: MessageId(next_uid("msg-revert-squash")),
                    seq: resolved.through_seq,
                    role: Role::System,
                    blocks: vec![squash_block],
                    extracted_notes: Vec::new(),
                    skeletal_summary: norm,
                    canonical_bytes_ref: None,
                    source: Provenance::CoreSynthetic,
                    is_pinned: false,
                    complete: true,
                    native_items: Vec::new(),
                };
                base_active_messages.push(msg.clone());
                squash_template = Some(msg);
            }
        }

        if let Some((context_cfg, features)) = apply {
            let next_epoch = latest_ctx.tower_state.epoch_no + 1;
            let mut target_state = target_ctx.tower_state;
            target_state.epoch_no = next_epoch;
            target_state.epoch_id = EpochId(format!("epoch-{next_epoch}"));
            let mut tower_engine = TowerEngine::from_snapshot(context_cfg.clone(), target_state);
            if !tower_engine.state().pinned_items.is_empty()
                || !tower_engine.state().notes.is_empty()
                || !tower_engine.state().chapter_cards.is_empty()
                || !tower_engine.state().hot_files.is_empty()
                || !tower_engine.state().recent_skeletal_history.is_empty()
            {
                tower_engine.rebuild_sealed_layer3(features, &base_active_messages);
            } else {
                tower_engine.state_mut().sealed_layer3_text = None;
            }
            rebuilt_tower_state = tower_engine.state().clone();
        }
    }

    let context_changed = do_context && latest_ctx.window_messages.iter().map(|m|&m.id).collect::<Vec<_>>()
        != base_active_messages.iter().map(|m|&m.id).collect::<Vec<_>>();
    // The reconstructed window omits turns that never sealed a checkpoint (failed runs) and
    // everything before a window change, yet those messages are still visible on the timeline.
    // A context revert must be able to retire them (is_squashed) even if the window is unchanged.
    let timeline_changed = do_context && !context_changed && store.read_with(|c| Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM message WHERE session_id=?1 AND finalized_seq>?2
           AND is_squashed=0 AND role IN ('user','assistant'))",
        (req.session_id.as_str(), resolved.through_seq as i64), |r| r.get::<_, bool>(0),
    )?))?;
    let context_changed = context_changed || timeline_changed;
    let files_changed = prepared_files.as_ref().is_some_and(|(prepared,conflicts)|!prepared.is_empty()||!conflicts.is_empty());
    if !context_changed && !files_changed {
        return Err(RuntimeError::InvalidArgument("NOTHING_TO_REVERT: 没有可回退的内容".into()));
    }

    if apply.is_none() {
        if let Some(preview) = preview {
            // Bind the reviewed scope to real journal rows, resolved paths and BLAKE3s,
            // not just the displayed filenames. No file bytes or absolute paths leave this function.
            let (ready, blocked) = prepared_files.as_ref().map_or(
                (&[][..], &[][..]),
                |(ready, blocked)| (ready.as_slice(), blocked.as_slice()),
            );
            const MAX_DISPLAY: usize = 100;
            let current_ids: BTreeSet<_> = latest_ctx.window_messages.iter().map(|m| &m.id).collect();
            let restored_ids: Vec<_> = base_active_messages.iter()
                .filter(|m| !current_ids.contains(&m.id) && squash_template.as_ref().is_none_or(|s| s.id != m.id))
                .map(|m| &m.id)
                .collect();
            let final_ids: BTreeSet<_> = base_active_messages.iter().map(|m| &m.id).collect();
            let removed_ids: Vec<_> = latest_ctx.window_messages.iter().filter(|m| !final_ids.contains(&m.id))
                .map(|m| &m.id).collect();
            let signature = ready.iter().map(|path| json!([
                path.path_key, path.abs_path.to_string_lossy(), path.change_ids,
                path.before_exists, path.before_blake3, path.sampled_disk_blake3,
            ])).collect::<Vec<_>>();
            let plan = serde_json::to_vec(&json!([
                "rewind-review-v1", req.session_id, req.mode, req.target, req.context_revert_mode,
                resolved.checkpoint_id, resolved.through_seq, resolved.through_gseq, resolved.file_change_cut,
                resolved.workspace_id, prev_epoch_id, removed_ids, restored_ids, signature, blocked,
            ])).map_err(StoreError::from)?;
            *preview = Some(RevertPreview {
                target_through_seq: resolved.through_seq.to_string(),
                target_checkpoint_id: resolved.checkpoint_id,
                target_file_change_cut: resolved.file_change_cut.to_string(),
                mode: req.mode,
                context_messages_removed: removed_ids.len(),
                context_messages_restored: restored_ids.len(),
                paths: ready.iter().take(MAX_DISPLAY).map(|path| RevertPreviewPath {
                    path: path.path_display.clone(),
                    action: if path.before_exists { "restore" } else { "remove" },
                }).collect(),
                conflicts: blocked.iter().take(MAX_DISPLAY).map(|conflict| RevertPreviewConflict {
                    path: conflict.path_display.clone(),
                    code: conflict.code,
                    reason: if conflict.reason.starts_with("unsafe or unresolvable restore path:") {
                        "unsafe or unresolvable restore path".to_owned()
                    } else {
                        conflict.reason.clone()
                    },
                }).collect(),
                path_count: ready.len(),
                conflict_count: blocked.len(),
                fingerprint: blake3::hash(&plan).to_hex().to_string(),
            });
        }
        return Ok(None);
    }
    let operation_id = req.operation_id.clone().unwrap_or_else(|| OperationId(next_uid("op-revert")));
    let now_ms = now_unix_ms();
    let intent_id = match &prepared_files {
        Some((prepared, _)) => persist_rewind_intent(
            store, &req.session_id, req.workspace_root.as_deref().expect("validated workspace"),
            prepared, now_ms,
        )?,
        None => None,
    };
    // 全部只读预检已通过，现在才执行 CAS 磁盘恢复与删除复核。
    let (planned_restores, file_report) = match prepared_files {
        Some((prepared, initial_conflicts)) => {
            let (planned, rep) =
                apply_prepared_file_restores(prepared, initial_conflicts, hook.as_deref());
            (planned, Some(rep))
        }
        None => (Vec::new(), None),
    };

    let commit_context = do_context
        && file_report
            .as_ref()
            .and_then(|r| r.partial_io_error.as_ref())
            .is_none();

    let rejection = file_report.as_ref().and_then(FileRestoreReport::into_rejection);
    let rejection_detail_bytes = rejection
        .as_ref()
        .map(|r| serde_json::to_vec(r).unwrap_or_default());
    let sid = req.session_id.clone();
    let expected_seq = req.expected_seq;
    let op_id = operation_id.clone();
    let resolved_cp = resolved.checkpoint_id.clone();
    let through_seq = resolved.through_seq;
    let file_change_cut = resolved.file_change_cut;
    let epoch_no = rebuilt_tower_state.epoch_no;
    let epoch_id = rebuilt_tower_state.epoch_id.clone();
    let epoch_id_tx = epoch_id.clone();
    let tower_state_tx = rebuilt_tower_state.clone();
    let restored_msgs_tx = base_active_messages.clone();
    let conflict_paths: Vec<String> = file_report
        .as_ref()
        .map(|r| r.conflicts.iter().map(|c| c.path_display.clone()).collect())
        .unwrap_or_default();
    let rej_code_str = rejection
        .as_ref()
        .map(|r| match r.code {
            RejectionCode::OperationUncertain => "OPERATION_UNCERTAIN",
            _ => "RESTORE_EXTERNAL_MODIFIED",
        })
        .unwrap_or("RESTORE_EXTERNAL_MODIFIED")
        .to_string();

    let hook_for_tx = hook.clone();
    let planned_for_comp = planned_restores.clone();
    let intent_id_for_tx = intent_id.clone();
    let tx_res = store.write_with(move |tx, tx_root_dir| {
            let mut s_stmt = tx.prepare("SELECT last_seq FROM stream WHERE id = ?1")?;
            let mut s_rows = s_stmt.query((sid.as_str(),))?;
            let Some(s_row) = s_rows.next()? else {
                return Err(StoreError::NotFound {
                    entity: "stream",
                    id: sid.0,
                });
            };
            let current_seq = s_row.get::<_, i64>(0)? as u64;
            drop(s_rows);
            drop(s_stmt);

            if let Some(exp) = expected_seq {
                if current_seq != exp {
                    return Err(StoreError::RevisionConflict {
                        stream_id: sid.0,
                        expected_seq: exp,
                        actual_seq: current_seq,
                    });
                }
            }

            let mut next_seq = current_seq;
            let mut events_out: Vec<(u64, PersistentEvent)> = Vec::new();

            for plan in planned_restores {
                next_seq += 1;
                let ev_id = next_uid("ev-fc-restore");
                let ev = PersistentEvent::FileChange {
                    change_id: plan.last_change_id.clone(),
                    workspace_id: resolved.workspace_id.clone(),
                    path_key: plan.path_key.clone(),
                    phase: FileChangePhase::Restored,
                    before_blake3: plan.last_after_blake3.clone(),
                    after_blake3: plan.before_blake3.clone(),
                    unified_diff_ref: None,
                    call_id: None,
                };
                let gseq = append_persistent_event_in_tx!(
                    tx,
                    sid.as_str(),
                    next_seq,
                    ev_id.as_str(),
                    now_ms,
                    Some(op_id.as_str()),
                    None::<&str>,
                    ev
                )?;
                events_out.push((next_seq, ev));

                for cid in &plan.change_ids {
                    tx.execute(
                        "UPDATE file_change SET phase = 'restored', completed_gseq = ?1 WHERE id = ?2",
                        (gseq as i64, cid.as_str()),
                    )?;
                }
                let _ = (&plan.abs_path, plan.before_exists, &plan.before_bytes, &plan.path_display);
            }

            if let Some(ref detail_bytes) = rejection_detail_bytes {
                next_seq += 1;
                let detail_ref = insert_blob_in_tx!(
                tx,
                tx_root_dir,
                    detail_bytes,
                    "application/json",
                    now_ms
                )?;
                let ev_id = next_uid("ev-restore-conflict");
                let ev = PersistentEvent::ErrorRecorded {
                    code: rej_code_str,
                    scope: "session.revert".to_string(),
                    session_id: Some(sid.clone()),
                    run_id: None,
                    message_key: conflict_paths.join(", "),
                    detail_ref: Some(detail_ref),
                    retryable: false,
                };
                let _ = append_persistent_event_in_tx!(
                    tx,
                    sid.as_str(),
                    next_seq,
                    ev_id.as_str(),
                    now_ms,
                    Some(op_id.as_str()),
                    None::<&str>,
                    ev
                )?;
                events_out.push((next_seq, ev));
            }

            let mut active_msgs_tx = restored_msgs_tx;
            let mut updated_squash_msg = squash_template;
            let mut sealed_cp_out: Option<CheckpointEntry> = None;

            if commit_context {
                // is_squashed also archives context discarded by explicit revert, including text-only turns.
                // It is not an assertion that automatic write-triggered Rewind-Squash ran.
                tx.execute(
                    "UPDATE message SET is_squashed = 1 WHERE session_id = ?1 AND finalized_seq > ?2",
                    (sid.as_str(), through_seq as i64),
                )?;
                for m in &active_msgs_tx {
                    tx.execute(
                        "UPDATE message SET is_squashed = 0 WHERE session_id = ?1 AND id = ?2",
                        (sid.as_str(), m.id.as_str()),
                    )?;
                }

                harness_store::job_notifications::rewind_deferred_job_notifications(tx, sid.as_str(), through_seq, now_ms)?;
                harness_store::job_notifications::restore_deferred_job_deliveries(tx, sid.as_str(), now_ms)?;

                if let Some(mut smsg) = updated_squash_msg.take() {
                    next_seq += 1;
                    smsg.seq = next_seq;
                    if let Some(last) = active_msgs_tx.last_mut() {
                        if last.id == smsg.id {
                            *last = smsg.clone();
                        }
                    }
                    let msg_bytes = serde_json::to_vec(&smsg)?;
                    let body_ref = insert_blob_in_tx!(
                tx,
                tx_root_dir,
                        &msg_bytes,
                        "application/json",
                        now_ms
                    )?;
                    let ev_id = next_uid("ev-msg-revert-squash");
                    let ev = PersistentEvent::MessageFinalized {
                        message_id: smsg.id.clone(),
                        role: smsg.role,
                        content_ref: body_ref.clone(),
                        extracted_notes: Vec::new(),
                        finish: "revert_squash".to_string(),
                        complete: true,
                    };
                    let _ = append_persistent_event_in_tx!(
                        tx,
                        sid.as_str(),
                        next_seq,
                        ev_id.as_str(),
                        now_ms,
                        Some(op_id.as_str()),
                        None::<&str>,
                        ev
                    )?;
                    tx.execute(
                        "INSERT INTO message (
                            id, session_id, run_id, role, finalized_seq, body_hash,
                            skeletal_summary, is_pinned, complete, source_event_id
                         ) VALUES (?1, ?2, NULL, 'system_squash', ?3, ?4, ?5, 0, 1, ?6)",
                        (
                            smsg.id.as_str(),
                            sid.as_str(),
                            next_seq as i64,
                            body_ref.blake3.as_str(),
                            smsg.skeletal_summary.as_str(),
                            ev_id.as_str(),
                        ),
                    )?;
                    events_out.push((next_seq, ev));
                    updated_squash_msg = Some(smsg);
                }

                let spec = build_context_spec_payload(
                    &tower_state_tx,
                    ContextActivationReason::Revert,
                    active_msgs_tx.clone(),
                    resolved_cp.clone(),
                    Some(through_seq),
                    Some(file_change_cut),
                    None,
                    None,
                    restored_canonical_usage,
                );
                let spec_bytes = serde_json::to_vec(&spec)?;
                let spec_ref = insert_blob_in_tx!(
                tx,
                tx_root_dir,
                    &spec_bytes,
                    "application/json",
                    now_ms
                )?;

                next_seq += 1;
                let ctx_ev_id = next_uid("ev-ctx-revert");
                let ctx_ev = PersistentEvent::ContextActivated {
                    epoch_id: epoch_id_tx,
                    reason: ContextActivationReason::Revert,
                    context_spec_ref: spec_ref.clone(),
                    previous_epoch_id: Some(prev_epoch_id),
                    tokens_freed: None,
                };
                let _ = append_persistent_event_in_tx!(
                    tx,
                    sid.as_str(),
                    next_seq,
                    ctx_ev_id.as_str(),
                    now_ms,
                    Some(op_id.as_str()),
                    None::<&str>,
                    ctx_ev
                )?;
                events_out.push((next_seq, ctx_ev));

                let cp_id = CheckpointId(next_uid("ckpt-revert"));
                let ctx_hash = spec_ref.blake3.clone();
                next_seq += 1;
                let cp_ev_id = next_uid("ev-ckpt-revert");
                let backend_ref = restored_backend_ref;
                let cp_ev = PersistentEvent::CheckpointSealed {
                    checkpoint_id: cp_id.clone(),
                    through_seq: next_seq,
                    context_hash: ctx_hash.clone(),
                    backend_checkpoint_ref: backend_ref.clone(),
                    file_change_cut: file_change_cut.to_string(),
                    is_tx_start: false,
                };
                let cp_gseq = append_persistent_event_in_tx!(
                    tx,
                    sid.as_str(),
                    next_seq,
                    cp_ev_id.as_str(),
                    now_ms,
                    Some(op_id.as_str()),
                    None::<&str>,
                    cp_ev
                )?;
                events_out.push((next_seq, cp_ev));

                tx.execute(
                    "INSERT INTO checkpoint (
                        id, session_id, through_seq, through_gseq, epoch_no,
                        basis_checkpoint_id, context_spec_hash, context_hash,
                        file_change_cut, is_tx_start, has_applied_writes, created_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, 0, ?10)",
                    (
                        cp_id.as_str(),
                        sid.as_str(),
                        next_seq as i64,
                        cp_gseq as i64,
                        epoch_no as i64,
                        resolved_cp.as_ref().map(|c| c.0.as_str()),
                        ctx_hash.as_str(),
                        ctx_hash.as_str(),
                        file_change_cut as i64,
                        now_ms,
                    ),
                )?;

                tx.execute(
                    "UPDATE session
                     SET epoch_no = ?1,
                         active_checkpoint_id = ?2,
                         tx_start_checkpoint_id = NULL,
                         updated_at_ms = ?3
                     WHERE id = ?4",
                    (epoch_no as i64, cp_id.as_str(), now_ms, sid.as_str()),
                )?;

                sealed_cp_out = Some(CheckpointEntry {
                    checkpoint_id: cp_id,
                    through_seq: next_seq,
                    through_gseq: cp_gseq,
                    epoch_no,
                    file_change_cut,
                    is_tx_start: false,
                    context_hash: ctx_hash,
                    backend_checkpoint_ref: backend_ref,
                    has_applied_writes: false,
                    preflight_status: None,
                });
            } else {
                tx.execute(
                    "UPDATE session SET updated_at_ms = ?1 WHERE id = ?2",
                    (now_ms, sid.as_str()),
                )?;
            }

            if next_seq > current_seq {
                tx.execute(
                    "UPDATE stream SET last_seq = ?1 WHERE id = ?2",
                    (next_seq as i64, sid.as_str()),
                )?;
            }

            if let Some(id) = intent_id_for_tx {
                let completed = tx.execute(
                    "UPDATE event SET type=?1 WHERE event_id=?2 AND type=?3",
                    (REWIND_COMPLETE, &id, REWIND_PENDING),
                )?;
                if completed != 1 {
                    return Err(StoreError::InvalidArgument(format!("missing pending rewind intent {id}")));
                }
                tx.execute("DELETE FROM meta WHERE key=?1", [rewind_intent_key(&id)])?;
            }
            if let Some(ref h) = hook_for_tx {
                h.before_store_commit()?;
            }

            Ok((events_out, updated_squash_msg, active_msgs_tx, sealed_cp_out))
        });

    let (persisted_events, final_squash_msg, final_active_msgs, new_checkpoint) = match tx_res {
        Ok(res) => {
            if let Some(h) = &hook {
                h.after_store_commit();
            }
            if let Some(id) = intent_id {
                if let Err(err) = clear_rewind_intent(store, &id, REWIND_COMPLETE) {
                    tracing::warn!(intent_id = %id, %err, "could not clear completed rewind intent");
                }
            }
            res
        }
        Err(tx_err) => {
            if let Some(id) = &intent_id {
                // If the writer lost its acknowledgement, only compensate a proven rollback.
                let pending: bool = store.read_with(|conn| Ok(conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM event WHERE event_id=?1 AND type=?2)",
                    (id, REWIND_PENDING), |row| row.get(0),
                )?))?;
                if !pending {
                    return Err(tx_err.into());
                }
            }
            if !planned_for_comp.is_empty() {
                let comp_failures = compensate_restored_files(&planned_for_comp, hook.as_deref());
                if !comp_failures.is_empty() {
                    let detail = comp_failures
                        .iter()
                        .map(|(p, r)| format!("{p}: {r}"))
                        .collect::<Vec<_>>()
                        .join("; ");
                    return Err(RuntimeError::Io(format!(
                        "revert store commit failed ({tx_err}); in-process disk compensation failed for: {detail}"
                    )));
                }
            }
            if let Some(id) = intent_id {
                if let Err(err) = clear_rewind_intent(store, &id, REWIND_PENDING) {
                    tracing::warn!(intent_id = %id, %err, "could not clear compensated rewind intent");
                }
            }
            return Err(tx_err.into());
        }
    };

    Ok(Some(RevertOutcome {
        session_id: req.session_id.clone(),
        mode: req.mode,
        resolved_checkpoint_id: resolved.checkpoint_id,
        target_through_seq: resolved.through_seq,
        target_file_change_cut: resolved.file_change_cut,
        epoch_no,
        epoch_id,
        truncated_message_ids,
        squash_message: final_squash_msg,
        active_messages: final_active_msgs,
        file_report,
        rejection,
        new_checkpoint,
        tower_state: if commit_context {
            Some(rebuilt_tower_state)
        } else {
            None
        },
        persisted_events,
        operation_id,
    }))
}

/// 在 Store 单写事务中执行事务级 Rewind-Squash（组装 -> 标记已折叠消息 -> 写入 SystemSquash 与检查点）。
/// Execute transaction-level Rewind-Squash and persist events atomically via single write tx.
pub fn execute_store_rewind_squash(
    store: &Store,
    req: &StoreRewindSquashRequest,
) -> Result<StoreRewindSquashOutcome, RuntimeError> {
    execute_store_rewind_squash_inner(store,req,None)
}

pub(crate) fn execute_store_rewind_squash_with_job_withdrawal(
    store: &Store, req: &StoreRewindSquashRequest, cutoff: u64,
) -> Result<StoreRewindSquashOutcome, RuntimeError> {
    execute_store_rewind_squash_inner(store,req,Some(cutoff))
}

// Count only hunk bodies: the two file headers are not edits.
fn squash_line_counts(diff: &str) -> (u32, u32) {
    let mut counts = (0, 0);
    for line in diff.lines().skip_while(|line| !line.starts_with("@@ ")) {
        if line.starts_with('+') { counts.0 += 1; }
        if line.starts_with('-') { counts.1 += 1; }
    }
    counts
}

#[test]
fn squash_counts_changed_lines_only() {
    let diff = harness_tools::files::build_unified_diff("a", "a\n--- old\nz\n", "a\n+++ new\nx\nz\n");
    assert_eq!(squash_line_counts(&diff), (2, 1));
}

fn execute_store_rewind_squash_inner(
    store: &Store, req: &StoreRewindSquashRequest, withdraw_after: Option<u64>,
) -> Result<StoreRewindSquashOutcome, RuntimeError> {
    let mut input = req.squash_input.clone();
    if input.file_diffs.is_empty() {
        let (workspace,cut): (String,u64) = store.read_with(|c| Ok(c.query_row("SELECT workspace_id,COALESCE((SELECT file_change_cut FROM checkpoint WHERE id=?2 AND session_id=?1),0) FROM session WHERE id=?1",(req.session_id.as_str(),input.tx_start_checkpoint_id.as_ref().map(|c|c.as_str())),|r|Ok((r.get(0)?,r.get(1)?)))?))?;
        for change in query_file_changes_after_cut(store,&WorkspaceId::new(workspace),&req.session_id,cut)?.into_iter().filter(|c|c.phase == "applied") {
            let before=change.before_blob_hash.as_ref().map(|h|store.get_blob(h)).transpose()?.flatten().unwrap_or_default();
            let after=change.after_blob_hash.as_ref().map(|h|store.get_blob(h)).transpose()?.flatten().unwrap_or_default();
            let before=String::from_utf8_lossy(&before); let after=String::from_utf8_lossy(&after);
            let diff = harness_tools::files::build_unified_diff(&change.path_display, &before, &after);
            let (lines_added, lines_removed) = squash_line_counts(&diff);
            input.file_diffs.push(harness_context::SquashedFileDiff {
                path: change.path_display, operation: change.operation,
                pre_rev_short: change.before_blake3.unwrap_or_else(||"absent".into()).chars().take(12).collect(),
                post_rev_short: change.after_blake3.unwrap_or_else(||"absent".into()).chars().take(12).collect(),
                lines_added, lines_removed,
                unified_diff_excerpt: diff.chars().take(2 * harness_context::SQUASH_EXCERPT_SIDE_CHARS).collect(),
            });
        }
    }
    let outcome = assemble_rewind_squash(&input);
    let SquashOutcome::Executed {
        ref summary,
        ref rewound_messages,
        ..
    } = outcome
    else {
        return Ok(StoreRewindSquashOutcome {
            outcome,
            sealed_checkpoint_id: None,
            sealed_checkpoint: None,
            new_tower_state: None,
            persisted_events: Vec::new(),
        });
    };

    let now_ms = now_unix_ms();
    let squash_msg_opt = rewound_messages
        .iter()
        .find(|m| m.blocks.iter().any(|b| matches!(b, Block::SystemSquash { summary: candidate, .. } if candidate == summary)))
        .cloned();

    let mut working_state = req.tower_state.clone();
    let prev_epoch_id = working_state.epoch_id.clone();
    let mut epoch_advanced = false;
    if req.rebuild_layer3 {
        working_state.epoch_no += 1;
        working_state.epoch_id = EpochId(format!("epoch-{}", working_state.epoch_no));
        let mut working_engine =
            TowerEngine::from_snapshot(ContextAssemblyConfig::default(), working_state);
        working_engine.rebuild_sealed_layer3(&req.features, rewound_messages);
        working_state = working_engine.state().clone();
        epoch_advanced = true;
    }

    let spec = build_context_spec_payload(
        &working_state,
        ContextActivationReason::RewindSquash,
        rewound_messages.clone(),
        req.squash_input.tx_start_checkpoint_id.clone(),
        Some(req.squash_input.through_seq),
        Some(req.file_change_cut),
        None,
        None,
        None,
    );
    let spec_bytes = serde_json::to_vec(&spec)
        .map_err(|e| RuntimeError::InvalidArgument(format!("serialize context spec failed: {e}")))?;

    let kept_ids: BTreeSet<String> = rewound_messages.iter().map(|m| m.id.0.clone()).collect();
    let sid = req.session_id.clone();
    let from_seq = req.squash_input.from_seq;
    let through_seq = req.squash_input.through_seq;
    let file_change_cut = req.file_change_cut;
    let epoch_no = working_state.epoch_no;
    let epoch_id = working_state.epoch_id.clone();
    let basis_cp = req.squash_input.tx_start_checkpoint_id.clone();
    let summary_clone = summary.clone();
    let tokens_before: u64 = req
        .squash_input
        .window_messages
        .iter()
        .map(|m| (serde_json::to_string(m).unwrap_or_default().len() as u64).div_ceil(4))
        .sum();
    let tokens_after: u64 = rewound_messages
        .iter()
        .map(|m| (serde_json::to_string(m).unwrap_or_default().len() as u64).div_ceil(4))
        .sum();
    let tokens_saved = tokens_before.saturating_sub(tokens_after);

    let cp_id = CheckpointId(next_uid("ckpt-squash"));
    let cp_id_ret = cp_id.clone();

    let (persisted_events, sealed_checkpoint) = store.write_with(move |tx, tx_root_dir| {
        let mut s_stmt = tx.prepare("SELECT last_seq FROM stream WHERE id = ?1")?;
        let mut s_rows = s_stmt.query((sid.as_str(),))?;
        let Some(s_row) = s_rows.next()? else {
            return Err(StoreError::NotFound {
                entity: "stream",
                id: sid.0,
            });
        };
        let mut next_seq = s_row.get::<_, i64>(0)? as u64;
        drop(s_rows);
        drop(s_stmt);

        let mut events_out = Vec::new();

        // 标记被折叠的区间消息为 is_squashed = 1（保留 Pin 与配对存活消息）。
        let mut m_stmt = tx.prepare(
            "SELECT id FROM message WHERE session_id = ?1 AND finalized_seq >= ?2 AND finalized_seq <= ?3 AND is_pinned = 0",
        )?;
        let mut m_rows = m_stmt.query((sid.as_str(), from_seq as i64, through_seq as i64))?;
        let mut to_squash = Vec::new();
        while let Some(r) = m_rows.next()? {
            let id: String = r.get(0)?;
            if !kept_ids.contains(&id) {
                to_squash.push(id);
            }
        }
        drop(m_rows);
        drop(m_stmt);
        for mid in to_squash {
            tx.execute(
                "UPDATE message SET is_squashed = 1 WHERE id = ?1",
                (mid.as_str(),),
            )?;
        }

        if let Some(cutoff) = withdraw_after {
            harness_store::job_notifications::rewind_deferred_job_notifications(tx, sid.as_str(), cutoff, now_ms)?;
        }

        if let Some(smsg) = squash_msg_opt {
            next_seq += 1;
            let sbytes = serde_json::to_vec(&smsg)?;
            let body_ref = insert_blob_in_tx!(
                tx,
                tx_root_dir,
                &sbytes,
                "application/json",
                now_ms
            )?;
            let ev_id = next_uid("ev-msg-squash");
            let ev = PersistentEvent::MessageFinalized {
                message_id: smsg.id.clone(),
                role: smsg.role,
                content_ref: body_ref.clone(),
                extracted_notes: Vec::new(),
                finish: "rewind_squash".to_string(),
                complete: true,
            };
            let _ = append_persistent_event_in_tx!(
                tx,
                sid.as_str(),
                next_seq,
                ev_id.as_str(),
                now_ms,
                None::<&str>,
                None::<&str>,
                ev
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO message (
                    id, session_id, run_id, role, finalized_seq, body_hash,
                    skeletal_summary, is_pinned, complete, source_event_id
                 ) VALUES (?1, ?2, NULL, 'system_squash', ?3, ?4, ?5, 0, 1, ?6)",
                (
                    smsg.id.as_str(),
                    sid.as_str(),
                    next_seq as i64,
                    body_ref.blake3.as_str(),
                    summary_clone.as_str(),
                    ev_id.as_str(),
                ),
            )?;
            events_out.push((next_seq, ev));
        }

        let spec_ref = insert_blob_in_tx!(
                tx,
                tx_root_dir,
            &spec_bytes,
            "application/json",
            now_ms
        )?;

        next_seq += 1;
        let ctx_ev_id = next_uid("ev-ctx-squash");
        let ctx_ev = PersistentEvent::ContextActivated {
            epoch_id,
            reason: ContextActivationReason::RewindSquash,
            context_spec_ref: spec_ref.clone(),
            previous_epoch_id: Some(prev_epoch_id),
            tokens_freed: Some(tokens_saved),
        };
        let _ = append_persistent_event_in_tx!(
            tx,
            sid.as_str(),
            next_seq,
            ctx_ev_id.as_str(),
            now_ms,
            None::<&str>,
            None::<&str>,
            ctx_ev
        )?;
        events_out.push((next_seq, ctx_ev));

        next_seq += 1;
        let cp_ev_id = next_uid("ev-ckpt-squash");
        let cp_ev = PersistentEvent::CheckpointSealed {
            checkpoint_id: cp_id.clone(),
            through_seq: next_seq,
            context_hash: spec_ref.blake3.clone(),
            backend_checkpoint_ref: None,
            file_change_cut: file_change_cut.to_string(),
            is_tx_start: false,
        };
        let cp_gseq = append_persistent_event_in_tx!(
            tx,
            sid.as_str(),
            next_seq,
            cp_ev_id.as_str(),
            now_ms,
            None::<&str>,
            None::<&str>,
            cp_ev
        )?;
        events_out.push((next_seq, cp_ev));

        tx.execute(
            "INSERT INTO checkpoint (
                id, session_id, through_seq, through_gseq, epoch_no,
                basis_checkpoint_id, context_spec_hash, context_hash,
                file_change_cut, is_tx_start, has_applied_writes, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, 0, ?10)",
            (
                cp_id.as_str(),
                sid.as_str(),
                next_seq as i64,
                cp_gseq as i64,
                epoch_no as i64,
                basis_cp.as_ref().map(|c| c.0.as_str()),
                spec_ref.blake3.as_str(),
                spec_ref.blake3.as_str(),
                file_change_cut as i64,
                now_ms,
            ),
        )?;

        tx.execute(
            "UPDATE stream SET last_seq = ?1 WHERE id = ?2",
            (next_seq as i64, sid.as_str()),
        )?;
        if epoch_advanced {
            tx.execute(
                "UPDATE session
                 SET epoch_no = ?1, active_checkpoint_id = ?2, tx_start_checkpoint_id = NULL, updated_at_ms = ?3
                 WHERE id = ?4",
                (epoch_no as i64, cp_id.as_str(), now_ms, sid.as_str()),
            )?;
        } else {
            tx.execute(
                "UPDATE session
                 SET active_checkpoint_id = ?1, tx_start_checkpoint_id = NULL, updated_at_ms = ?2
                 WHERE id = ?3",
                (cp_id.as_str(), now_ms, sid.as_str()),
            )?;
        }

        let cp_entry = CheckpointEntry {
            checkpoint_id: cp_id,
            through_seq: next_seq,
            through_gseq: cp_gseq,
            epoch_no,
            file_change_cut,
            is_tx_start: false,
            context_hash: spec_ref.blake3,
            backend_checkpoint_ref: None,
            has_applied_writes: false,
            preflight_status: None,
        };

        Ok((events_out, cp_entry))
    })?;

    Ok(StoreRewindSquashOutcome {
        outcome,
        sealed_checkpoint_id: Some(cp_id_ret),
        sealed_checkpoint: Some(sealed_checkpoint),
        new_tower_state: Some(working_state),
        persisted_events,
    })
}

/// 在 Store 单写事务中执行 15k 抽骨换窗（可选封口 ChapterCard + ContextActivated + CheckpointSealed）。
/// Execute 15k skeletal handoff and persist chapter/context/checkpoint events via single write tx.
pub fn execute_store_skeletal_handoff(
    store: &Store,
    session_id: &SessionId,
    tower_engine: &mut TowerEngine,
    features: &HarnessFeatures,
    window_messages: &[Message],
    reason: HandoffReason,
    file_change_cut: u64,
) -> Result<StoreHandoffOutcome, RuntimeError> {
    execute_store_handoff_inner(store, session_id, tower_engine, features, window_messages, reason, file_change_cut, None, false)
}

pub(crate) fn execute_store_api_delegation_handoff(
    store: &Store,
    session_id: &SessionId,
    tower_engine: &mut TowerEngine,
    features: &HarnessFeatures,
    window_messages: &[Message],
    reason: HandoffReason,
    file_change_cut: u64,
) -> Result<StoreHandoffOutcome, RuntimeError> {
    execute_store_handoff_inner(
        store, session_id, tower_engine, features, window_messages, reason, file_change_cut, None, true,
    )
}

/// Numeric-only telemetry for the initial user payload submitted to the new SDK window.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
pub struct BridgeFirstRequestMetrics {
    pub text_utf8_bytes: u64,
    pub image_count: u64,
    /// 0: requested, 1: forced, 2: automatic wake, 3: resume.
    pub switch_mode: u8,
    // Section sizes include their framing; absent resume history is zero.
    pub intro_bytes: u64,
    pub request_bytes: u64,
    pub tower_bytes: u64,
    pub ledger_bytes: u64,
    pub anchors_bytes: u64,
    pub actions_bytes: u64,
    pub resume_history_bytes: u64,
}

/// Native handoff commits the new reference, activation ACK and epoch as one durable decision.
#[derive(Clone, Debug, serde::Deserialize)]
pub struct NativeHandoffCommit {
    pub backend_kind: String,
    pub run_id: String,
    pub old_ref: String,
    pub new_ref: String,
    pub token: String,
    pub input_tokens: u64,
    pub forced: bool,
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub first_sdk_request: Option<BridgeFirstRequestMetrics>,
}

pub fn execute_store_bridge_handoff(
    store: &Store,
    session_id: &SessionId,
    tower_engine: &mut TowerEngine,
    features: &HarnessFeatures,
    window_messages: &[Message],
    file_change_cut: u64,
    migration: NativeHandoffCommit,
) -> Result<StoreHandoffOutcome, RuntimeError> {
    let reason = if migration.forced { HandoffReason::ForceThreshold } else { HandoffReason::UrgeThreshold };
    execute_store_handoff_inner(store, session_id, tower_engine, features, window_messages, reason, file_change_cut, Some(migration), false)
}

fn execute_store_handoff_inner(
    store: &Store,
    session_id: &SessionId,
    tower_engine: &mut TowerEngine,
    features: &HarnessFeatures,
    window_messages: &[Message],
    reason: HandoffReason,
    file_change_cut: u64,
    migration: Option<NativeHandoffCommit>,
    api_delegation: bool,
) -> Result<StoreHandoffOutcome, RuntimeError> {
    // 写时复制：在副本上执行抽骨计算，仅当 Store 事务提交成功后才替换在线状态。
    let prev_epoch_id = tower_engine.state().epoch_id.clone();
    let mut working_engine = tower_engine.clone();
    let handoff = if api_delegation {
        working_engine.execute_api_delegation_handoff(features, window_messages, reason)
    } else {
        working_engine.execute_handoff(features, window_messages, reason)
    };
    let now_ms = now_unix_ms();

    let state = working_engine.state().clone();
    let spec = build_context_spec_payload(
        &state,
        ContextActivationReason::SkeletalHandoff,
        handoff.retained_messages.clone(),
        None,
        None,
        Some(file_change_cut),
        None,
        None,
        None,
    );
    let spec_bytes = serde_json::to_vec(&spec)
        .map_err(|e| RuntimeError::InvalidArgument(format!("serialize context spec failed: {e}")))?;
    let sid = session_id.clone();
    let cp_id = CheckpointId(next_uid("ckpt-handoff"));
    let cp_id_ret = cp_id.clone();
    let new_card = handoff.new_chapter_card.clone();
    let new_epoch_no = handoff.new_epoch_no;
    let new_epoch_id = handoff.new_epoch_id.clone();
    let tokens_freed = handoff.tokens_freed;

    let (persisted_events, sealed_checkpoint) = store.write_with(move |tx, tx_root_dir| {
        let mut s_stmt = tx.prepare("SELECT last_seq FROM stream WHERE id = ?1")?;
        let mut s_rows = s_stmt.query((sid.as_str(),))?;
        let Some(s_row) = s_rows.next()? else {
            return Err(StoreError::NotFound {
                entity: "stream",
                id: sid.0,
            });
        };
        let mut next_seq = s_row.get::<_, i64>(0)? as u64;
        drop(s_rows);
        drop(s_stmt);

        let mut events_out = Vec::new();

        if let Some(card) = new_card {
            next_seq += 1;
            let cbytes = serde_json::to_vec(&card)?;
            let card_ref = insert_blob_in_tx!(
                tx,
                tx_root_dir,
                &cbytes,
                "application/json",
                now_ms
            )?;
            let ev_id = next_uid("ev-chapter");
            let quotes_json = serde_json::to_string(&card.user_quotes)?;
            let ev = PersistentEvent::ChapterSealed {
                chapter_id: ChapterId(card.id.clone()),
                session_id: sid.clone(),
                start_seq: card.start_seq,
                end_seq: card.end_seq,
                title: card.title.clone(),
                token_count: card.token_count,
                card_ref,
            };
            let _ = append_persistent_event_in_tx!(
                tx,
                sid.as_str(),
                next_seq,
                ev_id.as_str(),
                now_ms,
                None::<&str>,
                None::<&str>,
                ev
            )?;
            tx.execute(
                "INSERT INTO chapter_card (
                    id, session_id, start_seq, end_seq, title,
                    user_quotes_json, outcome_summary, token_count,
                    source_event_id, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(session_id, start_seq, end_seq) DO NOTHING",
                (
                    card.id.as_str(),
                    sid.as_str(),
                    card.start_seq as i64,
                    card.end_seq as i64,
                    card.title.as_str(),
                    quotes_json.as_str(),
                    card.outcome_summary.as_str(),
                    card.token_count as i64,
                    ev_id.as_str(),
                    now_ms,
                ),
            )?;
            events_out.push((next_seq, ev));
        }

        let spec_ref = insert_blob_in_tx!(
                tx,
                tx_root_dir,
            &spec_bytes,
            "application/json",
            now_ms
        )?;

        next_seq += 1;
        let ctx_ev_id = next_uid("ev-ctx-handoff");
        let ctx_ev = PersistentEvent::ContextActivated {
            epoch_id: new_epoch_id.clone(),
            reason: ContextActivationReason::SkeletalHandoff,
            context_spec_ref: spec_ref.clone(),
            previous_epoch_id: Some(prev_epoch_id),
            tokens_freed: Some(tokens_freed),
        };
        let activation_gseq = append_persistent_event_in_tx!(
            tx,
            sid.as_str(),
            next_seq,
            ctx_ev_id.as_str(),
            now_ms,
            None::<&str>,
            migration.as_ref().map(|m| m.run_id.as_str()),
            ctx_ev
        )?;
        events_out.push((next_seq, ctx_ev));

        if let Some(m) = migration {
            // The run ID survives the native switch; the last tool-closed assistant UUID does not.
            // A fresh candidate anchor arrives after this commit, or the run must seal without one.
            tx.execute("DELETE FROM meta WHERE key=?1", [format!("backend_anchor:{}:{}", sid.as_str(), m.run_id)])?;
            let resume_key = format!("provider_resume:{}:{}", m.backend_kind, sid.as_str());
            let ack_key = format!("context_ack:{}:{}", m.backend_kind, sid.as_str());
            let resume = serde_json::json!({"native_ref": m.new_ref, "system_prompt": m.system_prompt}).to_string();
            for (key, value) in [(resume_key, resume), (ack_key, activation_gseq.to_string())] {
                tx.execute("INSERT INTO meta(key,value_json) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json", (key, value))?;
            }
            next_seq += 1;
            let mut payload = serde_json::json!({
                "epoch_id": new_epoch_id, "request_id": m.token, "old_native_session": m.old_ref,
                "new_native_session": m.new_ref, "input_tokens": m.input_tokens,
                "reason": if m.forced { "force" } else { "requested" },
            });
            // Do not create another event or let optional serialization fail activation.
            if let Some(metrics) = m.first_sdk_request.and_then(|v| serde_json::to_value(v).ok()) {
                payload["first_sdk_request"] = metrics;
            }
            tx.execute("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json) VALUES (?1,?2,?3,'context.bridge_handoff',1,?4,?5,?6)",
                (next_uid("ev-bridge-handoff"),sid.as_str(),next_seq as i64,now_ms,m.run_id,payload.to_string()))?;
        }

        next_seq += 1;
        let cp_ev_id = next_uid("ev-ckpt-handoff");
        let cp_ev = PersistentEvent::CheckpointSealed {
            checkpoint_id: cp_id.clone(),
            through_seq: next_seq,
            context_hash: spec_ref.blake3.clone(),
            backend_checkpoint_ref: None,
            file_change_cut: file_change_cut.to_string(),
            is_tx_start: false,
        };
        let cp_gseq = append_persistent_event_in_tx!(
            tx,
            sid.as_str(),
            next_seq,
            cp_ev_id.as_str(),
            now_ms,
            None::<&str>,
            None::<&str>,
            cp_ev
        )?;
        events_out.push((next_seq, cp_ev));

        tx.execute(
            "INSERT INTO checkpoint (
                id, session_id, through_seq, through_gseq, epoch_no,
                basis_checkpoint_id, context_spec_hash, context_hash,
                file_change_cut, is_tx_start, has_applied_writes, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, ?7, ?8, 0, 0, ?9)",
            (
                cp_id.as_str(),
                sid.as_str(),
                next_seq as i64,
                cp_gseq as i64,
                new_epoch_no as i64,
                spec_ref.blake3.as_str(),
                spec_ref.blake3.as_str(),
                file_change_cut as i64,
                now_ms,
            ),
        )?;

        tx.execute(
            "UPDATE stream SET last_seq = ?1 WHERE id = ?2",
            (next_seq as i64, sid.as_str()),
        )?;
        tx.execute(
            "UPDATE session
             SET epoch_no = ?1, active_checkpoint_id = ?2, tx_start_checkpoint_id = NULL, updated_at_ms = ?3
             WHERE id = ?4",
            (new_epoch_no as i64, cp_id.as_str(), now_ms, sid.as_str()),
        )?;

        let cp_entry = CheckpointEntry {
            checkpoint_id: cp_id,
            through_seq: next_seq,
            through_gseq: cp_gseq,
            epoch_no: new_epoch_no,
            file_change_cut,
            is_tx_start: false,
            context_hash: spec_ref.blake3,
            backend_checkpoint_ref: None,
            has_applied_writes: false,
            preflight_status: None,
        };

        Ok((events_out, cp_entry))
    })?;

    // 事务已持久化成功后，再原子替换在线 TowerEngine 状态。
    *tower_engine = working_engine;

    Ok(StoreHandoffOutcome {
        handoff,
        sealed_checkpoint_id: cp_id_ret,
        sealed_checkpoint,
        persisted_events,
    })
}

/// 在 Store 单写事务中切换 Pin 永驻状态并同步更新 Layer 3 锁定文本与事件日志。
/// Toggle permanent Pin status in Store & TowerEngine atomically in a single write tx.
pub fn execute_store_pin_toggle(
    store: &Store,
    session_id: &SessionId,
    tower_engine: &mut TowerEngine,
    features: &HarnessFeatures,
    window_messages: &mut [Message],
    target_kind: PinTargetKind,
    target_id: &str,
    pinned: bool,
) -> Result<PinToggleOutcome, RuntimeError> {
    // 写时复制：先在副本计算 Pin 变更与 Layer 3，Store 提交成功后再提交内存修改。
    let mut working_engine = tower_engine.clone();
    let mut working_msgs = window_messages.to_vec();
    let changed = working_engine.toggle_pin(
        features,
        &mut working_msgs,
        target_kind,
        target_id,
        pinned,
    );
    let now_ms = now_unix_ms();

    let state = working_engine.state().clone();
    let spec = build_context_spec_payload(
        &state,
        ContextActivationReason::FeatureChange,
        working_msgs.clone(),
        None,
        None,
        None,
        None,
        None,
        None,
    );
    let spec_bytes = serde_json::to_vec(&spec)
        .map_err(|e| RuntimeError::InvalidArgument(format!("serialize context spec failed: {e}")))?;
    let sid = session_id.clone();
    let tid = target_id.to_string();
    let epoch_id = state.epoch_id.clone();
    let pinned_i64 = i64::from(pinned);

    let (pin_seq, persisted_events) = store.write_with(move |tx, tx_root_dir| {
        let mut s_stmt = tx.prepare("SELECT last_seq FROM stream WHERE id = ?1")?;
        let mut s_rows = s_stmt.query((sid.as_str(),))?;
        let Some(s_row) = s_rows.next()? else {
            return Err(StoreError::NotFound {
                entity: "stream",
                id: sid.0,
            });
        };
        let mut next_seq = s_row.get::<_, i64>(0)? as u64;
        drop(s_rows);
        drop(s_stmt);

        match target_kind {
            PinTargetKind::Message => {
                tx.execute(
                    "UPDATE message SET is_pinned = ?1 WHERE session_id = ?2 AND id = ?3",
                    (pinned_i64, sid.as_str(), tid.as_str()),
                )?;
            }
            PinTargetKind::Note => {
                tx.execute(
                    "UPDATE ledger_note SET is_pinned = ?1, updated_at_ms = ?2 WHERE session_id = ?3 AND id = ?4",
                    (pinned_i64, now_ms, sid.as_str(), tid.as_str()),
                )?;
            }
            PinTargetKind::FileSlice => {
                tx.execute(
                    "UPDATE file_workset SET is_pinned = ?1, updated_at_ms = ?2 WHERE session_id = ?3 AND (path_display = ?4 OR path_key = ?4)",
                    (pinned_i64, now_ms, sid.as_str(), tid.as_str()),
                )?;
            }
        }

        let mut events_out = Vec::new();
        next_seq += 1;
        let pin_seq_val = next_seq;
        let ev_id = next_uid("ev-pin");
        let pin_ev = PersistentEvent::PinChanged {
            session_id: sid.clone(),
            target_kind,
            target_id: tid.clone(),
            pinned,
        };
        let _ = append_persistent_event_in_tx!(
            tx,
            sid.as_str(),
            next_seq,
            ev_id.as_str(),
            now_ms,
            None::<&str>,
            None::<&str>,
            pin_ev
        )?;
        events_out.push((next_seq, pin_ev));

        let spec_ref = insert_blob_in_tx!(
                tx,
                tx_root_dir,
            &spec_bytes,
            "application/json",
            now_ms
        )?;
        next_seq += 1;
        let ctx_ev_id = next_uid("ev-ctx-pin");
        let ctx_ev = PersistentEvent::ContextActivated {
            epoch_id: epoch_id.clone(),
            reason: ContextActivationReason::FeatureChange,
            context_spec_ref: spec_ref,
            previous_epoch_id: Some(epoch_id),
            tokens_freed: None,
        };
        let _ = append_persistent_event_in_tx!(
            tx,
            sid.as_str(),
            next_seq,
            ctx_ev_id.as_str(),
            now_ms,
            None::<&str>,
            None::<&str>,
            ctx_ev
        )?;
        events_out.push((next_seq, ctx_ev));

        tx.execute(
            "UPDATE stream SET last_seq = ?1 WHERE id = ?2",
            (next_seq as i64, sid.as_str()),
        )?;
        tx.execute(
            "UPDATE session SET updated_at_ms = ?1 WHERE id = ?2",
            (now_ms, sid.as_str()),
        )?;

        Ok((pin_seq_val, events_out))
    })?;

    *tower_engine = working_engine;
    window_messages.clone_from_slice(&working_msgs);

    Ok(PinToggleOutcome {
        session_id: session_id.clone(),
        target_kind,
        target_id: target_id.to_string(),
        pinned,
        changed,
        seq: pin_seq,
        persisted_events,
    })
}

/// 在 Store 单写事务中同步落盘一条结构化笔记（返回前即可重放）。
/// Persist a ledger note in Store before returning to caller.
pub fn execute_store_record_note(
    store: &Store,
    session_id: &SessionId,
    note: &LedgerNoteEntry,
) -> Result<Vec<(u64, PersistentEvent)>, RuntimeError> {
    let now_ms = now_unix_ms();
    let sid = session_id.clone();
    let note = note.clone();

    store
        .write_with(move |tx, _| {
            let mut s_stmt = tx.prepare("SELECT last_seq FROM stream WHERE id = ?1")?;
            let mut s_rows = s_stmt.query((sid.as_str(),))?;
            let Some(s_row) = s_rows.next()? else {
                return Err(StoreError::NotFound {
                    entity: "stream",
                    id: sid.0,
                });
            };
            let mut next_seq = s_row.get::<_, i64>(0)? as u64;
            drop(s_rows);
            drop(s_stmt);

            next_seq += 1;
            let ev_id = next_uid("ev-note-rpc");
            let ev = PersistentEvent::NoteRecorded {
                note_id: NoteId(note.id.clone()),
                session_id: sid.clone(),
                kind: note.kind.clone(),
                task_key: note.task_key.clone(),
                status: note.status.clone(),
                content: note.content.clone(),
                evidence_seq: note.evidence_seq,
                evidence_status: None,
                is_pinned: note.is_pinned,
                source: NoteSource::UserRpc,
            };
            let _ = append_persistent_event_in_tx!(
                tx,
                sid.as_str(),
                next_seq,
                ev_id.as_str(),
                now_ms,
                None::<&str>,
                None::<&str>,
                ev
            )?;
            if let Some(seq) = note.evidence_seq {
                harness_store::part_compaction::materialize_seq(tx, sid.as_str(), seq)?;
            }
            tx.execute(
                "INSERT OR REPLACE INTO ledger_note (
                    id, session_id, kind, task_key, status, content,
                    evidence_seq, is_pinned, source_event_id, created_at_ms, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                (
                    note.id.as_str(),
                    sid.as_str(),
                    note.kind.as_str(),
                    note.task_key.as_deref(),
                    note.status.as_deref(),
                    note.content.as_str(),
                    note.evidence_seq.map(|v| v as i64),
                    i64::from(note.is_pinned),
                    ev_id.as_str(),
                    now_ms,
                    now_ms,
                ),
            )?;
            tx.execute(
                "UPDATE stream SET last_seq = ?1 WHERE id = ?2",
                (next_seq as i64, sid.as_str()),
            )?;
            tx.execute(
                "UPDATE session SET updated_at_ms = ?1 WHERE id = ?2",
                (now_ms, sid.as_str()),
            )?;
            Ok(vec![(next_seq, ev)])
        })
        .map_err(RuntimeError::from)
}

/// 在 Store 单写事务中同步落盘热文件工作集条目的更新（返回前即可重放）。
/// Persist a hot-file workset entry in Store before returning to caller.
pub fn execute_store_upsert_hot_file(
    store: &Store,
    session_id: &SessionId,
    file: &HotFileEntry,
) -> Result<Vec<(u64, PersistentEvent)>, RuntimeError> {
    execute_store_upsert_hot_files(store, session_id, std::slice::from_ref(file))
}

/// 在 Store 单写事务中批量落盘热文件工作集条目更新（合并为单事务写入）。
/// Persist a batch of hot-file workset entries in Store in a single write transaction.
pub fn execute_store_upsert_hot_files(
    store: &Store,
    session_id: &SessionId,
    files: &[HotFileEntry],
) -> Result<Vec<(u64, PersistentEvent)>, RuntimeError> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let now_ms = now_unix_ms();
    let sid = session_id.clone();
    let files = files.to_vec();

    store
        .write_with(move |tx, _| {
            let mut s_stmt = tx.prepare("SELECT last_seq FROM stream WHERE id = ?1")?;
            let mut s_rows = s_stmt.query((sid.as_str(),))?;
            let Some(s_row) = s_rows.next()? else {
                return Err(StoreError::NotFound {
                    entity: "stream",
                    id: sid.0,
                });
            };
            let mut next_seq = s_row.get::<_, i64>(0)? as u64;
            drop(s_rows);
            drop(s_stmt);

            let workspace_id: String = tx.query_row(
                "SELECT workspace_id FROM session WHERE id = ?1",
                (sid.as_str(),),
                |r| r.get(0),
            )?;

            let mut events = Vec::with_capacity(files.len());
            for file in files {
                let path_key = file.path_display.replace('\\', "/").to_lowercase();
                // 调用方（在线 Actor）已完成唯一一次合并：此处与事件载荷都原样写入，
                // 不再参照库内旧行的 is_pinned 二次合并，避免表行/事件与在线内存状态分叉。
                // The live actor already performed the single merge: persist the payload verbatim so the
                // table row, the event payload, and the online state can never disagree.

                let blob_hash = if file.rev_short.is_empty() {
                    "hotfile"
                } else {
                    file.rev_short.as_str()
                };

                tx.execute(
                    "INSERT INTO file_workset (
                        workspace_id, session_id, path_key, path_display,
                        current_blob_hash, rev_short, last_touched_seq, is_hot, is_pinned, updated_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, ?9)
                     ON CONFLICT(session_id, path_key) DO UPDATE SET
                        path_display = excluded.path_display,
                        current_blob_hash = excluded.current_blob_hash,
                        rev_short = excluded.rev_short,
                        last_touched_seq = excluded.last_touched_seq,
                        is_hot = 1,
                        is_pinned = excluded.is_pinned,
                        updated_at_ms = excluded.updated_at_ms",
                    (
                        workspace_id.as_str(),
                        sid.as_str(),
                        path_key.as_str(),
                        file.path_display.as_str(),
                        blob_hash,
                        file.rev_short.as_str(),
                        file.last_touched_seq as i64,
                        i64::from(file.is_pinned),
                        now_ms,
                    ),
                )?;

                next_seq += 1;
                let ev_id = next_uid("ev-hotfile");
                let ev = PersistentEvent::SessionChanged {
                    session_id: sid.clone(),
                    patch: json!({ "hot_file": file }),
                    revision_reason: "hot_file_upsert".to_string(),
                };
                let _ = append_persistent_event_in_tx!(
                    tx,
                    sid.as_str(),
                    next_seq,
                    ev_id.as_str(),
                    now_ms,
                    None::<&str>,
                    None::<&str>,
                    ev
                )?;
                events.push((next_seq, ev));
            }
            tx.execute(
                "UPDATE stream SET last_seq = ?1 WHERE id = ?2",
                (next_seq as i64, sid.as_str()),
            )?;
            tx.execute(
                "UPDATE session SET updated_at_ms = ?1 WHERE id = ?2",
                (now_ms, sid.as_str()),
            )?;
            Ok(events)
        })
        .map_err(RuntimeError::from)
}

/// 查询目标微事务区间 (basis_checkpoint, now] 内真实的 applied 文件变更与最近批次预检状态。
/// Query real applied file changes and latest preflight status inside target micro-tx (basis, now].
pub fn query_tx_writes_and_preflight(
    store: &Store,
    session_id: &SessionId,
    basis_checkpoint: Option<&CheckpointEntry>,
) -> Result<TxAuditStatus, RuntimeError> {
    let sid = session_id.0.clone();
    let cut_gseq = basis_checkpoint
        .map(|c| c.through_gseq as i64)
        .unwrap_or(0);

    store
        .read_with(move |conn| {
            let has_applied_file_writes: bool = conn.query_row(
                "SELECT EXISTS(
                    SELECT 1
                    FROM file_change fc
                    JOIN event e ON e.gseq = fc.prepared_gseq
                    WHERE fc.workspace_id = (SELECT workspace_id FROM session WHERE id = ?1)
                      AND (e.stream_id = ?1 OR e.stream_id = 'global')
                      AND fc.phase = 'applied'
                      AND COALESCE(fc.completed_gseq, fc.prepared_gseq) > ?2
                 )",
                (sid.as_str(), cut_gseq),
                |r| r.get::<_, i64>(0),
            )? != 0;

            let mut pf_stmt = conn.prepare(
                "SELECT payload_json
                 FROM event
                 WHERE stream_id = ?1 AND gseq > ?2 AND type = 'preflight.checked'
                 ORDER BY gseq DESC
                 LIMIT 1",
            )?;
            let mut pf_rows = pf_stmt.query((sid.as_str(), cut_gseq))?;
            let mut preflight_status = PreflightGateStatus::NotRun;
            let mut saw_preflight_event = false;
            if let Some(row) = pf_rows.next()? {
                saw_preflight_event = true;
                let payload_str: String = row.get(0)?;
                if let Ok(payload_val) = serde_json::from_str::<Value>(&payload_str) {
                    if let Ok(ev) = serde_json::from_value::<PersistentEvent>(json!({
                        "type": "preflight.checked",
                        "data": payload_val,
                    })) {
                        if let PersistentEvent::PreflightChecked {
                            tier1_syntax_passed,
                            tier2_compile_status,
                            ..
                        } = ev
                        {
                            preflight_status = if (!tier1_syntax_passed && tier2_compile_status == PreflightCompileStatus::Passed)
                                || tier2_compile_status == PreflightCompileStatus::Failed
                            {
                                PreflightGateStatus::Failed {
                                    diagnostics: Vec::new(),
                                }
                            } else if tier2_compile_status == PreflightCompileStatus::Skipped {
                                PreflightGateStatus::SkippedTimeout
                            } else {
                                PreflightGateStatus::Passed
                            };
                        }
                    }
                }
            }
            drop(pf_rows);
            drop(pf_stmt);

            if !saw_preflight_event {
                let mut fc_pf_stmt = conn.prepare(
                    "SELECT fc.preflight_status
                     FROM file_change fc
                     JOIN event e ON e.gseq = fc.prepared_gseq
                     WHERE fc.workspace_id = (SELECT workspace_id FROM session WHERE id = ?1)
                       AND (e.stream_id = ?1 OR e.stream_id = 'global')
                       AND fc.phase != 'restored'
                       AND COALESCE(fc.completed_gseq, fc.prepared_gseq) > ?2
                     ORDER BY COALESCE(fc.completed_gseq, fc.prepared_gseq) DESC
                     LIMIT 1",
                )?;
                let mut fc_pf_rows = fc_pf_stmt.query((sid.as_str(), cut_gseq))?;
                if let Some(row) = fc_pf_rows.next()? {
                    let st: String = row.get(0)?;
                    preflight_status = match st.as_str() {
                        "failed" => PreflightGateStatus::Failed {
                            diagnostics: Vec::new(),
                        },
                        "passed" | "skipped" => PreflightGateStatus::Passed,
                        _ => PreflightGateStatus::NotRun,
                    };
                }
            }

            Ok(TxAuditStatus {
                has_applied_file_writes,
                preflight_status,
            })
        })
        .map_err(RuntimeError::from)
}

/// 在单写事务中提交回合产出的消息、内联笔记与封口检查点（供重启后事件重建）。
/// Commit turn messages, extracted notes, and a sealed checkpoint in one single-write transaction.
pub fn persist_turn_commit(
    store: &Store,
    req: &mut StoreTurnCommitRequest,
) -> Result<TurnCommitOutcome, RuntimeError> {
    persist_turn_commit_with_notifications(store, req, None, None)
}

pub(crate) struct NotificationTurnCommit {
    pub ids: Vec<String>,
    pub started: PersistentEvent,
    pub finished: PersistentEvent,
    pub pause_wakes: bool,
    pub quota_recovery_scheduled: bool,
}

// Both a turn seal and an in-flight step commit publish exactly the same canonical message format.
macro_rules! append_canonical_message {
    ($tx:ident, $root:ident, $sid:ident, $run:ident, $now:ident, $seq:ident, $max:ident, $events:ident, $msg:ident) => {{
                $seq += 1;
                $msg.seq = $seq;
                let updated_bytes = serde_json::to_vec($msg)?;
                let body_ref = insert_blob_in_tx!(
                $tx,
                $root,
                    &updated_bytes,
                    "application/json",
                    $now
                )?;
                let ev_id = next_uid("ev-msg");
                let note_ids: Vec<NoteId> = $msg
                    .extracted_notes
                    .iter()
                    .enumerate()
                    .map(|(i, _)| NoteId(format!("note-{}-{}", $msg.id.0, i + 1)))
                    .collect();
                let ev = PersistentEvent::MessageFinalized {
                    message_id: $msg.id.clone(),
                    role: $msg.role,
                    content_ref: body_ref.clone(),
                    extracted_notes: note_ids,
                    finish: if $msg.complete { "stop" } else { "partial" }.to_string(),
                    complete: $msg.complete,
                };
                let gseq = append_persistent_event_in_tx!(
                    $tx,
                    $sid.as_str(),
                    $seq,
                    ev_id.as_str(),
                    $now,
                    None::<&str>,
                    Some($run.as_str()),
                    ev
                )?;
                $max = $max.max(gseq);

                let db_role = match $msg.role {
                    Role::User => "user",
                    Role::Assistant => "assistant",
                    Role::Tool => "tool",
                    Role::System => "system_squash",
                };
                $tx.execute(
                    "INSERT OR IGNORE INTO message (
                        id, session_id, run_id, role, finalized_seq, body_hash,
                        skeletal_summary, is_pinned, complete, source_event_id, raw_thinking_tokens
                     ) VALUES (?1, ?2, NULL, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                     ON CONFLICT(id) DO UPDATE SET finalized_seq=excluded.finalized_seq,body_hash=excluded.body_hash,skeletal_summary=excluded.skeletal_summary,complete=excluded.complete,source_event_id=excluded.source_event_id,raw_thinking_tokens=excluded.raw_thinking_tokens",
                    (
                        $msg.id.as_str(),
                        $sid.as_str(),
                        db_role,
                        $seq as i64,
                        body_ref.blake3.as_str(),
                        $msg.skeletal_summary.as_str(),
                        i64::from($msg.is_pinned),
                        i64::from($msg.complete),
                        ev_id.as_str(),
                        $msg.native_items.iter().rev().find(|i|i.kind=="token_usage")
                            .and_then(|i|i.payload["reasoning_tokens"].as_u64()).unwrap_or(0).min(i64::MAX as u64) as i64,
                    ),
                )?;
                $events.push(($seq, ev));
    }};
}

/// Commit step delivery independently of the run's eventual checkpoint. No file
/// cut, synthetic assistant message, epoch transition, or second usage entry.
pub(crate) fn persist_input_dispatch(
    store: &Store,
    sid: SessionId,
    run_id: RunId,
    mut messages: Vec<Message>,
    records: Vec<(harness_types::InputId, MessageId)>,
    step_id: harness_types::StepId,
    phase: crate::input_dispatch::DispatchPhase,
) -> Result<(Vec<Message>, Vec<PersistentEvent>, u64), StoreError> {
    store.write_with(move |tx, tx_root_dir| {
        let now_ms = crate::actor::now_unix_ms_actor();
        let mut next_seq: u64 = tx.query_row("SELECT last_seq FROM stream WHERE id=?1", [sid.as_str()], |r| r.get(0))?;
        let mut max_gseq = 0;
        let mut events_out = Vec::new();
        let segment_ref = if phase == crate::input_dispatch::DispatchPhase::Claim {
            Some(insert_blob_in_tx!(tx, tx_root_dir, &serde_json::to_vec(&messages)?, "application/json", now_ms)?)
        } else { None };
        if phase == crate::input_dispatch::DispatchPhase::Commit {
            for msg in &mut messages {
                append_canonical_message!(tx, tx_root_dir, sid, run_id, now_ms, next_seq, max_gseq, events_out, msg);
            }
        }
        let _ = max_gseq;
        for (input_id, message_id) in records {
            let event = match &phase {
                crate::input_dispatch::DispatchPhase::Claim => PersistentEvent::InputDispatching {
                    input_id, run_id: run_id.clone(), message_id, step_id: step_id.clone(),
                    segment_ref: segment_ref.clone().expect("claim has segment"),
                },
                crate::input_dispatch::DispatchPhase::Commit => PersistentEvent::InputDelivered {
                    input_id, run_id: run_id.clone(), effective_at: harness_types::events::EffectiveAt::NextStep,
                    message_id: Some(message_id), step_id: Some(step_id.clone()), backend_ack_ref: None,
                },
                crate::input_dispatch::DispatchPhase::Uncertain => PersistentEvent::InputUncertain {
                    input_id, run_id: run_id.clone(), step_id: step_id.clone(),
                },
            };
            next_seq += 1;
            let ev_id = next_uid("ev-input");
            append_persistent_event_in_tx!(tx, sid.as_str(), next_seq, ev_id.as_str(), now_ms,
                None::<&str>, Some(run_id.as_str()), event)?;
            events_out.push((next_seq, event));
        }
        tx.execute("UPDATE stream SET last_seq=?2 WHERE id=?1", (sid.as_str(), next_seq))?;
        Ok((messages, events_out.into_iter().map(|(_, event)| event).collect(), next_seq))
    })
}

pub(crate) fn persist_turn_commit_with_notifications(
    store: &Store,
    req: &mut StoreTurnCommitRequest,
    notification: Option<NotificationTurnCommit>,
    deferred_job_receipts: Option<(MessageId, Vec<String>)>,
) -> Result<TurnCommitOutcome, RuntimeError> {
    let sid = req.session_id.clone();
    let run_id = req.run_id.clone();
    let now_ms = req.at_ms;
    let cp_id = req.checkpoint_id.clone();
    let is_tx_start = req.is_tx_start;
    let has_applied_writes = req.has_applied_writes;
    let preflight_status = req.preflight_status;
    let mark_tx_start_cp_id = req.mark_tx_start_checkpoint_id.clone();
    let last_cache_activity_ms = req.last_cache_activity_ms;
    let last_canonical_input_usage = req.last_canonical_input_usage;
    let epoch_no = req.tower_state.epoch_no;
    let mut messages = req.messages.clone();
    let prior_messages = req.prior_window_messages.clone();
    let notes = req.extracted_notes.clone();
    let mut tower_state = req.tower_state.clone();
    // 订阅桥接仅保存已观察的工具闭合锚点 / Only observed tool-closed subscription anchors are persisted.
    let anchor_key = format!("backend_anchor:{}:{}", sid.as_str(), run_id.as_str());
    let backend_ref: Option<String> = store.read_with(|c| {
        let mut q = c.prepare("SELECT json_extract(value_json, '$.anchor') FROM meta WHERE key=?1")?;
        let mut rows = q.query([anchor_key])?;
        Ok(if let Some(row) = rows.next()? { row.get(0)? } else { None })
    })?;

    let (final_seq, persisted_events, updated_messages, sealed_cp, job_wakes_resumed) =
        store.write_with(move |tx, tx_root_dir| {
            let mut s_stmt = tx.prepare("SELECT last_seq FROM stream WHERE id = ?1")?;
            let mut s_rows = s_stmt.query((sid.as_str(),))?;
            let Some(s_row) = s_rows.next()? else {
                return Err(StoreError::NotFound {
                    entity: "stream",
                    id: sid.0,
                });
            };
            let mut next_seq = s_row.get::<_, i64>(0)? as u64;
            drop(s_rows);
            drop(s_stmt);

            if let (Some(at),Some(identity))=(last_cache_activity_ms,messages.iter().rev().flat_map(|m|m.native_items.iter().rev()).find(|i|i.kind=="request_backend")) {
                let ttl=identity.payload["ttl_secs"].as_u64().unwrap_or(0).saturating_mul(1000).min(i64::MAX as u64) as i64;
                let record=json!({"provider_id":identity.payload["provider_id"],"kind":identity.payload["kind"],"at_ms":at,"expires_at_ms":at.saturating_add(ttl)});
                tx.execute("INSERT INTO meta(key,value_json) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",(format!("cache_activity:{}",sid.as_str()),record.to_string()))?;
            }
            let mut events_out = Vec::new();
            // Provider ingress usually persists run.started. Early failures may not reach it.
            if let Some(wake) = &notification {
                let started: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND run_id=?2 AND type='run.started')",
                    (sid.as_str(), run_id.as_str()), |row| row.get(0),
                )?;
                if !started {
                    next_seq += 1;
                    let event_id = next_uid("ev-wake-start");
                    append_persistent_event_in_tx!(tx, sid.as_str(), next_seq, event_id.as_str(), now_ms,
                        None::<&str>, Some(run_id.as_str()), wake.started)?;
                    let started_event = serde_json::to_value(&wake.started)?;
                    harness_store::metering::project_event_in_tx(tx, sid.as_str(), "run.started",
                        Some(run_id.as_str()), &started_event["data"], now_ms)?;
                }
            }
            let mut max_gseq: u64 = tx.query_row(
                "SELECT COALESCE(MAX(gseq), 0) FROM event",
                (),
                |r| r.get::<_, i64>(0),
            )? as u64;

            for msg in messages.iter_mut() {
                append_canonical_message!(tx, tx_root_dir, sid, run_id, now_ms, next_seq, max_gseq, events_out, msg);
            }

            for note in &notes {
                next_seq += 1;
                let ev_id = next_uid("ev-note");
                let ev = PersistentEvent::NoteRecorded {
                    note_id: NoteId(note.id.clone()),
                    session_id: sid.clone(),
                    kind: note.kind.clone(),
                    task_key: note.task_key.clone(),
                    status: note.status.clone(),
                    content: note.content.clone(),
                    evidence_seq: note.evidence_seq,
                    evidence_status: messages.iter().flat_map(|m|&m.extracted_notes).find(|n|n.content==note.content && n.task_key==note.task_key).and_then(|n|n.evidence_status.clone()),
                    is_pinned: note.is_pinned,
                    source: NoteSource::InlineNote,
                };
                let gseq = append_persistent_event_in_tx!(
                    tx,
                    sid.as_str(),
                    next_seq,
                    ev_id.as_str(),
                    now_ms,
                    None::<&str>,
                    Some(run_id.as_str()),
                    ev
                )?;
                max_gseq = max_gseq.max(gseq);
                if let Some(seq) = note.evidence_seq {
                    harness_store::part_compaction::materialize_seq(tx, sid.as_str(), seq)?;
                }
                tx.execute(
                    "INSERT OR REPLACE INTO ledger_note (
                        id, session_id, kind, task_key, status, content,
                        evidence_seq, is_pinned, source_event_id, created_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    (
                        note.id.as_str(),
                        sid.as_str(),
                        note.kind.as_str(),
                        note.task_key.as_deref(),
                        note.status.as_deref(),
                        note.content.as_str(),
                        note.evidence_seq.map(|v| v as i64),
                        i64::from(note.is_pinned),
                        ev_id.as_str(),
                        now_ms,
                        now_ms,
                    ),
                )?;
                events_out.push((next_seq, ev));

                if let Some(existing) = tower_state.notes.iter_mut().find(|n| n.id == note.id) {
                    *existing = note.clone();
                } else {
                    tower_state.notes.push(note.clone());
                }
            }

            if let Some(pf_status) = preflight_status {
                let workspace_id: String = tx.query_row(
                    "SELECT workspace_id FROM session WHERE id = ?1",
                    (sid.as_str(),),
                    |r| r.get(0),
                )?;
                next_seq += 1;
                let ev_id = next_uid("ev-preflight");
                let ev = PersistentEvent::PreflightChecked {
                    call_id: CallId(next_uid("call-pf")),
                    workspace_id: WorkspaceId(workspace_id),
                    // The turn aggregate only carries overall status; skipped is not evidence of a syntax check.
                    tier1_syntax_passed: pf_status == PreflightCompileStatus::Passed,
                    tier2_compile_status: pf_status,
                    diagnostics_summary: None,
                    duration_ms: 0,
                };
                let gseq = append_persistent_event_in_tx!(
                    tx,
                    sid.as_str(),
                    next_seq,
                    ev_id.as_str(),
                    now_ms,
                    None::<&str>,
                    Some(run_id.as_str()),
                    ev
                )?;
                max_gseq = max_gseq.max(gseq);
                events_out.push((next_seq, ev));
            }

            if let Some(ref mark_cp_id) = mark_tx_start_cp_id {
                next_seq += 1;
                let ev_id = next_uid("ev-tx-start");
                let ev = PersistentEvent::SessionChanged {
                    session_id: sid.clone(),
                    patch: json!({ "tx_start_checkpoint_id": mark_cp_id.0 }),
                    revision_reason: "tx_start_marked".to_string(),
                };
                let gseq = append_persistent_event_in_tx!(
                    tx,
                    sid.as_str(),
                    next_seq,
                    ev_id.as_str(),
                    now_ms,
                    None::<&str>,
                    Some(run_id.as_str()),
                    ev
                )?;
                max_gseq = max_gseq.max(gseq);
                tx.execute(
                    "UPDATE checkpoint SET is_tx_start = 1 WHERE id = ?1 AND session_id = ?2",
                    (mark_cp_id.as_str(), sid.as_str()),
                )?;
                events_out.push((next_seq, ev));
            }

            // 写入 CheckpointSealed + ContextSpecPayload（含完整窗口历史，保证重启/回退精确恢复）。
            let mut full_window = prior_messages;
            for msg in &messages {
                if let Some(existing) = full_window.iter_mut().find(|m| m.id == msg.id) {
                    *existing = msg.clone();
                } else {
                    full_window.push(msg.clone());
                }
            }
            let effective_tx_start = mark_tx_start_cp_id
                .clone()
                .or_else(|| if is_tx_start { Some(cp_id.clone()) } else { None });
            let spec = build_context_spec_payload(
                &tower_state,
                ContextActivationReason::Initial,
                full_window,
                None,
                Some(next_seq),
                Some(max_gseq),
                effective_tx_start.clone(),
                last_cache_activity_ms,
                last_canonical_input_usage,
            );
            let spec_bytes = serde_json::to_vec(&spec)?;
            let spec_ref = insert_blob_in_tx!(
                tx,
                tx_root_dir,
                &spec_bytes,
                "application/json",
                now_ms
            )?;

            next_seq += 1;
            let cp_through_seq = next_seq;
            let cp_ev_id = next_uid("ev-ckpt-turn");
            let cp_ev = PersistentEvent::CheckpointSealed {
                checkpoint_id: cp_id.clone(),
                through_seq: cp_through_seq,
                context_hash: spec_ref.blake3.clone(),
                backend_checkpoint_ref: backend_ref.clone(),
                file_change_cut: max_gseq.to_string(),
                is_tx_start,
            };
            let cp_gseq = append_persistent_event_in_tx!(
                tx,
                sid.as_str(),
                cp_through_seq,
                cp_ev_id.as_str(),
                now_ms,
                None::<&str>,
                Some(run_id.as_str()),
                cp_ev
            )?;
            events_out.push((cp_through_seq, cp_ev));

            tx.execute(
                "INSERT INTO checkpoint (
                    id, session_id, through_seq, through_gseq, epoch_no,
                    basis_checkpoint_id, context_spec_hash, context_hash,
                    file_change_cut, is_tx_start, has_applied_writes, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, ?7, ?8, ?9, ?10, ?11)",
                (
                    cp_id.as_str(),
                    sid.as_str(),
                    cp_through_seq as i64,
                    cp_gseq as i64,
                    epoch_no as i64,
                    spec_ref.blake3.as_str(),
                    spec_ref.blake3.as_str(),
                    max_gseq as i64,
                    i64::from(is_tx_start),
                    i64::from(has_applied_writes),
                    now_ms,
                ),
            )?;

            tx.execute(
                "UPDATE stream SET last_seq = ?1 WHERE id = ?2",
                (cp_through_seq as i64, sid.as_str()),
            )?;
            if let Some(ref tx_cp_id) = effective_tx_start {
                tx.execute(
                    "UPDATE session SET active_checkpoint_id = ?1, tx_start_checkpoint_id = ?2, updated_at_ms = ?3 WHERE id = ?4",
                    (cp_id.as_str(), tx_cp_id.as_str(), now_ms, sid.as_str()),
                )?;
            } else {
                tx.execute(
                    "UPDATE session SET active_checkpoint_id = ?1, updated_at_ms = ?2 WHERE id = ?3",
                    (cp_id.as_str(), now_ms, sid.as_str()),
                )?;
            }

            let entry = CheckpointEntry {
                checkpoint_id: cp_id,
                through_seq: cp_through_seq,
                through_gseq: cp_gseq,
                epoch_no,
                file_change_cut: max_gseq,
                is_tx_start,
                context_hash: spec_ref.blake3,
                backend_checkpoint_ref: backend_ref,
                has_applied_writes,
                preflight_status,
            };

            let pause_wakes = notification.as_ref().is_some_and(|wake| wake.pause_wakes);
            let pause_key = format!("job_wake_paused:{sid}");
            if pause_wakes {
                // A fresh provider-fault pause re-arms a pause that quota recovery had taken over ('"quota"').
                tx.execute("INSERT INTO meta(key,value_json) VALUES (?1,'true') ON CONFLICT(key) DO UPDATE SET value_json='true'", [&pause_key])?;
            }
            let deferred = deferred_job_receipts.as_ref().map(|(message_id, ids)| (Some(message_id), ids));
            let automatic = notification.as_ref().map(|wake| (None, &wake.ids));
            for (message_id, id) in automatic.into_iter().chain(deferred).flat_map(|(message_id, ids)| ids.iter().map(move |id| (message_id, id))) {
                // A failed wake still establishes the file checkpoint, but must not
                // acknowledge model delivery. Later delivery does not move that cutoff.
                let mut q = tx.prepare("SELECT json_extract(n.payload,'$.job_id') FROM job_notification n JOIN job j
                    ON j.id=json_extract(n.payload,'$.job_id') AND j.session_id=n.session_id
                    WHERE n.id=?1 AND n.session_id=?2 AND n.kind='job.bridge' AND n.delivered_at IS NULL
                      AND COALESCE(json_extract(j.result_json,'$.attribution'),'')<>'assigned'")?;
                let mut rows = q.query((id, sid.as_str()))?;
                let job_id: Option<String> = rows.next()?.map(|row| row.get(0)).transpose()?;
                if let Some(job_id) = job_id {
                    tx.execute(
                        "UPDATE file_change SET attributed_gseq=?3 WHERE phase='applied'
                         AND json_extract(metadata_json,'$.bridge_job_id')=?1
                         AND EXISTS(SELECT 1 FROM event WHERE gseq=file_change.prepared_gseq AND stream_id IN (?2,'global'))",
                        (&job_id, sid.as_str(), max_gseq),
                    )?;
                    tx.execute(
                        "UPDATE job SET result_json=json_set(result_json,
                         '$.attribution','assigned','$.notification_run_id',?3,'$.checkpoint_id',?4)
                         WHERE id=?1 AND session_id=?2 AND result_json IS NOT NULL",
                        (&job_id, sid.as_str(), run_id.as_str(), entry.checkpoint_id.as_str()),
                    )?;
                }
                if !pause_wakes {
                    if let Some(message_id) = message_id {
                        harness_store::job_notifications::mark_deferred_job_notification_delivered(tx, sid.as_str(), id, now_ms, message_id.as_str())?;
                    } else {
                        let parked = if notification.as_ref().is_some_and(|wake| wake.quota_recovery_scheduled) {
                            // Keep ordinary job results for a real user turn. A rejected quota
                            // notice is superseded by the already-persisted recovery.
                            tx.execute("UPDATE job_notification SET payload=json_set(payload,'$.deferred_until_user',json('true'))
                                WHERE id=?1 AND session_id=?2 AND delivered_at IS NULL AND kind NOT LIKE 'quota.%'", (id, sid.as_str()))? != 0
                        } else { false };
                        if !parked { harness_store::mark_job_notification_delivered_in_tx(tx, id, now_ms)?; }
                    }
                }
            }
            let job_wakes_resumed = deferred_job_receipts.is_some() && tx.execute("DELETE FROM meta WHERE key=?1", [&pause_key])? != 0;
            if job_wakes_resumed {
                harness_store::job_notifications::settle_consumed_quota_resumes_in_tx(tx, sid.as_str(), now_ms)?;
                // Rows left over from the paused backlog stay queued for the next real input.
                // A new result enqueued after this transaction can use the normal wake path.
                tx.execute("UPDATE job_notification SET payload=json_set(payload,'$.deferred_until_user',json('true'))
                    WHERE session_id=?1 AND delivered_at IS NULL AND kind NOT LIKE 'quota.%'
                      AND NOT COALESCE(json_extract(payload,'$.deferred_until_user'),0)", [sid.as_str()])?;
            }
            if let Some(wake) = notification {
                let mut finished = wake.finished;
                if let PersistentEvent::RunFinished { status, usage, .. } = &mut finished {
                    harness_store::metering::project_event_in_tx(tx, sid.as_str(), "run.finished",
                        Some(run_id.as_str()), &json!({"status":status}), now_ms)?;
                    *usage = harness_store::metering::summarize_run_usage_in_tx(tx, run_id.as_str())?;
                }
                next_seq += 1;
                let event_id = next_uid("ev-wake-finish");
                append_persistent_event_in_tx!(tx, sid.as_str(), next_seq, event_id.as_str(), now_ms,
                    None::<&str>, Some(run_id.as_str()), finished)?;
                tx.execute("UPDATE stream SET last_seq=?2 WHERE id=?1", (sid.as_str(), next_seq))?;
                tx.execute("UPDATE session SET active_tier=baseline_tier,state=CASE WHEN EXISTS(SELECT 1 FROM event e
                    WHERE e.stream_id=?1 AND e.type='run.started' AND NOT EXISTS(SELECT 1 FROM event f
                    WHERE f.stream_id=e.stream_id AND f.run_id=e.run_id AND f.type='run.finished')) THEN 'running' ELSE 'idle' END,
                    updated_at_ms=?2 WHERE id=?1 AND state IN ('idle','running')", (sid.as_str(), now_ms))?;
                events_out.push((next_seq, finished));
            }
            Ok((next_seq, events_out, messages, entry, job_wakes_resumed))
        })?;

    req.messages = updated_messages;
    Ok(TurnCommitOutcome {
        job_wakes_resumed,
        final_seq,
        checkpoint: sealed_cp,
        persisted_events,
    })
}

fn decode_message_from_blob(
    store: &Store,
    message_id: &MessageId,
    role: Role,
    seq: u64,
    content_ref: &BlobRef,
    complete: bool,
) -> Result<Message, RuntimeError> {
    let Some(bytes) = store.get_blob(&content_ref.blake3)? else {
        return Ok(Message {
            id: message_id.clone(),
            seq,
            role,
            blocks: Vec::new(),
            extracted_notes: Vec::new(),
            skeletal_summary: String::new(),
            canonical_bytes_ref: None,
            source: Provenance::CoreSynthetic,
            is_pinned: false,
            complete,
            native_items: Vec::new(),
        });
    };

    if content_ref.media_type == "application/json" {
        if let Ok(mut msg) = serde_json::from_slice::<Message>(&bytes) {
            msg.seq = seq;
            msg.id = message_id.clone();
            return Ok(msg);
        }
        if let Ok(blocks) = serde_json::from_slice::<Vec<Block>>(&bytes) {
            return Ok(Message {
                id: message_id.clone(),
                seq,
                role,
                blocks,
                extracted_notes: Vec::new(),
                skeletal_summary: String::new(),
                canonical_bytes_ref: None,
                source: Provenance::CoreSynthetic,
                is_pinned: false,
                complete,
                native_items: Vec::new(),
            });
        }
    }

    let text = String::from_utf8_lossy(&bytes).into_owned();
    Ok(Message {
        id: message_id.clone(),
        seq,
        role,
        blocks: vec![Block::Text { text }],
        extracted_notes: Vec::new(),
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: Provenance::CoreSynthetic,
        is_pinned: false,
        complete,
        native_items: Vec::new(),
    })
}

// 提醒去重和待发提示只属于当前窗口，包括规格缺失的降级路径。
// Advice deduplication and pending prompts belong only to the current epoch, even without a spec.
fn apply_epoch_into_tower_state(epoch_id: EpochId, tower_state: &mut TowerStateSnapshot) {
    if tower_state.epoch_id != epoch_id {
        tower_state.handoff_advice_level = 0;
        tower_state.handoff_advice_prompt = None;
    }
    tower_state.epoch_id = epoch_id;
}

fn apply_spec_into_tower_state(spec: ContextSpecPayload, tower_state: &mut TowerStateSnapshot) -> Vec<Message> {
    apply_epoch_into_tower_state(spec.epoch_id, tower_state);
    tower_state.epoch_no = spec.epoch_no;
    tower_state.sealed_layer3_text = spec.sealed_layer3_text;
    tower_state.core_ledger_summary = spec.core_ledger_summary;
    tower_state.pinned_items = spec.pinned_items;
    tower_state.notes = spec.notes;
    tower_state.hot_files = spec.hot_files;
    tower_state.chapter_cards = spec.chapter_cards;
    tower_state.recent_skeletal_history = spec.recent_skeletal_history;
    if spec.last_prefix_blake3.is_some() {
        tower_state.last_prefix_blake3 = spec.last_prefix_blake3;
    }
    if spec.last_canonical_blake3.is_some() {
        tower_state.last_canonical_blake3 = spec.last_canonical_blake3;
    }
    spec.active_messages
}

/// 纯粹从 Store 的事件流与内容寻址 Blob 重建完整会话上下文状态（窗口消息、抽骨塔、Pin、章节卡、检查点与文件变更）。
/// Reconstruct complete session context state purely by replaying Store events & content-addressed blobs.
pub fn reconstruct_session_context_from_events(
    store: &Store,
    session_id: &SessionId,
) -> Result<ReconstructedSessionContext, RuntimeError> {
    reconstruct_session_context_up_to(store, session_id, None, None)
}

/// 将会话事件流精确重放至指定切点 (max_seq / max_gseq)，用于启动恢复及 Context/Both 回退历史重建。
/// Replay session events strictly up to an optional cut point (max_seq / max_gseq).
pub fn reconstruct_session_context_up_to(
    store: &Store,
    session_id: &SessionId,
    max_seq: Option<u64>,
    max_gseq: Option<u64>,
) -> Result<ReconstructedSessionContext, RuntimeError> {
    let bounds = harness_store::part_compaction::EventBounds {
        through_gseq: max_gseq,
        through_seq: if max_gseq.is_none() { max_seq } else { None },
        ..Default::default()
    };
    let (cp_writes_map, mut last_seq, events) = store.read_with(|conn| {
        let snapshot = conn.unchecked_transaction()?;
        let mut stmt = snapshot.prepare("SELECT id, has_applied_writes FROM checkpoint WHERE session_id = ?1")?;
        let mut rows = stmt.query([session_id.as_str()])?;
        let mut writes = BTreeMap::<String, bool>::new();
        while let Some(row) = rows.next()? {
            writes.insert(row.get(0)?, row.get::<_, i64>(1)? != 0);
        }
        let (last_seq, events) = harness_store::queries::list_context_events_up_to(&snapshot, session_id.as_str(), bounds)?;
        Ok((writes, last_seq, events))
    })?;
    let mut completed_turns = 0u64;
    let mut tower_state = TowerStateSnapshot::default();
    let mut window_messages: Vec<Message> = Vec::new();
    let mut checkpoints: Vec<CheckpointEntry> = Vec::new();
    let mut active_checkpoint: Option<CheckpointEntry> = None;
    let mut tx_start_checkpoint: Option<CheckpointEntry> = None;
    let mut last_cache_activity_ms: Option<i64> = None;
    let mut last_canonical_input_usage: Option<HandoffInputUsage> = None;
    let mut pending_preflight_status: Option<PreflightCompileStatus> = None;
    let mut file_changes_map: BTreeMap<String, FileChangeReplayState> = BTreeMap::new();
    let mut current_features = HarnessFeatures::default();

    for rec in events {

        last_seq = last_seq.max(rec.seq);
        // 桥接的 run.started 可为精简载荷；先消费单次提示，不依赖完整枚举解码 / Bridge run.started can be minimal; consume advice before typed decoding.
        if rec.event_type=="run.started" {tower_state.handoff_advice_prompt=None;}
        let Ok(ev) = serde_json::from_value::<PersistentEvent>(json!({
            "type": rec.event_type,
            "data": rec.payload_json,
        })) else {
            continue;
        };

        match ev {
            PersistentEvent::SessionCreated { features, .. } => {
                current_features = features;
            }
            PersistentEvent::RunFinished { .. } => {
                completed_turns += 1;
            }
            PersistentEvent::SessionChanged {
                patch,
                revision_reason,
                ..
            } => {
                if revision_reason == "hot_file_upsert" {
                    if let Some(hf_val) = patch.get("hot_file") {
                        if let Ok(hf) = serde_json::from_value::<HotFileEntry>(hf_val.clone()) {
                            // 事件载荷已是在线 Actor 合并后的唯一来源，重放不再二次合并 Pin。
                            TowerEngine::apply_hot_file_event(&mut tower_state.hot_files, hf);
                        }
                    }
                } else if revision_reason == "tx_start_marked" {
                    if let Some(cp_id_str) =
                        patch.get("tx_start_checkpoint_id").and_then(Value::as_str)
                    {
                        let target_cp = CheckpointId(cp_id_str.to_string());
                        if let Some(cp) = checkpoints
                            .iter_mut()
                            .find(|c| c.checkpoint_id == target_cp)
                        {
                            cp.is_tx_start = true;
                            tx_start_checkpoint = Some(cp.clone());
                        }
                    }
                }
            }
            PersistentEvent::PreflightChecked {
                tier1_syntax_passed,
                tier2_compile_status,
                ..
            } => {
                pending_preflight_status = Some(if !tier1_syntax_passed && tier2_compile_status == PreflightCompileStatus::Passed {
                    PreflightCompileStatus::Failed
                } else {
                    tier2_compile_status
                });
            }
            PersistentEvent::MessageFinalized {
                message_id,
                role,
                content_ref,
                complete,
                ..
            } => {
                let msg = decode_message_from_blob(
                    store,
                    &message_id,
                    role,
                    rec.seq,
                    &content_ref,
                    complete,
                )?;
                if let Some(existing) = window_messages.iter_mut().find(|m| m.id == msg.id) {
                    *existing = msg;
                } else {
                    window_messages.push(msg);
                }
            }
            PersistentEvent::NoteRecorded {
                note_id,
                kind,
                task_key,
                status,
                content,
                evidence_seq,
                is_pinned,
                ..
            } => {
                let entry = LedgerNoteEntry {
                    id: note_id.0,
                    kind,
                    task_key,
                    status,
                    content,
                    evidence_seq,
                    is_pinned,
                };
                if let Some(existing) = tower_state.notes.iter_mut().find(|n| n.id == entry.id) {
                    *existing = entry;
                } else {
                    tower_state.notes.push(entry);
                }
            }
            PersistentEvent::PinChanged {
                target_kind,
                target_id,
                pinned,
                ..
            } => {
                let mut engine =
                    TowerEngine::from_snapshot(ContextAssemblyConfig::default(), tower_state);
                engine.toggle_pin(
                    &current_features,
                    &mut window_messages,
                    target_kind,
                    &target_id,
                    pinned,
                );
                tower_state = engine.state().clone();
            }
            PersistentEvent::ContextHandoffAdvised {epoch_id,level,..} => {
                if tower_state.epoch_id==epoch_id {
                    tower_state.handoff_advice_level=tower_state.handoff_advice_level.max(if level=="urge" {2} else {1});
                }
            }
            PersistentEvent::ChapterSealed { card_ref, .. } => {
                if let Some(bytes) = store.get_blob(&card_ref.blake3)? {
                    if let Ok(card) = serde_json::from_slice::<ChapterCard>(&bytes) {
                        if !tower_state.chapter_cards.iter().any(|c| {
                            c.start_seq == card.start_seq && c.end_seq == card.end_seq
                        }) {
                            tower_state.chapter_cards.push(card);
                        }
                    }
                }
            }
            PersistentEvent::ContextActivated {
                epoch_id,
                reason,
                context_spec_ref,
                ..
            } => {
                if let Some(bytes) = store.get_blob(&context_spec_ref.blake3)? {
                    if let Ok(spec) = serde_json::from_slice::<ContextSpecPayload>(&bytes) {
                        if matches!(
                            reason,
                            ContextActivationReason::SkeletalHandoff
                                | ContextActivationReason::Revert
                                | ContextActivationReason::RewindSquash
                        ) {
                            // Squash 规格里的规范用量就是 None：必须照采，不能被旧值残留覆盖。
                            last_cache_activity_ms = spec.last_cache_activity_ms;
                            last_canonical_input_usage = spec.last_canonical_input_usage;
                        } else {
                            if let Some(ts) = spec.last_cache_activity_ms {
                                last_cache_activity_ms = Some(ts);
                            }
                            if let Some(u) = spec.last_canonical_input_usage {
                                last_canonical_input_usage = Some(u);
                            }
                        }
                        let msgs = apply_spec_into_tower_state(spec, &mut tower_state);
                        if matches!(
                            reason,
                            ContextActivationReason::RewindSquash
                                | ContextActivationReason::SkeletalHandoff
                                | ContextActivationReason::Revert
                        ) {
                            window_messages = msgs;
                            tx_start_checkpoint = None;
                            pending_preflight_status = None;
                        }
                    } else {
                        apply_epoch_into_tower_state(epoch_id, &mut tower_state);
                    }
                } else {
                    apply_epoch_into_tower_state(epoch_id, &mut tower_state);
                }
            }
            PersistentEvent::CheckpointSealed {
                checkpoint_id,
                through_seq,
                context_hash,
                backend_checkpoint_ref,
                file_change_cut,
                is_tx_start,
            } => {
                if let Some(bytes) = store.get_blob(&context_hash)? {
                    if let Ok(spec) = serde_json::from_slice::<ContextSpecPayload>(&bytes) {
                        if let Some(ts) = spec.last_cache_activity_ms {
                            last_cache_activity_ms = Some(ts);
                        }
                        last_canonical_input_usage = spec.last_canonical_input_usage;
                        let spec_tx_start = spec.tx_start_checkpoint_id.clone();
                        let msgs = apply_spec_into_tower_state(spec, &mut tower_state);
                        if !msgs.is_empty() || window_messages.is_empty() {
                            window_messages = msgs;
                        }
                        if let Some(ref tx_id) = spec_tx_start {
                            if let Some(cp) = checkpoints
                                .iter_mut()
                                .find(|c| &c.checkpoint_id == tx_id)
                            {
                                cp.is_tx_start = true;
                                tx_start_checkpoint = Some(cp.clone());
                            }
                        }
                    }
                }
                let cut = file_change_cut.parse::<u64>().unwrap_or(0);
                let has_applied_writes = cp_writes_map
                    .get(&checkpoint_id.0)
                    .copied()
                    .unwrap_or(false);
                let entry = CheckpointEntry {
                    checkpoint_id,
                    through_seq,
                    through_gseq: rec.gseq,
                    epoch_no: tower_state.epoch_no,
                    file_change_cut: cut,
                    is_tx_start,
                    context_hash,
                    backend_checkpoint_ref,
                    has_applied_writes,
                    preflight_status: pending_preflight_status.take(),
                };
                apply_checkpoint_sealed(
                    &mut checkpoints,
                    &mut active_checkpoint,
                    &mut tx_start_checkpoint,
                    entry,
                );
            }
            PersistentEvent::FileChange {
                change_id,
                workspace_id,
                path_key,
                phase,
                before_blake3,
                after_blake3,
                ..
            } => {
                file_changes_map.insert(
                    change_id.0.clone(),
                    FileChangeReplayState {
                        change_id,
                        workspace_id,
                        path_key,
                        phase,
                        before_blake3,
                        after_blake3,
                        last_seq: rec.seq,
                    },
                );
            }
            _ => {}
        }
    }

    // Context blobs stay immutable; normalize repaired IDs after replaying snapshots.
    let aliases: std::collections::BTreeMap<String, String> = store.read_with(|c| {
        let mut q = c.prepare("SELECT duplicate_id,canonical_id FROM message_alias WHERE session_id=?1")?;
        let rows = q.query_map([session_id.as_str()], |r| Ok((r.get(0)?,r.get(1)?)))?;
        Ok(rows.collect::<Result<_,_>>()?)
    })?;
    for messages in [&mut window_messages, &mut tower_state.recent_skeletal_history] {
        let mut seen = std::collections::BTreeSet::new();
        for message in messages.iter_mut() {
            if let Some(id) = aliases.get(message.id.as_str()) { message.id = MessageId::new(id); }
        }
        messages.retain(|message| seen.insert(message.id.clone()));
    }
    Ok(ReconstructedSessionContext {
        session_id: session_id.clone(),
        last_seq,
        completed_turns,
        tower_state,
        window_messages,
        checkpoints,
        active_checkpoint_id: active_checkpoint.map(|c| c.checkpoint_id),
        tx_start_checkpoint_id: tx_start_checkpoint.map(|c| c.checkpoint_id),
        last_cache_activity_ms,
        last_canonical_input_usage,
        file_changes: file_changes_map.into_values().collect(),
    })
}
