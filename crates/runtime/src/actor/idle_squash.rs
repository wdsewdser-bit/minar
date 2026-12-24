//! Squashes the open transaction at the end of a turn: a summary replaces the exploration behind a finished change.

use super::turn_finish::TurnEnd;
use super::*;

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    /// Goes by the abilities of the model that ran the turn. The router is already back at the baseline.
    pub(super) fn judge_idle_squash(&self, turn: &ActiveTurn, end: &TurnEnd) -> SquashDecision {
        if end.status != RunStatus::Succeeded || turn.end_reason.is_some() {
            return SquashDecision::skip(SquashSkipReason::TurnNotSucceeded);
        }
        // Where handoffs keep the window small, only the model itself can ask for a squash.
        let hands_off = self.features.enable_skeletal_handoff
            && self.tower_engine.as_ref().is_some_and(|engine| engine.config().auto_handoff_on_force);
        if hands_off && !turn.explicit_squash_requested {
            return SquashDecision::skip(SquashSkipReason::FeatureDisabled);
        }
        evaluate_idle_squash_policy(&IdleSquashContext {
            features: self.features.clone(),
            capabilities: end.caps.clone(),
            has_tx_start_checkpoint: match &self.tower_engine {
                Some(_) => self.tx_start_checkpoint.is_some(),
                None => turn.request.has_tx_start_checkpoint,
            },
            applied_file_changes: turn.applied_file_changes,
            explicit_squash_requested: turn.explicit_squash_requested,
            preflight_status: turn.preflight_status,
        })
    }

    pub(super) async fn squash_idle_window(&mut self, turn: &mut ActiveTurn, end: &TurnEnd) -> SquashOutcome {
        let needs_anchor =
            end.caps.rewind_available && end.caps.squash_strategy == harness_types::SquashStrategy::ResumeSessionAt;
        let Some(start) = self.automatic_squash_basis(needs_anchor).cloned() else {
            return SquashOutcome::NoActiveTransaction;
        };
        let anchor = self.checkpoint_anchor(&start);
        if needs_anchor {
            if let Err(error) = self.validate_squash_anchor(&end.target.provider_id, anchor.as_deref()) {
                // Expected for the first squash after a handoff: a new native window has nothing to rewind to until a
                // turn is sealed in it.
                let expected = !turn.explicit_squash_requested
                    && anchor.is_none()
                    && start.checkpoint_id.as_str().starts_with("ckpt-handoff-");
                if !expected {
                    turn.events.push(PersistentEvent::ProviderWarning {
                        code: "REWIND_SQUASH_SKIPPED".into(),
                        message: format!("自动挤压未执行 / Automatic squash skipped: {error}"),
                    });
                }
                self.tx_start_checkpoint = None;
                self.exploration_basis_checkpoint = None;
                self.cumulative_tx_exploration_tokens = 0;
                self.cumulative_tx_thinking_tokens = 0;
                return SquashOutcome::NoActiveTransaction;
            }
        }
        let outcome = self.execute_idle_squash(turn, end, start, anchor).await;
        match &outcome {
            SquashOutcome::Executed { rewound_messages, .. } => self.adopt_squashed_window(rewound_messages.clone()),
            SquashOutcome::DegradeToHandoffOnly { warning } => turn.notify("REWIND_SQUASH_DEGRADED", warning.clone()),
            SquashOutcome::Rejected(rejection) => turn.rejections.push(rejection.clone()),
            SquashOutcome::SkippedDisabled | SquashOutcome::NoActiveTransaction => {}
        }
        outcome
    }

    fn validate_squash_anchor(&self, provider: &ProviderId, anchor: Option<&str>) -> Result<(), RuntimeError> {
        let anchor = anchor.ok_or_else(|| {
            RuntimeError::InvalidArgument("UNSAFE_REWIND_ANCHOR: no deliverable native checkpoint".into())
        })?;
        self.backend.validate_rewind_target(&self.session_id, provider, anchor)
    }

    async fn execute_idle_squash(
        &mut self,
        turn: &mut ActiveTurn,
        end: &TurnEnd,
        start: CheckpointEntry,
        anchor: Option<String>,
    ) -> SquashOutcome {
        let through_seq = match &self.active_checkpoint {
            Some(checkpoint) => checkpoint.through_seq,
            None => self.window_messages.iter().map(|message| message.seq).max().unwrap_or(0),
        };
        let engine = self.tower_engine.as_ref().expect("only a window with a context tower is squashed");
        let answer = turn.assistant_text.clone();
        let request = StoreRewindSquashRequest {
            session_id: self.session_id.clone(),
            squash_input: RewindSquashInput {
                features: self.features.clone(),
                capabilities: end.caps.clone(),
                tx_start_through_seq: start.through_seq,
                from_seq: start.through_seq.saturating_add(1),
                tx_start_checkpoint_id: Some(start.checkpoint_id),
                tx_start_native_ref: anchor,
                through_seq,
                has_applied_file_writes: turn.applied_file_changes > 0,
                explicit_squash_requested: turn.explicit_squash_requested,
                preflight_status: turn.preflight_status.into(),
                rationales: if answer.trim().is_empty() { Vec::new() } else { vec![answer] },
                file_diffs: Vec::new(),
                window_messages: self.window_messages.clone(),
            },
            tower_state: engine.state().clone(),
            file_change_cut: self.last_file_change_cut,
        };
        let store = Arc::clone(&self.store);
        let stored = tokio::task::spawn_blocking(move || execute_store_rewind_squash(&store, &request))
            .await
            .unwrap_or_else(|error| Err(RuntimeError::Store(format!("rewind squash task failed: {error}"))));
        match stored {
            Ok(stored) => {
                turn.add_stored_events(stored.persisted_events);
                if let Some(checkpoint) = stored.sealed_checkpoint {
                    self.adopt_checkpoint(checkpoint);
                }
                stored.outcome
            }
            Err(error) => {
                turn.notify("SQUASH_PERSIST_ERROR", error.to_string());
                SquashOutcome::NoActiveTransaction
            }
        }
    }
}
