use super::*;

static ID_SEQ: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_uid(prefix: &str) -> String {
    let ts_nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let pid = std::process::id();
    let n = ID_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{ts_nanos:x}-{pid:x}-{n}")
}

/// 三向回退目标定位方式 / Target locator for three-way revert.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum RevertTarget {
    Checkpoint(CheckpointId),
    Seq(u64),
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
            let paths: Vec<&str> = self.conflicts.iter().map(|c| c.path_display.as_str()).collect();
            return Some(
                RejectionError::new(
                    RejectionCode::RestoreExternalModified,
                    format!("refused to overwrite externally modified file(s): {}", paths.join(", ")),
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

impl CheckpointEntry {
    /// A plain checkpoint that is about to be sealed. Sealing fills in its position.
    pub(super) fn unsealed(id: CheckpointId, epoch_no: u64, context_hash: String, file_change_cut: u64) -> Self {
        Self {
            checkpoint_id: id,
            through_seq: 0,
            through_gseq: 0,
            epoch_no,
            file_change_cut,
            is_tx_start: false,
            context_hash,
            backend_checkpoint_ref: None,
            has_applied_writes: false,
            preflight_status: None,
        }
    }
}

/// Resolve a sealed checkpoint to the native anchor and the sequence of its seal.
/// An anchorless squash refers back to its basis; its own seal is not the native cut.
///
/// A failed read also answers `None`: the caller can then only go on without the native
/// transcript. The log tells that case apart from a checkpoint that has no anchor.
pub fn sealed_checkpoint_native_ref(store: &Store, session: &str, checkpoint: &str) -> Option<(String, u64)> {
    find_native_ref(store, session, checkpoint).unwrap_or_else(|err| {
        eprintln!("session {session}: could not read the native anchor of checkpoint {checkpoint}: {err}");
        None
    })
}

fn find_native_ref(store: &Store, session: &str, checkpoint: &str) -> Result<Option<(String, u64)>, RuntimeError> {
    let mut checkpoint = checkpoint.to_owned();
    let mut before = None;
    loop {
        let sealed = store.read_with(|c| {
            let row = c
                .query_row(
                    "SELECT json_extract(payload_json,'$.backend_checkpoint_ref'), seq,
                        json_extract(payload_json,'$.context_hash')
                 FROM event WHERE stream_id=?1 AND type='checkpoint.sealed'
                   AND json_extract(payload_json,'$.checkpoint_id')=?2
                 ORDER BY seq DESC LIMIT 1",
                    (session, &checkpoint),
                    |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, u64>(1)?, r.get::<_, String>(2)?)),
                )
                .optional()?;
            let Some(row) = row else { return Ok(None) };
            let crossed_handoff = c.query_row(
                "SELECT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND seq>?2 AND (
                   type='context.bridge_handoff' OR (type='context.activated'
                     AND json_extract(payload_json,'$.reason')='skeletal_handoff'))) ",
                (session, row.1),
                |r| r.get::<_, bool>(0),
            )?;
            Ok((!crossed_handoff).then_some(row))
        })?;
        let Some((anchor, seq, hash)) = sealed else { return Ok(None) };
        if before.is_some_and(|upper| seq >= upper) || checkpoint.starts_with("ckpt-handoff") {
            return Ok(None);
        }
        if let Some(anchor) = anchor.filter(|a| !a.trim().is_empty()) {
            return Ok(Some((anchor, seq)));
        }
        if !checkpoint.starts_with("ckpt-squash") {
            return Ok(None);
        }
        let Some(spec) = store.get_blob(&hash)? else { return Ok(None) };
        let spec: ContextSpecPayload =
            serde_json::from_slice(&spec).map_err(|err| RuntimeError::Store(format!("context spec {hash}: {err}")))?;
        let basis = spec.rewound_to_checkpoint_id.filter(|_| spec.reason == ContextActivationReason::RewindSquash);
        let Some(basis) = basis else { return Ok(None) };
        checkpoint = basis.0;
        before = Some(seq);
    }
}

/// RPC 与 Actor 使用相同的显式/隐式折叠边界 / RPC and actor share explicit/implicit squash boundary selection.
pub fn resolve_squash_checkpoint(
    checkpoints: &[CheckpointEntry],
    tx_start: Option<&CheckpointId>,
    target: Option<&CheckpointId>,
) -> Result<Option<CheckpointEntry>, RuntimeError> {
    if let Some(id) = target {
        return checkpoints
            .iter()
            .find(|cp| &cp.checkpoint_id == id)
            .cloned()
            .map(Some)
            .ok_or_else(|| RuntimeError::NotFound(format!("checkpoint: {}", id.0)));
    }
    Ok(tx_start.and_then(|id| checkpoints.iter().find(|cp| &cp.checkpoint_id == id)).cloned().or_else(|| {
        checkpoints
            .iter()
            .rev()
            .find(|cp| {
                ["ckpt-squash", "ckpt-handoff", "ckpt-revert"]
                    .iter()
                    .any(|prefix| cp.checkpoint_id.0.starts_with(prefix))
            })
            .cloned()
    }))
}

/// 在线与事件重放共用的检查点索引更新 / Shared checkpoint index updates for live actors and replay.
pub fn apply_checkpoint_sealed(
    checkpoints: &mut Vec<CheckpointEntry>,
    active_checkpoint: &mut Option<CheckpointEntry>,
    tx_start_checkpoint: &mut Option<CheckpointEntry>,
    entry: CheckpointEntry,
) {
    if let Some(existing) = checkpoints.iter_mut().find(|c| c.checkpoint_id == entry.checkpoint_id) {
        *existing = entry.clone();
    } else {
        checkpoints.push(entry.clone());
    }
    *active_checkpoint = Some(entry.clone());
    if entry.is_tx_start {
        *tx_start_checkpoint = Some(entry);
    }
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
}

/// Store 级 Rewind-Squash 执行请求 / Store-backed Rewind-Squash execution request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct StoreRewindSquashRequest {
    pub session_id: SessionId,
    pub squash_input: RewindSquashInput,
    pub tower_state: TowerStateSnapshot,
    pub file_change_cut: u64,
}

/// Store 级 Rewind-Squash 执行结果 / Result of Store-backed Rewind-Squash execution.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct StoreRewindSquashOutcome {
    pub outcome: SquashOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_checkpoint_id: Option<CheckpointId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_checkpoint: Option<CheckpointEntry>,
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

/// The status one preflight.checked event stands for. "Tier 1 not passed" also covers a skipped tier 1 (plain text
/// files), so only an explicit failure counts, or the older shape "syntax not passed but compile passed".
pub(super) fn checked_preflight_status(
    tier1_syntax_passed: bool,
    tier1_syntax_failed: bool,
    tier2_compile_status: PreflightCompileStatus,
) -> PreflightCompileStatus {
    if tier1_syntax_failed || (!tier1_syntax_passed && tier2_compile_status == PreflightCompileStatus::Passed) {
        PreflightCompileStatus::Failed
    } else {
        tier2_compile_status
    }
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
pub(super) struct PreparedFileRestore {
    pub(super) change_ids: Vec<ChangeId>,
    pub(super) path_display: String,
    pub(super) path_key: String,
    pub(super) abs_path: PathBuf,
    pub(super) before_bytes: Option<Vec<u8>>,
    pub(super) before_blake3: Option<String>,
    pub(super) sampled_disk_blake3: Option<String>,
    pub(super) sampled_disk_bytes: Option<Arc<[u8]>>,
    pub(super) last_change_id: ChangeId,
}

#[derive(Clone)]
pub(super) struct PlannedFileRestore {
    pub(super) change_ids: Vec<ChangeId>,
    pub(super) path_display: String,
    pub(super) path_key: String,
    pub(super) abs_path: PathBuf,
    pub(super) before_blake3: Option<String>,
    pub(super) last_after_blake3: Option<String>,
    pub(super) pre_revert_disk_bytes: Option<Arc<[u8]>>,
    pub(super) restored_disk_blake3: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_store::StoreConfig;

    /// A squash checkpoint without its own anchor, whose context spec is `spec`.
    fn store_with_squash(spec: &[u8]) -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(StoreConfig::new(dir.path().join("store"))).unwrap();
        let hash = store.put_blob(spec, "application/json").unwrap().blake3;
        store
            .write_with(move |tx, _| {
                tx.execute("INSERT INTO stream(id,kind) VALUES('s','session')", [])?;
                append_in_tx(
                    tx,
                    &NewEvent {
                        event_id: "sealed",
                        stream_id: "s",
                        kind: "checkpoint.sealed",
                        at_ms: 1,
                        operation_id: None,
                        run_id: None,
                        payload: &json!({"checkpoint_id": "ckpt-squash-1", "context_hash": hash}),
                    },
                )
            })
            .unwrap();
        (dir, store)
    }

    #[test]
    fn unreadable_context_spec_is_an_error_and_not_a_missing_anchor() {
        let (_dir, store) = store_with_squash(b"not json");
        assert!(find_native_ref(&store, "s", "ckpt-squash-1").is_err());
        assert_eq!(sealed_checkpoint_native_ref(&store, "s", "ckpt-squash-1"), None);
        store.shutdown().unwrap();
    }

    #[test]
    fn unknown_checkpoint_has_no_anchor() {
        let (_dir, store) = store_with_squash(b"not json");
        assert_eq!(find_native_ref(&store, "s", "ckpt-turn-9").unwrap(), None);
        store.shutdown().unwrap();
    }
}
