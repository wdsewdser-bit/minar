//! What a revert would change. Everything here only reads: a stale request, a missing snapshot or an unreachable
//! target is found before the disk or the session changes.

use super::tx_helpers::ResolvedTargetInfo;
use super::*;

pub(super) struct RevertPlan {
    pub(super) target: ResolvedTargetInfo,
    /// None if the revert leaves the files alone.
    pub(super) files: Option<FilePlan>,
    /// None if the revert leaves the conversation alone.
    pub(super) context: Option<ContextPlan>,
    /// The session as it is now.
    pub(super) current: ReconstructedSessionContext,
}

pub(super) struct FilePlan {
    pub(super) workspace_root: PathBuf,
    pub(super) ready: Vec<PreparedFileRestore>,
    pub(super) conflicts: Vec<FileRestoreConflict>,
}

/// The conversation as it was at the target.
pub(super) struct ContextPlan {
    pub(super) window: RevertedWindow,
    /// Messages of the current window that come after the target.
    pub(super) truncated: Vec<MessageId>,
    pub(super) input_usage: Option<HandoffInputUsage>,
    tower_state: TowerStateSnapshot,
}

/// The messages after a revert. The squash message, if any, is also the last of them.
pub(super) struct RevertedWindow {
    pub(super) messages: Vec<Message>,
    pub(super) squash: Option<Message>,
}

impl RevertPlan {
    pub(super) fn load(store: &Store, req: &RevertRequest) -> Result<Self, RuntimeError> {
        let target = resolve_target_from_store(store, &req.session_id, &req.target)?;
        if let Some(expected) = req.expected_seq {
            check_last_seq(store, &req.session_id, expected)?;
        }
        let files = match req.mode {
            RevertMode::FilesOnly | RevertMode::Both => Some(plan_files(store, req, &target)?),
            RevertMode::ContextOnly => None,
        };
        let current = reconstruct_session_context_up_to(store, &req.session_id, None, None)?;
        let context = match req.mode {
            RevertMode::ContextOnly | RevertMode::Both => Some(plan_context(store, req, &target, &current)?),
            RevertMode::FilesOnly => None,
        };
        let plan = Self { target, files, context, current };
        if !plan.changes_files() && !plan.changes_conversation(store)? {
            return Err(RuntimeError::InvalidArgument("NOTHING_TO_REVERT: there is nothing to revert".into()));
        }
        Ok(plan)
    }

    fn changes_files(&self) -> bool {
        self.files.as_ref().is_some_and(|files| !files.ready.is_empty() || !files.conflicts.is_empty())
    }

    fn changes_conversation(&self, store: &Store) -> Result<bool, StoreError> {
        let Some(context) = &self.context else { return Ok(false) };
        let (now, then) = (&self.current.window_messages, &context.window.messages);
        if now.iter().map(|m| &m.id).ne(then.iter().map(|m| &m.id)) {
            return Ok(true);
        }
        // The reconstructed window omits turns that never sealed a checkpoint (failed runs) and
        // everything before a window change, yet those messages are still visible on the timeline.
        // A context revert must be able to retire them (is_squashed) even if the window is unchanged.
        store.read_with(|c| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM message WHERE session_id=?1 AND finalized_seq>?2
           AND is_squashed=0 AND role IN ('user','assistant'))",
                (self.current.session_id.as_str(), self.target.through_seq as i64),
                |r| r.get(0),
            )?)
        })
    }

    /// The backend's own checkpoint at the target, if it made one.
    pub(super) fn backend_ref(&self) -> Option<String> {
        let id = self.target.checkpoint_id.as_ref()?;
        self.current.checkpoints.iter().find(|cp| &cp.checkpoint_id == id)?.backend_checkpoint_ref.clone()
    }

    /// The plan as the user reviews it. The fingerprint covers journal rows, resolved paths and file hashes, not only
    /// the names shown; file contents and absolute paths stay in this function.
    pub(super) fn preview(&self, req: &RevertRequest) -> Result<RevertPreview, RuntimeError> {
        const MAX_DISPLAY: usize = 100;
        let (ready, blocked): (&[_], &[_]) =
            self.files.as_ref().map_or((&[], &[]), |files| (&files.ready, &files.conflicts));
        let (removed_ids, restored_ids) = self.changed_messages();
        let signature: Vec<_> = ready
            .iter()
            .map(|path| {
                json!([
                    path.path_key,
                    path.abs_path.to_string_lossy(),
                    path.change_ids,
                    path.before_bytes.is_some(),
                    path.before_blake3,
                    path.sampled_disk_blake3,
                ])
            })
            .collect();
        let target = &self.target;
        let plan = serde_json::to_vec(&json!([
            "rewind-review-v1",
            req.session_id,
            req.mode,
            req.target,
            req.context_revert_mode,
            target.checkpoint_id,
            target.through_seq,
            target.through_gseq,
            target.file_change_cut,
            target.workspace_id,
            self.current.tower_state.epoch_id,
            removed_ids,
            restored_ids,
            signature,
            blocked,
        ]))
        .map_err(StoreError::from)?;
        Ok(RevertPreview {
            target_through_seq: target.through_seq.to_string(),
            target_checkpoint_id: target.checkpoint_id.clone(),
            target_file_change_cut: target.file_change_cut.to_string(),
            mode: req.mode,
            context_messages_removed: removed_ids.len(),
            context_messages_restored: restored_ids.len(),
            paths: ready.iter().take(MAX_DISPLAY).map(preview_path).collect(),
            conflicts: blocked.iter().take(MAX_DISPLAY).map(preview_conflict).collect(),
            path_count: ready.len(),
            conflict_count: blocked.len(),
            fingerprint: blake3::hash(&plan).to_hex().to_string(),
        })
    }

    /// Messages that leave the window and messages that come back into it.
    fn changed_messages(&self) -> (Vec<&MessageId>, Vec<&MessageId>) {
        let Some(ContextPlan { window, .. }) = &self.context else { return (Vec::new(), Vec::new()) };
        let now = &self.current.window_messages;
        let squash = window.squash.as_ref().map(|squash| &squash.id);
        let ids_now: BTreeSet<_> = now.iter().map(|m| &m.id).collect();
        let ids_then: BTreeSet<_> = window.messages.iter().map(|m| &m.id).collect();
        let removed = now.iter().map(|m| &m.id).filter(|id| !ids_then.contains(id)).collect();
        let restored =
            window.messages.iter().map(|m| &m.id).filter(|id| !ids_now.contains(id) && Some(*id) != squash).collect();
        (removed, restored)
    }
}

impl ContextPlan {
    /// The tower of the target, sealed again as the epoch after the current one.
    pub(super) fn next_tower(
        &self,
        current_epoch: u64,
        cfg: &ContextAssemblyConfig,
        features: &HarnessFeatures,
    ) -> TowerStateSnapshot {
        let mut state = self.tower_state.clone();
        state.epoch_no = current_epoch + 1;
        state.epoch_id = EpochId(format!("epoch-{}", state.epoch_no));
        let mut tower = TowerEngine::from_snapshot(cfg.clone(), state);
        let state = tower.state();
        let empty = state.pinned_items.is_empty()
            && state.notes.is_empty()
            && state.chapter_cards.is_empty()
            && state.hot_files.is_empty()
            && state.recent_skeletal_history.is_empty();
        if empty {
            tower.state_mut().sealed_layer3_text = None;
        } else {
            tower.rebuild_sealed_layer3(features, &self.window.messages);
        }
        tower.state().clone()
    }
}

fn check_last_seq(store: &Store, session_id: &SessionId, expected: u64) -> Result<(), StoreError> {
    let stream_id = session_id.as_str();
    let actual: u64 = store.read_with(|c| {
        c.query_row("SELECT last_seq FROM stream WHERE id = ?1", [stream_id], |row| row.get(0))
            .optional()?
            .ok_or_else(|| StoreError::NotFound { entity: "stream", id: stream_id.to_owned() })
    })?;
    if actual != expected {
        return Err(StoreError::RevisionConflict {
            stream_id: stream_id.to_owned(),
            expected_seq: expected,
            actual_seq: actual,
        });
    }
    Ok(())
}

/// Loads every snapshot and compares every path with the disk.
fn plan_files(store: &Store, req: &RevertRequest, target: &ResolvedTargetInfo) -> Result<FilePlan, RuntimeError> {
    let unreachable: bool = store.read_with(|c| {
        Ok(c.query_row(
            &format!(
                "{REWIND_FILE_SOURCES}
             SELECT EXISTS(SELECT 1 FROM file_change fc JOIN event source ON source.gseq=fc.prepared_gseq
             WHERE fc.workspace_id=?1 AND fc.phase='restored' AND fc.completed_gseq>?2
             AND source.stream_id IN (SELECT id FROM rewind_file_sources)
             AND fc.checkpoint_gseq <= ?2)"
            ),
            (target.workspace_id.as_str(), target.file_change_cut, req.session_id.as_str()),
            |r| r.get(0),
        )?)
    })?;
    if unreachable {
        return Err(RuntimeError::InvalidArgument(
            "UNREACHABLE_FILE_CHECKPOINT: target includes already restored writes".into(),
        ));
    }
    let workspace_root = req.workspace_root.clone().ok_or_else(|| {
        RuntimeError::InvalidArgument("workspace_root is required for files_only or both revert".to_string())
    })?;
    let records = query_file_changes_after_cut(store, &target.workspace_id, &req.session_id, target.file_change_cut)?;
    let (ready, conflicts) = prepare_file_restores(store, &workspace_root, &records)?;
    Ok(FilePlan { workspace_root, ready, conflicts })
}

fn plan_context(
    store: &Store,
    req: &RevertRequest,
    target: &ResolvedTargetInfo,
    current: &ReconstructedSessionContext,
) -> Result<ContextPlan, RuntimeError> {
    let through_seq = target.through_seq;
    let then = reconstruct_session_context_up_to(store, &req.session_id, Some(through_seq), target.through_gseq)?;
    let truncated: Vec<_> =
        current.window_messages.iter().filter(|m| m.seq > through_seq).map(|m| m.id.clone()).collect();
    let squash = fold_message(&req.context_revert_mode, through_seq, truncated.len());
    let mut messages = then.window_messages;
    messages.extend(squash.clone());
    Ok(ContextPlan {
        window: RevertedWindow { messages, squash },
        truncated,
        input_usage: then.last_canonical_input_usage,
        tower_state: then.tower_state,
    })
}

/// The message that stands in for the dropped part of the conversation.
fn fold_message(mode: &ContextRevertMode, through_seq: u64, dropped: usize) -> Option<Message> {
    let ContextRevertMode::FoldToSquash { summary } = mode else { return None };
    if dropped == 0 && summary.is_none() {
        return None;
    }
    let text = summary.clone().unwrap_or_else(|| {
        format!("Reverted to seq #{through_seq} ({dropped} later messages were cut off and folded)")
    });
    let text = normalize_newlines(&text);
    Some(Message {
        id: MessageId(next_uid("msg-revert-squash")),
        seq: through_seq,
        role: Role::System,
        blocks: vec![Block::SystemSquash { summary: text.clone(), squashed_through_seq: through_seq }],
        extracted_notes: Vec::new(),
        skeletal_summary: text,
        canonical_bytes_ref: None,
        source: Provenance::CoreSynthetic,
        is_pinned: false,
        complete: true,
        native_items: Vec::new(),
    })
}

fn preview_path(path: &PreparedFileRestore) -> RevertPreviewPath {
    RevertPreviewPath {
        path: path.path_display.clone(),
        action: if path.before_bytes.is_some() { "restore" } else { "remove" },
    }
}

fn preview_conflict(conflict: &FileRestoreConflict) -> RevertPreviewConflict {
    // The full reason names the absolute path.
    const UNSAFE_PATH: &str = "unsafe or unresolvable restore path";
    let names_path = conflict.reason.strip_prefix(UNSAFE_PATH).is_some_and(|rest| rest.starts_with(':'));
    RevertPreviewConflict {
        path: conflict.path_display.clone(),
        code: conflict.code,
        reason: if names_path { UNSAFE_PATH.to_owned() } else { conflict.reason.clone() },
    }
}
