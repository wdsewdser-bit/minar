//! Snapshot-level Rewind-Squash, three-way revert (context/files/both), external conflict detection,
//! single-write-tx event persistence, and event-sourced state reconstruction (W17).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use harness_context::{
    assemble_rewind_squash, build_skeletal_tower, normalize_newlines, ChapterCard, HandoffReason,
    HotFileEntry, LedgerNoteEntry, PinnedItem, RewindSquashInput, SquashOutcome,
};
use harness_store::{FileChangeRecord, Store, StoreError, INLINE_BLOB_THRESHOLD};
use harness_tools::files::{atomic_remove_file, atomic_write_bytes, resolve_workspace_path};
use harness_types::events::{
    Block, ContextActivationReason, FileChangePhase, NoteSource, PersistentEvent, PinTargetKind,
    Provenance, Role,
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

fn next_uid(prefix: &str) -> String {
    let n = ID_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{n}")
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
    pub all_restored: bool,
}

impl FileRestoreReport {
    /// 若存在冲突，生成确定的 RESTORE_EXTERNAL_MODIFIED 拒绝载荷 / Build deterministic rejection if conflicts exist.
    pub fn into_rejection(&self) -> Option<RejectionError> {
        if self.conflicts.is_empty() {
            return None;
        }
        let paths: Vec<&str> = self
            .conflicts
            .iter()
            .map(|c| c.path_display.as_str())
            .collect();
        Some(
            RejectionError::new(
                RejectionCode::RestoreExternalModified,
                format!(
                    "refused to overwrite externally modified file(s): {}",
                    paths.join(", ")
                ),
            )
            .with_detail(json!({ "conflicts": self.conflicts })),
        )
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
    pub persisted_events: Vec<(u64, PersistentEvent)>,
    pub operation_id: OperationId,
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
    pub active_messages: Vec<Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rewound_to_checkpoint_id: Option<CheckpointId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_change_cut: Option<u64>,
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
    pub tower_state: TowerStateSnapshot,
    pub window_messages: Vec<Message>,
    pub checkpoints: Vec<CheckpointEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_checkpoint_id: Option<CheckpointId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_start_checkpoint_id: Option<CheckpointId>,
    pub file_changes: Vec<FileChangeReplayState>,
}

/// Store 级 Rewind-Squash 执行请求 / Store-backed Rewind-Squash execution request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoreRewindSquashRequest {
    pub session_id: SessionId,
    pub squash_input: RewindSquashInput,
    pub tower_state: TowerStateSnapshot,
    pub file_change_cut: u64,
}

/// Store 级 Rewind-Squash 执行结果 / Result of Store-backed Rewind-Squash execution.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoreRewindSquashOutcome {
    pub outcome: SquashOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_checkpoint_id: Option<CheckpointId>,
    pub persisted_events: Vec<(u64, PersistentEvent)>,
}

/// Store 级抽骨换窗结果 / Result of Store-backed skeletal handoff execution.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoreHandoffOutcome {
    pub handoff: SkeletalHandoffResult,
    pub sealed_checkpoint_id: CheckpointId,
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
    pub extracted_notes: Vec<LedgerNoteEntry>,
    pub checkpoint_id: CheckpointId,
    pub is_tx_start: bool,
    pub has_applied_writes: bool,
    pub tower_state: TowerStateSnapshot,
    pub context_hash: String,
    pub at_ms: i64,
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
    last_change_id: ChangeId,
}

#[derive(Clone)]
struct ResolvedTargetInfo {
    checkpoint_id: Option<CheckpointId>,
    through_seq: u64,
    file_change_cut: u64,
    workspace_id: WorkspaceId,
}

macro_rules! insert_inline_blob_in_tx {
    ($tx:expr, $bytes:expr, $media_type:expr, $now_ms:expr) => {{
        let b_ref = BlobRef::from_bytes($bytes, $media_type);
        if $bytes.len() <= INLINE_BLOB_THRESHOLD {
            $tx.execute(
                "INSERT OR IGNORE INTO blob (
                    hash, rev_short, byte_len, media_type, storage, inline_data, relpath, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, 'inline', ?5, NULL, ?6)",
                (
                    b_ref.blake3.as_str(),
                    b_ref.rev_short.as_str(),
                    b_ref.bytes as i64,
                    b_ref.media_type.as_str(),
                    $bytes,
                    $now_ms,
                ),
            )?;
        }
        Ok::<BlobRef, StoreError>(b_ref)
    }};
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

fn prepare_blob_if_large(
    store: &Store,
    bytes: &[u8],
    media_type: &str,
) -> Result<BlobRef, RuntimeError> {
    let blob_ref = BlobRef::from_bytes(bytes, media_type);
    if bytes.len() > INLINE_BLOB_THRESHOLD {
        store.put_blob(bytes, media_type)?;
    }
    Ok(blob_ref)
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
                        "SELECT through_seq, file_change_cut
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
                        "SELECT id, through_seq, file_change_cut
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
                            workspace_id,
                        });
                    }
                    drop(cp_rows);
                    drop(cp_stmt);

                    let cut_gseq: i64 = if target_seq == 0 {
                        0
                    } else {
                        conn.query_row(
                            "SELECT COALESCE(MAX(gseq), 0) FROM event WHERE stream_id = ?1 AND seq <= ?2",
                            (sid.as_str(), target_seq as i64),
                            |r| r.get(0),
                        )?
                    };
                    Ok(ResolvedTargetInfo {
                        checkpoint_id: None,
                        through_seq: target_seq,
                        file_change_cut: cut_gseq as u64,
                        workspace_id,
                    })
                }
                RevertTarget::Turn(turn_no) => {
                    if turn_no == 0 {
                        return Ok(ResolvedTargetInfo {
                            checkpoint_id: None,
                            through_seq: 0,
                            file_change_cut: 0,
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

                    let mut cp_stmt = conn.prepare(
                        "SELECT id, file_change_cut
                         FROM checkpoint
                         WHERE session_id = ?1 AND through_seq >= ?2
                         ORDER BY through_seq ASC, through_gseq ASC
                         LIMIT 1",
                    )?;
                    let mut cp_rows = cp_stmt.query((sid.as_str(), through_seq as i64))?;
                    if let Some(cp) = cp_rows.next()? {
                        let cp_id = CheckpointId(cp.get::<_, String>(0)?);
                        let cp_cut = cp.get::<_, i64>(1)? as u64;
                        return Ok(ResolvedTargetInfo {
                            checkpoint_id: Some(cp_id),
                            through_seq,
                            file_change_cut: cp_cut.max(cut_gseq),
                            workspace_id,
                        });
                    }

                    Ok(ResolvedTargetInfo {
                        checkpoint_id: None,
                        through_seq,
                        file_change_cut: cut_gseq,
                        workspace_id,
                    })
                }
            }
        })
        .map_err(RuntimeError::from)
}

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
            let mut stmt = conn.prepare(
                "SELECT fc.id, fc.workspace_id, fc.call_id, fc.source_checkpoint_id,
                        fc.path_display, fc.path_key, fc.operation,
                        fc.before_exists, fc.before_blob_hash, fc.before_blake3,
                        fc.after_exists, fc.after_blob_hash, fc.after_blake3,
                        fc.phase, fc.prepared_gseq, fc.completed_gseq
                 FROM file_change fc
                 JOIN event e ON e.gseq = fc.prepared_gseq
                 WHERE fc.workspace_id = ?1
                   AND fc.phase != 'restored'
                   AND (fc.prepared_gseq > ?2 OR (fc.completed_gseq IS NOT NULL AND fc.completed_gseq > ?2))
                   AND (e.stream_id = ?3 OR e.stream_id = 'global')
                 ORDER BY fc.prepared_gseq ASC, fc.id ASC",
            )?;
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

fn execute_disk_file_restore(
    store: &Store,
    workspace_root: &std::path::Path,
    records: &[FileChangeRecord],
) -> Result<(Vec<PlannedFileRestore>, FileRestoreReport), RuntimeError> {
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

    let mut planned: Vec<PlannedFileRestore> = Vec::new();
    let mut restored_paths: Vec<String> = Vec::new();
    let mut restored_change_ids: Vec<ChangeId> = Vec::new();

    for (path_key, mut group) in groups {
        if blocked_keys.contains(&path_key) {
            continue;
        }
        group.sort_by(|a, b| a.prepared_gseq.cmp(&b.prepared_gseq).then_with(|| a.id.cmp(&b.id)));
        let first = &group[0];
        let last = &group[group.len() - 1];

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

        // 对目标磁盘文件执行外部修改冲突检测（symlink / 目录 / 内容哈希不一致均拒绝覆盖）。
        let disk_check: Result<Option<(Vec<u8>, String)>, String> =
            match fs::symlink_metadata(&wp.abs) {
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
                                let hash = blake3::hash(&bytes).to_hex().to_string();
                                Ok(Some((bytes, hash)))
                            }
                            Err(e) => Err(format!("failed to read disk file: {e}")),
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(format!("failed to inspect disk metadata: {e}")),
            };

        let (_disk_bytes_before, disk_blake3_before) = match disk_check {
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
            Ok(Some((bytes, actual_hash))) => {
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
                (Some(bytes), Some(actual_hash))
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

        let target_bytes = if first.before_exists {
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

        // 无冲突：执行磁盘原子恢复（写回写前快照或删除新建文件）。
        match &target_bytes {
            Some(bytes) => {
                atomic_write_bytes(&wp.abs, bytes)?;
            }
            None => {
                atomic_remove_file(&wp.abs)?;
            }
        }

        let ids: Vec<ChangeId> = group.iter().map(|r| r.id.clone()).collect();
        restored_paths.push(last.path_display.clone());
        restored_change_ids.extend(ids.iter().cloned());

        planned.push(PlannedFileRestore {
            change_ids: ids,
            path_display: last.path_display.clone(),
            path_key,
            abs_path: wp.abs,
            before_exists: first.before_exists,
            before_bytes: target_bytes,
            before_blake3: first.before_blake3.clone(),
            last_after_blake3: disk_blake3_before,
            last_change_id: last.id.clone(),
        });
    }

    let report = FileRestoreReport {
        restored_paths,
        restored_change_ids,
        all_restored: conflicts.is_empty(),
        conflicts,
    };
    Ok((planned, report))
}

/// 在 Store 中执行三向回退（仅对话 / 仅文件 / 同步两者），全部经单写事务记事件并可从事件重建。
/// Execute three-way revert (ContextOnly, FilesOnly, Both) backed by single-write-tx event logging.
pub fn execute_store_revert(
    store: &Store,
    req: &RevertRequest,
    context_cfg: &ContextAssemblyConfig,
    features: &HarnessFeatures,
) -> Result<RevertOutcome, RuntimeError> {
    let resolved = resolve_target_from_store(store, &req.session_id, &req.target)?;
    let operation_id = req
        .operation_id
        .clone()
        .unwrap_or_else(|| OperationId(next_uid("op-revert")));
    let now_ms = now_unix_ms();

    let do_files = matches!(req.mode, RevertMode::FilesOnly | RevertMode::Both);
    let do_context = matches!(req.mode, RevertMode::ContextOnly | RevertMode::Both);

    let mut file_report: Option<FileRestoreReport> = None;
    let mut planned_restores: Vec<PlannedFileRestore> = Vec::new();
    if do_files {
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
        let (planned, report) = execute_disk_file_restore(store, ws_root, &records)?;
        planned_restores = planned;
        file_report = Some(report);
    }

    // 重建当前事件状态以确定对话截断/折叠后的精确窗口与 Layer 3。
    let reconstructed = reconstruct_session_context_from_events(store, &req.session_id)?;
    let prev_epoch_id = reconstructed.tower_state.epoch_id.clone();
    let mut tower_engine = TowerEngine::from_snapshot(context_cfg.clone(), reconstructed.tower_state);

    let mut truncated_message_ids = Vec::new();
    let mut active_messages = reconstructed.window_messages.clone();
    let mut squash_message: Option<Message> = None;
    let mut squash_msg_bytes: Option<Vec<u8>> = None;
    let mut context_spec_bytes: Option<Vec<u8>> = None;
    let mut context_spec_blob_pre: Option<BlobRef> = None;
    let mut squash_msg_blob_pre: Option<BlobRef> = None;
    let mut new_checkpoint_id: Option<CheckpointId> = None;
    let mut new_context_hash: Option<String> = None;

    if do_context {
        let mut kept = Vec::new();
        for m in reconstructed.window_messages {
            if m.seq <= resolved.through_seq {
                kept.push(m);
            } else {
                truncated_message_ids.push(m.id.clone());
            }
        }
        active_messages = kept;

        if let ContextRevertMode::FoldToSquash { ref summary } = req.context_revert_mode {
            if !truncated_message_ids.is_empty() || summary.is_some() {
                let text = summary.clone().unwrap_or_else(|| {
                    format!(
                        "已回退至 seq #{}（截断并折叠 {} 条后续消息）",
                        resolved.through_seq,
                        truncated_message_ids.len()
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
                let bytes = serde_json::to_vec(&msg).map_err(|e| {
                    RuntimeError::InvalidArgument(format!("serialize squash message failed: {e}"))
                })?;
                squash_msg_blob_pre =
                    Some(prepare_blob_if_large(store, &bytes, "application/json")?);
                squash_msg_bytes = Some(bytes);
                active_messages.push(msg.clone());
                squash_message = Some(msg);
            }
        }

        let prev_epoch = tower_engine.state().epoch_no;
        tower_engine.state_mut().epoch_no = prev_epoch + 1;
        tower_engine.state_mut().epoch_id = EpochId(format!("epoch-{}", prev_epoch + 1));
        tower_engine.rebuild_sealed_layer3(features, &active_messages);

        let cp_id = CheckpointId(next_uid("ckpt-revert"));
        let state = tower_engine.state().clone();
        let spec = ContextSpecPayload {
            epoch_no: state.epoch_no,
            epoch_id: state.epoch_id.clone(),
            reason: ContextActivationReason::Revert,
            sealed_layer3_text: state.sealed_layer3_text.clone(),
            core_ledger_summary: state.core_ledger_summary.clone(),
            pinned_items: state.pinned_items.clone(),
            notes: state.notes.clone(),
            hot_files: state.hot_files.clone(),
            chapter_cards: state.chapter_cards.clone(),
            active_messages: active_messages.clone(),
            rewound_to_checkpoint_id: resolved.checkpoint_id.clone(),
            through_seq: Some(resolved.through_seq),
            file_change_cut: Some(resolved.file_change_cut),
        };
        let spec_bytes = serde_json::to_vec(&spec).map_err(|e| {
            RuntimeError::InvalidArgument(format!("serialize context spec failed: {e}"))
        })?;
        let spec_ref = prepare_blob_if_large(store, &spec_bytes, "application/json")?;
        new_context_hash = Some(spec_ref.blake3.clone());
        context_spec_blob_pre = Some(spec_ref);
        context_spec_bytes = Some(spec_bytes);
        new_checkpoint_id = Some(cp_id);
    }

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
    let epoch_no = tower_engine.state().epoch_no;
    let epoch_id = tower_engine.state().epoch_id.clone();
    let epoch_id_tx = epoch_id.clone();
    let conflict_paths: Vec<String> = file_report
        .as_ref()
        .map(|r| r.conflicts.iter().map(|c| c.path_display.clone()).collect())
        .unwrap_or_default();

    let (persisted_events, final_squash_msg) = store.write_with(move |tx, _| {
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
        let mut last_gseq = 0u64;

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
            last_gseq = gseq;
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
            let detail_ref = insert_inline_blob_in_tx!(tx, detail_bytes, "application/json", now_ms)?;
            let ev_id = next_uid("ev-restore-conflict");
            let ev = PersistentEvent::ErrorRecorded {
                code: "RESTORE_EXTERNAL_MODIFIED".to_string(),
                scope: "session.revert".to_string(),
                session_id: Some(sid.clone()),
                run_id: None,
                message_key: conflict_paths.join(", "),
                detail_ref: Some(detail_ref),
                retryable: false,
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
            last_gseq = gseq;
            events_out.push((next_seq, ev));
        }

        let mut updated_squash_msg = squash_message;

        if do_context {
            tx.execute(
                "UPDATE message SET is_squashed = 1 WHERE session_id = ?1 AND finalized_seq > ?2",
                (sid.as_str(), through_seq as i64),
            )?;

            if let (Some(mut smsg), Some(sbytes), Some(sref_pre)) =
                (updated_squash_msg.take(), squash_msg_bytes, squash_msg_blob_pre)
            {
                next_seq += 1;
                smsg.seq = next_seq;
                let updated_bytes = serde_json::to_vec(&smsg).unwrap_or(sbytes);
                let body_ref = if updated_bytes.len() <= INLINE_BLOB_THRESHOLD {
                    insert_inline_blob_in_tx!(tx, &updated_bytes, "application/json", now_ms)?
                } else {
                    sref_pre
                };
                let ev_id = next_uid("ev-msg-revert-squash");
                let ev = PersistentEvent::MessageFinalized {
                    message_id: smsg.id.clone(),
                    role: smsg.role,
                    content_ref: body_ref.clone(),
                    extracted_notes: Vec::new(),
                    finish: "revert_squash".to_string(),
                    complete: true,
                };
                let _gseq = append_persistent_event_in_tx!(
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

            let spec_bytes = context_spec_bytes.expect("spec bytes");
            let spec_ref_pre = context_spec_blob_pre.expect("spec ref");
            let spec_ref = if spec_bytes.len() <= INLINE_BLOB_THRESHOLD {
                insert_inline_blob_in_tx!(tx, &spec_bytes, "application/json", now_ms)?
            } else {
                spec_ref_pre
            };

            next_seq += 1;
            let ctx_ev_id = next_uid("ev-ctx-revert");
            let ctx_ev = PersistentEvent::ContextActivated {
                epoch_id: epoch_id_tx.clone(),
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

            let cp_id = new_checkpoint_id.expect("new checkpoint id");
            let ctx_hash = new_context_hash.expect("new context hash");
            next_seq += 1;
            let cp_ev_id = next_uid("ev-ckpt-revert");
            let cp_ev = PersistentEvent::CheckpointSealed {
                checkpoint_id: cp_id.clone(),
                through_seq,
                context_hash: ctx_hash.clone(),
                backend_checkpoint_ref: resolved_cp.as_ref().map(|c| c.0.clone()),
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
            last_gseq = cp_gseq;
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
                    spec_ref.blake3.as_str(),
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
        let _ = last_gseq;

        Ok((events_out, updated_squash_msg))
    })?;

    if let Some(ref smsg) = final_squash_msg {
        if let Some(last) = active_messages.last_mut() {
            if last.id == smsg.id {
                *last = smsg.clone();
            }
        }
    }

    Ok(RevertOutcome {
        session_id: req.session_id.clone(),
        mode: req.mode,
        resolved_checkpoint_id: resolved.checkpoint_id,
        target_through_seq: resolved.through_seq,
        target_file_change_cut: resolved.file_change_cut,
        epoch_no,
        epoch_id,
        truncated_message_ids,
        squash_message: final_squash_msg,
        active_messages,
        file_report,
        rejection,
        persisted_events,
        operation_id,
    })
}

/// 在 Store 单写事务中执行事务级 Rewind-Squash（组装 -> 标记已折叠消息 -> 写入 SystemSquash 与检查点）。
/// Execute transaction-level Rewind-Squash and persist events atomically via single write tx.
pub fn execute_store_rewind_squash(
    store: &Store,
    req: &StoreRewindSquashRequest,
) -> Result<StoreRewindSquashOutcome, RuntimeError> {
    let outcome = assemble_rewind_squash(&req.squash_input);
    let SquashOutcome::Executed {
        ref summary,
        ref rewound_messages,
        ..
    } = outcome
    else {
        return Ok(StoreRewindSquashOutcome {
            outcome,
            sealed_checkpoint_id: None,
            persisted_events: Vec::new(),
        });
    };

    let now_ms = now_unix_ms();
    let squash_msg_opt = rewound_messages
        .iter()
        .find(|m| m.blocks.iter().any(|b| matches!(b, Block::SystemSquash { .. })))
        .cloned();
    let squash_msg_bytes = squash_msg_opt
        .as_ref()
        .map(|m| serde_json::to_vec(m).unwrap_or_default());
    let squash_blob_pre = match squash_msg_bytes.as_deref() {
        Some(bytes) => Some(prepare_blob_if_large(store, bytes, "application/json")?),
        None => None,
    };

    let spec = ContextSpecPayload {
        epoch_no: req.tower_state.epoch_no,
        epoch_id: req.tower_state.epoch_id.clone(),
        reason: ContextActivationReason::RewindSquash,
        sealed_layer3_text: req.tower_state.sealed_layer3_text.clone(),
        core_ledger_summary: req.tower_state.core_ledger_summary.clone(),
        pinned_items: req.tower_state.pinned_items.clone(),
        notes: req.tower_state.notes.clone(),
        hot_files: req.tower_state.hot_files.clone(),
        chapter_cards: req.tower_state.chapter_cards.clone(),
        active_messages: rewound_messages.clone(),
        rewound_to_checkpoint_id: req.squash_input.tx_start_checkpoint_id.clone(),
        through_seq: Some(req.squash_input.through_seq),
        file_change_cut: Some(req.file_change_cut),
    };
    let spec_bytes = serde_json::to_vec(&spec)
        .map_err(|e| RuntimeError::InvalidArgument(format!("serialize context spec failed: {e}")))?;
    let spec_blob_pre = prepare_blob_if_large(store, &spec_bytes, "application/json")?;

    let kept_ids: BTreeSet<String> = rewound_messages.iter().map(|m| m.id.0.clone()).collect();
    let sid = req.session_id.clone();
    let from_seq = req.squash_input.from_seq;
    let through_seq = req.squash_input.through_seq;
    let file_change_cut = req.file_change_cut;
    let epoch_no = req.tower_state.epoch_no;
    let epoch_id = req.tower_state.epoch_id.clone();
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

    let persisted_events = store.write_with(move |tx, _| {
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

        if let (Some(smsg), Some(sbytes), Some(sblob_pre)) =
            (squash_msg_opt, squash_msg_bytes, squash_blob_pre)
        {
            next_seq += 1;
            let body_ref = if sbytes.len() <= INLINE_BLOB_THRESHOLD {
                insert_inline_blob_in_tx!(tx, &sbytes, "application/json", now_ms)?
            } else {
                sblob_pre
            };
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

        let spec_ref = if spec_bytes.len() <= INLINE_BLOB_THRESHOLD {
            insert_inline_blob_in_tx!(tx, &spec_bytes, "application/json", now_ms)?
        } else {
            spec_blob_pre
        };

        next_seq += 1;
        let ctx_ev_id = next_uid("ev-ctx-squash");
        let ctx_ev = PersistentEvent::ContextActivated {
            epoch_id: epoch_id.clone(),
            reason: ContextActivationReason::RewindSquash,
            context_spec_ref: spec_ref.clone(),
            previous_epoch_id: Some(epoch_id.clone()),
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
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, 1, ?10)",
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
        tx.execute(
            "UPDATE session
             SET active_checkpoint_id = ?1, tx_start_checkpoint_id = NULL, updated_at_ms = ?2
             WHERE id = ?3",
            (cp_id.as_str(), now_ms, sid.as_str()),
        )?;

        Ok(events_out)
    })?;

    Ok(StoreRewindSquashOutcome {
        outcome,
        sealed_checkpoint_id: Some(cp_id_ret),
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
    let handoff = tower_engine.execute_handoff(features, window_messages, reason);
    let now_ms = now_unix_ms();

    let card_bytes = handoff
        .new_chapter_card
        .as_ref()
        .map(|c| serde_json::to_vec(c).unwrap_or_default());
    let card_blob_pre = match card_bytes.as_deref() {
        Some(bytes) => Some(prepare_blob_if_large(store, bytes, "application/json")?),
        None => None,
    };

    let state = tower_engine.state().clone();
    let spec = ContextSpecPayload {
        epoch_no: state.epoch_no,
        epoch_id: state.epoch_id.clone(),
        reason: ContextActivationReason::SkeletalHandoff,
        sealed_layer3_text: state.sealed_layer3_text.clone(),
        core_ledger_summary: state.core_ledger_summary.clone(),
        pinned_items: state.pinned_items.clone(),
        notes: state.notes.clone(),
        hot_files: state.hot_files.clone(),
        chapter_cards: state.chapter_cards.clone(),
        active_messages: handoff.retained_messages.clone(),
        rewound_to_checkpoint_id: None,
        through_seq: None,
        file_change_cut: Some(file_change_cut),
    };
    let spec_bytes = serde_json::to_vec(&spec)
        .map_err(|e| RuntimeError::InvalidArgument(format!("serialize context spec failed: {e}")))?;
    let spec_blob_pre = prepare_blob_if_large(store, &spec_bytes, "application/json")?;

    let sid = session_id.clone();
    let cp_id = CheckpointId(next_uid("ckpt-handoff"));
    let cp_id_ret = cp_id.clone();
    let new_card = handoff.new_chapter_card.clone();
    let new_epoch_no = handoff.new_epoch_no;
    let new_epoch_id = handoff.new_epoch_id.clone();
    let prev_epoch_id = handoff.previous_epoch_id.clone();
    let tokens_freed = handoff.tokens_freed;

    let persisted_events = store.write_with(move |tx, _| {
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

        if let (Some(card), Some(cbytes), Some(cblob_pre)) = (new_card, card_bytes, card_blob_pre) {
            next_seq += 1;
            let card_ref = if cbytes.len() <= INLINE_BLOB_THRESHOLD {
                insert_inline_blob_in_tx!(tx, &cbytes, "application/json", now_ms)?
            } else {
                cblob_pre
            };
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
                "INSERT OR IGNORE INTO chapter_card (
                    id, session_id, start_seq, end_seq, title,
                    user_quotes_json, outcome_summary, token_count,
                    source_event_id, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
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

        let spec_ref = if spec_bytes.len() <= INLINE_BLOB_THRESHOLD {
            insert_inline_blob_in_tx!(tx, &spec_bytes, "application/json", now_ms)?
        } else {
            spec_blob_pre
        };

        next_seq += 1;
        let ctx_ev_id = next_uid("ev-ctx-handoff");
        let ctx_ev = PersistentEvent::ContextActivated {
            epoch_id: new_epoch_id.clone(),
            reason: ContextActivationReason::SkeletalHandoff,
            context_spec_ref: spec_ref.clone(),
            previous_epoch_id: Some(prev_epoch_id),
            tokens_freed: Some(tokens_freed),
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

        Ok(events_out)
    })?;

    Ok(StoreHandoffOutcome {
        handoff,
        sealed_checkpoint_id: cp_id_ret,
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
    let changed = tower_engine.toggle_pin(features, window_messages, target_kind, target_id, pinned);
    let now_ms = now_unix_ms();

    let state = tower_engine.state().clone();
    let spec = ContextSpecPayload {
        epoch_no: state.epoch_no,
        epoch_id: state.epoch_id.clone(),
        reason: ContextActivationReason::FeatureChange,
        sealed_layer3_text: state.sealed_layer3_text.clone(),
        core_ledger_summary: state.core_ledger_summary.clone(),
        pinned_items: state.pinned_items.clone(),
        notes: state.notes.clone(),
        hot_files: state.hot_files.clone(),
        chapter_cards: state.chapter_cards.clone(),
        active_messages: window_messages.to_vec(),
        rewound_to_checkpoint_id: None,
        through_seq: None,
        file_change_cut: None,
    };
    let spec_bytes = serde_json::to_vec(&spec)
        .map_err(|e| RuntimeError::InvalidArgument(format!("serialize context spec failed: {e}")))?;
    let spec_blob_pre = prepare_blob_if_large(store, &spec_bytes, "application/json")?;

    let sid = session_id.clone();
    let tid = target_id.to_string();
    let epoch_id = state.epoch_id.clone();
    let pinned_i64 = i64::from(pinned);

    let (pin_seq, persisted_events) = store.write_with(move |tx, _| {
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

        let spec_ref = if spec_bytes.len() <= INLINE_BLOB_THRESHOLD {
            insert_inline_blob_in_tx!(tx, &spec_bytes, "application/json", now_ms)?
        } else {
            spec_blob_pre
        };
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

/// 在单写事务中提交回合产出的消息、内联笔记与封口检查点（供重启后事件重建）。
/// Commit turn messages, extracted notes, and a sealed checkpoint in one single-write transaction.
pub fn persist_turn_commit(
    store: &Store,
    req: &mut StoreTurnCommitRequest,
) -> Result<(u64, Vec<(u64, PersistentEvent)>), RuntimeError> {
    let mut msg_payloads: Vec<(Vec<u8>, BlobRef)> = Vec::with_capacity(req.messages.len());
    for msg in &req.messages {
        let bytes = serde_json::to_vec(msg).map_err(|e| {
            RuntimeError::InvalidArgument(format!("serialize message failed: {e}"))
        })?;
        let pre = prepare_blob_if_large(store, &bytes, "application/json")?;
        msg_payloads.push((bytes, pre));
    }

    let sid = req.session_id.clone();
    let run_id = req.run_id.clone();
    let now_ms = req.at_ms;
    let cp_id = req.checkpoint_id.clone();
    let is_tx_start = req.is_tx_start;
    let has_applied_writes = req.has_applied_writes;
    let epoch_no = req.tower_state.epoch_no;
    let mut messages = req.messages.clone();
    let notes = req.extracted_notes.clone();
    let mut tower_state = req.tower_state.clone();

    let (final_seq, persisted_events, updated_messages) = store.write_with(move |tx, _| {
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
        let mut max_gseq: u64 = tx.query_row(
            "SELECT COALESCE(MAX(gseq), 0) FROM event",
            (),
            |r| r.get::<_, i64>(0),
        )? as u64;

        for (idx, msg) in messages.iter_mut().enumerate() {
            next_seq += 1;
            msg.seq = next_seq;
            let updated_bytes = serde_json::to_vec(msg).unwrap_or_else(|_| msg_payloads[idx].0.clone());
            let body_ref = if updated_bytes.len() <= INLINE_BLOB_THRESHOLD {
                insert_inline_blob_in_tx!(tx, &updated_bytes, "application/json", now_ms)?
            } else {
                msg_payloads[idx].1.clone()
            };
            let ev_id = next_uid("ev-msg");
            let note_ids: Vec<NoteId> = msg
                .extracted_notes
                .iter()
                .enumerate()
                .map(|(i, _)| NoteId(format!("note-{}-{}", msg.id.0, i + 1)))
                .collect();
            let ev = PersistentEvent::MessageFinalized {
                message_id: msg.id.clone(),
                role: msg.role,
                content_ref: body_ref.clone(),
                extracted_notes: note_ids,
                finish: if msg.complete { "stop" } else { "partial" }.to_string(),
                complete: msg.complete,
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

            let db_role = match msg.role {
                Role::User => "user",
                Role::Assistant => "assistant",
                Role::Tool => "tool",
                Role::System => "system_squash",
            };
            tx.execute(
                "INSERT OR IGNORE INTO message (
                    id, session_id, run_id, role, finalized_seq, body_hash,
                    skeletal_summary, is_pinned, complete, source_event_id
                 ) VALUES (?1, ?2, NULL, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                (
                    msg.id.as_str(),
                    sid.as_str(),
                    db_role,
                    next_seq as i64,
                    body_ref.blake3.as_str(),
                    msg.skeletal_summary.as_str(),
                    i64::from(msg.is_pinned),
                    i64::from(msg.complete),
                    ev_id.as_str(),
                ),
            )?;
            events_out.push((next_seq, ev));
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
        }

        // 写入 CheckpointSealed + ContextSpec（保证断点后可精确回退至此检查点）。
        tower_state.notes.extend(notes.clone());
        let spec = ContextSpecPayload {
            epoch_no: tower_state.epoch_no,
            epoch_id: tower_state.epoch_id.clone(),
            reason: ContextActivationReason::Initial,
            sealed_layer3_text: tower_state.sealed_layer3_text.clone(),
            core_ledger_summary: tower_state.core_ledger_summary.clone(),
            pinned_items: tower_state.pinned_items.clone(),
            notes: tower_state.notes.clone(),
            hot_files: tower_state.hot_files.clone(),
            chapter_cards: tower_state.chapter_cards.clone(),
            active_messages: messages.clone(),
            rewound_to_checkpoint_id: None,
            through_seq: Some(next_seq),
            file_change_cut: Some(max_gseq),
        };
        let spec_bytes = serde_json::to_vec(&spec)?;
        let spec_ref = insert_inline_blob_in_tx!(tx, &spec_bytes, "application/json", now_ms)?;

        next_seq += 1;
        let cp_ev_id = next_uid("ev-ckpt-turn");
        let cp_ev = PersistentEvent::CheckpointSealed {
            checkpoint_id: cp_id.clone(),
            through_seq: next_seq,
            context_hash: spec_ref.blake3.clone(),
            backend_checkpoint_ref: None,
            file_change_cut: max_gseq.to_string(),
            is_tx_start,
        };
        let cp_gseq = append_persistent_event_in_tx!(
            tx,
            sid.as_str(),
            next_seq,
            cp_ev_id.as_str(),
            now_ms,
            None::<&str>,
            Some(run_id.as_str()),
            cp_ev
        )?;
        events_out.push((next_seq, cp_ev));

        tx.execute(
            "INSERT INTO checkpoint (
                id, session_id, through_seq, through_gseq, epoch_no,
                basis_checkpoint_id, context_spec_hash, context_hash,
                file_change_cut, is_tx_start, has_applied_writes, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, ?7, ?8, ?9, ?10, ?11)",
            (
                cp_id.as_str(),
                sid.as_str(),
                next_seq as i64,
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
            (next_seq as i64, sid.as_str()),
        )?;
        if is_tx_start {
            tx.execute(
                "UPDATE session SET active_checkpoint_id = ?1, tx_start_checkpoint_id = ?1, updated_at_ms = ?2 WHERE id = ?3",
                (cp_id.as_str(), now_ms, sid.as_str()),
            )?;
        } else {
            tx.execute(
                "UPDATE session SET active_checkpoint_id = ?1, updated_at_ms = ?2 WHERE id = ?3",
                (cp_id.as_str(), now_ms, sid.as_str()),
            )?;
        }

        Ok((next_seq, events_out, messages))
    })?;

    req.messages = updated_messages;
    Ok((final_seq, persisted_events))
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

/// 纯粹从 Store 的事件流与内容寻址 Blob 重建完整会话上下文状态（窗口消息、抽骨塔、Pin、章节卡、检查点与文件变更）。
/// Reconstruct complete session context state purely by replaying Store events & content-addressed blobs.
pub fn reconstruct_session_context_from_events(
    store: &Store,
    session_id: &SessionId,
) -> Result<ReconstructedSessionContext, RuntimeError> {
    let events = store.list_events(session_id.as_str(), 0, u32::MAX)?;
    let mut last_seq = 0u64;
    let mut tower_state = TowerStateSnapshot::default();
    let mut window_messages: Vec<Message> = Vec::new();
    let mut checkpoints: Vec<CheckpointEntry> = Vec::new();
    let mut active_checkpoint_id: Option<CheckpointId> = None;
    let mut tx_start_checkpoint_id: Option<CheckpointId> = None;
    let mut file_changes_map: BTreeMap<String, FileChangeReplayState> = BTreeMap::new();
    let mut current_features = HarnessFeatures::default();

    for rec in events {
        last_seq = last_seq.max(rec.seq);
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
            PersistentEvent::ChapterSealed { card_ref, .. } => {
                if let Some(bytes) = store.get_blob(&card_ref.blake3)? {
                    if let Ok(card) = serde_json::from_slice::<ChapterCard>(&bytes) {
                        if !tower_state.chapter_cards.iter().any(|c| c.id == card.id) {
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
                        tower_state.epoch_no = spec.epoch_no;
                        tower_state.epoch_id = spec.epoch_id;
                        tower_state.sealed_layer3_text = spec.sealed_layer3_text;
                        tower_state.core_ledger_summary = spec.core_ledger_summary;
                        tower_state.pinned_items = spec.pinned_items;
                        tower_state.notes = spec.notes;
                        tower_state.hot_files = spec.hot_files;
                        tower_state.chapter_cards = spec.chapter_cards;
                        if matches!(
                            reason,
                            ContextActivationReason::RewindSquash
                                | ContextActivationReason::SkeletalHandoff
                                | ContextActivationReason::Revert
                        ) {
                            window_messages = spec.active_messages;
                            tx_start_checkpoint_id = None;
                        }
                    } else {
                        tower_state.epoch_id = epoch_id;
                    }
                } else {
                    tower_state.epoch_id = epoch_id;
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
                let cut = file_change_cut.parse::<u64>().unwrap_or(0);
                let entry = CheckpointEntry {
                    checkpoint_id: checkpoint_id.clone(),
                    through_seq,
                    through_gseq: rec.gseq,
                    epoch_no: tower_state.epoch_no,
                    file_change_cut: cut,
                    is_tx_start,
                    context_hash,
                    backend_checkpoint_ref,
                };
                checkpoints.push(entry);
                active_checkpoint_id = Some(checkpoint_id.clone());
                if is_tx_start {
                    tx_start_checkpoint_id = Some(checkpoint_id);
                }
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

    // 兜底确保：即使未写过 ContextSpec，若已有 Pin 且开启了抽骨塔，也构建确定性 Layer 3。
    if tower_state.sealed_layer3_text.is_none()
        && (!tower_state.pinned_items.is_empty() || !tower_state.notes.is_empty())
    {
        let input = harness_context::SkeletalTowerInput {
            budget: harness_context::TowerBudget::default(),
            core_ledger_summary: tower_state.core_ledger_summary.clone(),
            pinned_items: tower_state.pinned_items.clone(),
            notes: tower_state.notes.clone(),
            hot_files: tower_state.hot_files.clone(),
            chapter_cards: tower_state.chapter_cards.clone(),
            messages: window_messages.clone(),
            image_ttl_turns: harness_context::DEFAULT_IMAGE_TTL_TURNS,
        };
        let built = build_skeletal_tower(&input, &current_features);
        if built.enabled && !built.rendered_text.is_empty() {
            tower_state.sealed_layer3_text = Some(built.rendered_text);
        }
    }

    Ok(ReconstructedSessionContext {
        session_id: session_id.clone(),
        last_seq,
        tower_state,
        window_messages,
        checkpoints,
        active_checkpoint_id,
        tx_start_checkpoint_id,
        file_changes: file_changes_map.into_values().collect(),
    })
}
