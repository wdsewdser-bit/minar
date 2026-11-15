//! 两阶段 BLAKE3 快照日志与外部修改防覆盖回滚（W04）。
//! Two-phase BLAKE3 snapshot journal and external-modification-safe rollback (W04).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use harness_store::{CreateSessionRequest, RecordFileChangeRequest, Store};
use harness_types::{
    BlobRef, ChangeId, DeviceId, DeviceScope, EventId, RejectionCode, SessionId, Tier, WorkspaceId,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::files::{atomic_remove_file, atomic_write_bytes, compute_blake3, WorkspacePath};
use crate::preflight::PreflightStatus;
use crate::ToolsError;

static JOURNAL_SEQ: AtomicU64 = AtomicU64::new(1);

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
}

/// 单条文件快照日志记录 / Single journaled file change record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalEntry {
    pub change_id: ChangeId,
    pub batch_id: Option<u64>,
    pub path_display: String,
    pub path_key: String,
    pub abs_path: PathBuf,
    pub operation: ChangeOperation,
    pub before_blob: Option<BlobRef>,
    pub after_blob: Option<BlobRef>,
    pub unified_diff: String,
    pub phase: ChangePhase,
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

    /// 创建绑定指定会话上下文的变更日志 / Create a journal bound to an existing workspace/session.
    pub fn with_session(store: Store, workspace_id: WorkspaceId, session_id: SessionId) -> Self {
        Self {
            store,
            session_ctx: Some(SessionContext {
                workspace_id,
                session_id,
            }),
            entries: Vec::new(),
        }
    }

    /// 绑定已存在的 workspace/session，使每次 Applied/Restored 同步写入 file_change 表。
    /// Attach an existing workspace/session so Applied/Restored entries mirror into file_change.
    pub fn attach_session(&mut self, workspace_id: WorkspaceId, session_id: SessionId) {
        self.session_ctx = Some(SessionContext {
            workspace_id,
            session_id,
        });
    }

    /// 在 store 中引导创建默认设备/工作区/会话，并绑定审计上下文。
    /// Bootstrap default device/workspace/session rows in store and attach audit context.
    pub fn bootstrap_default_session(
        &mut self,
        workspace_root: &Path,
    ) -> Result<(WorkspaceId, SessionId), ToolsError> {
        let seq = JOURNAL_SEQ.fetch_add(1, Ordering::Relaxed);
        let device_id = DeviceId::new(format!("tools-dev-{seq}"));
        let workspace_id = WorkspaceId::new(format!("tools-ws-{seq}"));
        let session_id = SessionId::new(format!("tools-sess-{seq}"));
        let now_ms = now_unix_ms();

        let root_display = workspace_root.to_string_lossy().replace('\\', "/");
        let root_key = if cfg!(windows) {
            root_display.to_ascii_lowercase()
        } else {
            root_display.clone()
        };

        self.store.register_device(
            device_id,
            "harness-tools",
            "native",
            format!("tools-tok-{seq}"),
            &[DeviceScope::Read, DeviceScope::Send, DeviceScope::Exec],
            now_ms,
        )?;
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
            event_id: EventId::new(format!("ev-tools-sess-{seq}")),
            command: None,
        })?;

        self.attach_session(workspace_id.clone(), session_id.clone());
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

    /// 从 harness-store 读回指定 BLAKE3 哈希的快照字节 / Read snapshot bytes from harness-store by BLAKE3 hash.
    pub fn load_snapshot_bytes(&self, blake3_hash: &str) -> Result<Option<Vec<u8>>, ToolsError> {
        Ok(self.store.get_blob(blake3_hash)?)
    }

    /// 第一阶段：写入工作区磁盘前，先将写前内容通过 harness-store 持久化为 BLAKE3 快照。
    /// Phase 1: Persist pre-write content as a BLAKE3 blob in harness-store before touching workspace disk.
    pub fn prepare_change(
        &mut self,
        batch_id: Option<u64>,
        wp: &WorkspacePath,
        operation: ChangeOperation,
        before_bytes: Option<&[u8]>,
    ) -> Result<usize, ToolsError> {
        let before_blob = match before_bytes {
            Some(bytes) => Some(self.store.put_blob(bytes, "application/octet-stream")?),
            None => None,
        };
        let seq = JOURNAL_SEQ.fetch_add(1, Ordering::Relaxed);
        let change_id = ChangeId::new(format!("chg-{seq}"));
        self.entries.push(JournalEntry {
            change_id,
            batch_id,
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

    /// 第二阶段：工作区写盘成功后记录写后 BLAKE3 与内存 diff，并可选同步进 SQLite file_change。
    /// Phase 2: After disk write succeeds, store post-write BLAKE3 + unified diff and optionally mirror to file_change.
    pub fn commit_change(
        &mut self,
        entry_idx: usize,
        before_bytes: Option<&[u8]>,
        after_bytes: Option<&[u8]>,
        unified_diff: String,
    ) -> Result<(), ToolsError> {
        let after_blob = match after_bytes {
            Some(bytes) => Some(self.store.put_blob(bytes, "application/octet-stream")?),
            None => None,
        };

        let (change_id, path_display, path_key, operation) = {
            let entry = &mut self.entries[entry_idx];
            entry.after_blob = after_blob;
            entry.unified_diff = unified_diff.clone();
            entry.phase = ChangePhase::Applied;
            (
                entry.change_id.clone(),
                entry.path_display.clone(),
                entry.path_key.clone(),
                entry.operation,
            )
        };

        if let Some(ctx) = &self.session_ctx {
            let ev_seq = JOURNAL_SEQ.fetch_add(1, Ordering::Relaxed);
            self.store.record_file_change(RecordFileChangeRequest {
                change_id,
                workspace_id: ctx.workspace_id.clone(),
                session_id: ctx.session_id.clone(),
                call_id: None,
                source_checkpoint_id: None,
                path_display,
                path_key,
                operation: operation.as_str().to_owned(),
                before_bytes: before_bytes.map(|b| b.to_vec()),
                after_bytes: after_bytes.map(|b| b.to_vec()),
                unified_diff,
                phase: ChangePhase::Applied.as_str().to_owned(),
                event_id: EventId::new(format!("ev-fc-{ev_seq}")),
                at_ms: now_unix_ms(),
            })?;
        }

        Ok(())
    }

    /// 若写盘阶段失败，将日志项标为 uncertain / Mark entry uncertain if disk write fails.
    pub fn mark_uncertain(&mut self, entry_idx: usize) {
        if let Some(entry) = self.entries.get_mut(entry_idx) {
            entry.phase = ChangePhase::Uncertain;
        }
    }

    /// 更新指定日志索引的预检状态 / Update preflight status for a set of journal entries.
    pub fn set_preflight_status(&mut self, indices: &[usize], status: PreflightStatus) {
        for &idx in indices {
            if let Some(entry) = self.entries.get_mut(idx) {
                entry.preflight_status = status;
            }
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

    /// 按逆序回滚指定日志索引列表：
    /// 1) 校验磁盘当前内容是否等于写后 after_blake3，不等则拒绝覆盖并记录 RESTORE_EXTERNAL_MODIFIED 冲突；
    /// 2) 从 harness-store 取回写前快照字节（校验 BLAKE3 一致），原样恢复磁盘文件。
    ///
    /// Roll back entries in reverse chronological order:
    /// 1) Verify disk bytes match after_blake3; if externally modified, refuse to overwrite and record conflict;
    /// 2) Fetch pre-write snapshot bytes from harness-store (verifying BLAKE3) and restore disk verbatim.
    pub fn rollback_entries(&mut self, indices: &[usize]) -> Result<RollbackReport, ToolsError> {
        let mut restored_paths = Vec::new();
        let mut conflicts = Vec::new();
        let mut conflicted_keys: HashSet<String> = HashSet::new();

        for &idx in indices.iter().rev() {
            let Some(entry) = self.entries.get(idx).cloned() else {
                continue;
            };
            if entry.phase != ChangePhase::Applied {
                continue;
            }

            // 同一文件在同批次中若后序步骤已被外部修改，前序回滚也必须跳过，避免覆盖用户外部修改。
            // If a later change on the same path hit an external modification conflict, skip earlier steps too.
            if conflicted_keys.contains(&entry.path_key) {
                conflicts.push(RollbackConflict {
                    code: RejectionCode::RestoreExternalModified,
                    change_id: entry.change_id.clone(),
                    path_display: entry.path_display.clone(),
                    expected_after_blake3: entry.after_blob.as_ref().map(|b| b.blake3.clone()),
                    actual_disk_blake3: None,
                    reason: "skipped earlier step on path already marked externally modified".to_owned(),
                });
                continue;
            }

            let actual_disk_bytes = if entry.abs_path.exists() {
                Some(std::fs::read(&entry.abs_path)?)
            } else {
                None
            };
            let actual_disk_blake3 = actual_disk_bytes
                .as_ref()
                .map(|b| compute_blake3(b).0);
            let expected_after_blake3 = entry.after_blob.as_ref().map(|b| b.blake3.clone());

            if actual_disk_blake3 != expected_after_blake3 {
                conflicted_keys.insert(entry.path_key.clone());
                conflicts.push(RollbackConflict {
                    code: RejectionCode::RestoreExternalModified,
                    change_id: entry.change_id.clone(),
                    path_display: entry.path_display.clone(),
                    expected_after_blake3,
                    actual_disk_blake3,
                    reason: "RESTORE_EXTERNAL_MODIFIED: target file on disk no longer matches after_blake3".to_owned(),
                });
                continue;
            }

            let restored_before_bytes = match &entry.before_blob {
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
                    atomic_write_bytes(&entry.abs_path, &bytes)?;
                    Some(bytes)
                }
                None => {
                    atomic_remove_file(&entry.abs_path)?;
                    None
                }
            };

            if let Some(entry_mut) = self.entries.get_mut(idx) {
                entry_mut.phase = ChangePhase::Restored;
            }
            restored_paths.push(entry.path_display.clone());

            if let Some(ctx) = &self.session_ctx {
                let seq = JOURNAL_SEQ.fetch_add(1, Ordering::Relaxed);
                let restore_op = match entry.before_blob {
                    Some(_) => ChangeOperation::Replace,
                    None => ChangeOperation::Delete,
                };
                self.store.record_file_change(RecordFileChangeRequest {
                    change_id: ChangeId::new(format!("{}-restore-{seq}", entry.change_id.as_str())),
                    workspace_id: ctx.workspace_id.clone(),
                    session_id: ctx.session_id.clone(),
                    call_id: None,
                    source_checkpoint_id: None,
                    path_display: entry.path_display.clone(),
                    path_key: entry.path_key.clone(),
                    operation: restore_op.as_str().to_owned(),
                    before_bytes: actual_disk_bytes,
                    after_bytes: restored_before_bytes,
                    unified_diff: String::new(),
                    phase: ChangePhase::Restored.as_str().to_owned(),
                    event_id: EventId::new(format!("ev-fc-restore-{seq}")),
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
