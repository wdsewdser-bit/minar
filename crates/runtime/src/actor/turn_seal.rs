//! Stores a finished turn under a new checkpoint and moves its messages into the window.

use super::turn_finish::TurnEnd;
use super::*;
use crate::rewind::TurnCommitOutcome;

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    /// Fails only for a turn with a job notice, because the store still holds that notice as pending. Any other turn that
    /// cannot be stored goes on in memory, with a warning.
    pub(super) async fn seal_turn(&mut self, turn: &mut ActiveTurn, end: &TurnEnd) -> Result<(), RuntimeError> {
        let mut messages = take_turn_messages(turn, end);
        let stored_seqs = self.stored_note_evidence(&messages).await;
        let extracted_notes = self.extract_turn_notes_with_stored(&mut messages, &mut turn.rejections, stored_seqs);
        let explored = self.count_exploration(turn, &messages);
        self.measure_finished_window(turn, end.status, &messages);
        let checkpoint_id = CheckpointId(next_uid("ckpt-turn"));
        let tx_start = self.choose_tx_start(&checkpoint_id, explored);
        let engine = self.tower_engine.as_ref().expect("only a turn with a context tower is sealed");
        let mut request = StoreTurnCommitRequest {
            session_id: self.session_id.clone(),
            run_id: turn.run_id.clone(),
            messages,
            prior_window_messages: self.window_messages.clone(),
            extracted_notes,
            is_tx_start: tx_start.as_ref() == Some(&checkpoint_id),
            mark_tx_start_checkpoint_id: tx_start.filter(|id| *id != checkpoint_id),
            checkpoint_id,
            has_applied_writes: turn.applied_file_changes > 0,
            preflight_status: turn.preflight_status,
            last_cache_activity_ms: self.last_cache_activity_ms,
            last_canonical_input_usage: self.last_canonical_input_usage,
            tower_state: engine.state().clone(),
            context_hash: match &turn.last_assembled {
                Some(context) => context.prefix_blob.blake3.clone(),
                None => engine.snapshot_blob().blake3,
            },
            at_ms: clock::now_ms(),
        };
        let notification = end.notification.then(|| NotificationTurnCommit {
            ids: std::mem::take(&mut turn.request.job_notification_ids),
            started: turn
                .events
                .iter()
                .find(|event| matches!(event, PersistentEvent::RunStarted { .. }))
                .expect("active turn always has a start event")
                .clone(),
            finished: end.finished.clone(),
            pause_wakes: end.pause_job_wakes,
            quota_recovery_scheduled: turn.quota_recovery_scheduled,
        });
        let deferred_receipts = turn.deferred_job_receipts.take();
        let store = Arc::clone(&self.store);
        let (request, stored) = tokio::task::spawn_blocking(move || {
            let stored = persist_turn_commit_with_notifications(&store, &mut request, notification, deferred_receipts);
            (request, stored)
        })
        .await
        .unwrap_or_else(|error| panic!("turn commit blocking task panicked: {error}"));
        match stored {
            Ok(outcome) => self.adopt_commit(turn, &request, outcome),
            Err(error) => {
                eprintln!("store turn commit failed for {}/{}: {error}", self.session_id, turn.run_id);
                if end.notification {
                    return Err(error);
                }
                turn.notify("TURN_PERSIST_SKIPPED", format!("store turn commit skipped: {error}"));
            }
        }
        // The request holds the numbers that the store gave out, or the ones from before if it failed.
        if let Some(engine) = self.tower_engine.as_mut() {
            for note in request.extracted_notes {
                engine.upsert_note(note);
            }
        }
        self.window_messages.extend(request.messages);
        Ok(())
    }

    /// Adds what the turn read and thought to the totals of the open transaction. Returns whether there was any.
    fn count_exploration(&mut self, turn: &ActiveTurn, messages: &[Message]) -> bool {
        if !self.features.enable_rewind_squash {
            return false;
        }
        let explored = compute_exploration_tokens(messages);
        let reported = turn.last_usage.as_ref().and_then(|usage| usage.reasoning_tokens);
        let thought = reported.unwrap_or_else(|| estimate_tokens(&turn.reasoning_text));
        self.cumulative_tx_exploration_tokens = self.cumulative_tx_exploration_tokens.saturating_add(explored);
        self.cumulative_tx_thinking_tokens = self.cumulative_tx_thinking_tokens.saturating_add(thought);
        explored > 0 || thought > 0
    }

    /// Takes over how full the turn left the window. The sample of a single request goes first: the usage of a bridge
    /// turn adds up all its requests, and after a failure it is only an estimate.
    fn measure_finished_window(&mut self, turn: &ActiveTurn, status: RunStatus, messages: &[Message]) {
        let succeeded = status == RunStatus::Succeeded;
        let sample = turn.window_sample(status);
        let reported = turn.last_usage.as_ref().map(compute_handoff_input_usage);
        if sample > 0 {
            if succeeded || self.can_keep_interrupted_sample(sample) {
                self.apply_context_sample(sample);
            }
        } else if let Some(usage) = reported.filter(|usage| usage.total_input_tokens > 0) {
            if succeeded || self.can_keep_interrupted_sample(usage.total_input_tokens) {
                self.estimated_window_tokens = usage.total_input_tokens;
                self.last_canonical_input_usage = Some(usage);
                self.window_usage_source = WindowUsageSource::ReportedCanonical;
            }
        } else if succeeded || self.last_canonical_input_usage.is_none() {
            self.last_canonical_input_usage = None;
            self.estimated_window_tokens = turn
                .estimated_prepared_input_tokens()
                .unwrap_or_else(|| estimate_local_window_tokens(self.tower_engine.as_ref(), messages));
            self.window_usage_source = WindowUsageSource::LocalEstimated;
        }
    }

    /// Once the exploration is worth a squash, the checkpoint from before it becomes the start of the transaction.
    /// Returns the checkpoint to mark. `sealing` is the one that this turn is about to seal.
    fn choose_tx_start(&mut self, sealing: &CheckpointId, explored: bool) -> Option<CheckpointId> {
        if !self.features.enable_rewind_squash {
            return None;
        }
        if explored && self.tx_start_checkpoint.is_none() && self.exploration_basis_checkpoint.is_none() {
            self.exploration_basis_checkpoint = self.last_squashable_checkpoint().cloned();
        }
        let basis = self.exploration_basis_checkpoint.as_ref().map_or(sealing, |basis| &basis.checkpoint_id);
        should_mark_tx_start(
            self.cumulative_tx_exploration_tokens,
            self.cumulative_tx_thinking_tokens,
            self.tx_start_checkpoint.as_ref().map(|start| &start.checkpoint_id),
            Some(basis),
        )
    }

    /// A cancellation still seals the window, but without a native anchor it cannot replace the last boundary that has
    /// one. The sessions of an API have no anchors at all and keep the cancelled input before the boundary.
    fn last_squashable_checkpoint(&self) -> Option<&CheckpointEntry> {
        let active = self.active_checkpoint.as_ref()?;
        let of_window = |cp: &&CheckpointEntry| cp.epoch_no == active.epoch_no;
        let anchored = self.checkpoints.iter().filter(of_window).any(|cp| cp.backend_checkpoint_ref.is_some());
        let earlier = self.checkpoints.iter().rev().filter(of_window).filter(|cp| cp.through_seq < active.through_seq);
        std::iter::once(active).chain(earlier).find(|cp| {
            !anchored
                || !cp.checkpoint_id.as_str().starts_with("ckpt-cancelled-")
                || cp.backend_checkpoint_ref.is_some()
        })
    }

    fn adopt_commit(&mut self, turn: &mut ActiveTurn, request: &StoreTurnCommitRequest, outcome: TurnCommitOutcome) {
        if outcome.job_wakes_resumed {
            self.job_wake.notify_one();
        }
        let last_seq = request.messages.iter().map(|message| message.seq).max().unwrap_or(0);
        self.next_msg_seq = self.next_msg_seq.max(last_seq + 1).max(outcome.final_seq + 1);
        turn.add_stored_events(outcome.persisted_events);
        self.last_file_change_cut = outcome.checkpoint.file_change_cut;
        if let Some(earlier) = &request.mark_tx_start_checkpoint_id {
            if let Some(cp) = self.checkpoints.iter_mut().find(|cp| cp.checkpoint_id == *earlier) {
                cp.is_tx_start = true;
                self.tx_start_checkpoint = Some(cp.clone());
            }
        }
        self.adopt_checkpoint(outcome.checkpoint);
        if request.is_tx_start || request.mark_tx_start_checkpoint_id.is_some() {
            self.exploration_basis_checkpoint = None;
        }
    }
}

/// The messages of the turn in the form in which they are stored.
fn take_turn_messages(turn: &mut ActiveTurn, end: &TurnEnd) -> Vec<Message> {
    let mut messages = std::mem::take(&mut turn.messages);
    if end.pause_job_wakes || (end.notification && turn.quota_recovery_scheduled) {
        // The notice comes again. Until then the timeline shows its card, but the model does not see the failed prompt.
        messages.retain(|message| !message.native_items.iter().any(|item| item.kind == "job_notification"));
    }
    // The answer was shown under this id while it was streamed.
    if let Some(message) = messages.iter_mut().rev().find(|message| message.role == Role::Assistant) {
        message.id = MessageId::new(format!("msg_{}", turn.run_id.as_str()));
    }
    messages
}

pub(super) fn compute_exploration_tokens(messages: &[Message]) -> u64 {
    messages
        .iter()
        .map(|m| {
            m.blocks
                .iter()
                .map(|b| match b {
                    Block::ToolResult { content, .. } => estimate_tokens(content),
                    Block::ToolUse { input, .. } => estimate_tokens(&input.to_string()),
                    _ => 0,
                })
                .sum::<u64>()
        })
        .sum()
}
