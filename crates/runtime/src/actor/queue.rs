//! Accepts inputs and keeps them in order until their turn starts.

use super::*;

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    /// Starts the turn of an input, or queues it if the session is busy and tells the running turn that it waits.
    pub(super) async fn submit_turn(
        &mut self,
        request: TurnRequest,
        mut deferred: Option<DeferredInput>,
        reply: Reply<TurnOutcome>,
    ) {
        let input_id = InputId(request.input_id.clone().unwrap_or_else(|| format!("input-{}", self.next_input_seq)));
        self.next_input_seq += 1;
        let from_user = request.job_notification_meta.is_none();
        // A cache probe is background work: a user turn cancels it instead of queueing behind it.
        if self.active_turn.is_none() && self.preparing.is_none() && from_user {
            if let Some(probe) = self.cache_probe.take() {
                probe.cancel.cancel();
                drop(probe);
                self.publish_cache_status(false);
            }
        }
        let busy = !self.is_idle();
        if busy && from_user && self.pending_turns.len() >= self.max_pending_turns {
            let _ = reply.send(Err(RuntimeError::QueueFull { capacity: self.max_pending_turns }));
            return;
        }
        if let Some(turn) = self.active_turn.as_mut() {
            if let Some(input) = deferred.as_mut() {
                input.route = turn.last_executed_target.clone();
                input.origin_run = Some(turn.run_id.clone());
            }
            let steer = deferred.as_ref().is_some_and(|input| input.policy == InputPolicy::Steer);
            let boundary = self.backend.input_boundary(&self.session_id, &turn.step_provider_id);
            turn.announce_input(boundary, steer, from_user);
        }
        let device_id = deferred.as_ref().map_or_else(|| DeviceId::new("local-device"), |d| d.device_id.clone());
        self.pending_turns.push_back(QueuedTurn { input_id, device_id, request, deferred, reply });
        if !busy {
            self.start_next_queued_turn().await;
        } else if let Some(turn) = &self.active_turn {
            self.ask_for_next_step(turn);
        }
    }

    /// Takes back a user message that no turn has picked up yet. It leaves the queue only after `commit` has recorded
    /// that in the store.
    pub(super) fn withdraw_queued_input(
        &mut self,
        input_id: &InputId,
        commit: PendingInputFence,
    ) -> Result<bool, RuntimeError> {
        let queued = self.pending_turns.iter().enumerate().find_map(|(index, turn)| {
            let withdrawable = turn.input_id == *input_id
                && turn.deferred.as_ref().is_some_and(|input| input.policy != InputPolicy::Steer)
                && turn.request.override_selector.is_none()
                && turn.request.job_notification_meta.is_none();
            turn.request.accepted_message_id.as_ref().filter(|_| withdrawable).map(|message_id| (index, message_id))
        });
        let Some((index, message_id)) = queued else { return Ok(false) };
        if !commit(message_id)? {
            return Ok(false);
        }
        // Drop the admission channels: their waiter treats this as closed
        // and leaves the cancellation already committed by the fence alone.
        self.pending_turns.remove(index);
        if let Some(turn) = &self.active_turn {
            if self.pending_turns.is_empty() {
                turn.input_control.clear_queue_waiting();
            }
            self.ask_for_next_step(turn);
        }
        Ok(true)
    }

    pub(super) async fn start_next_queued_turn(&mut self) {
        debug_assert!(self.preparing.is_none() && self.cache_probe.is_none());
        while let Some(mut next) = self.pending_turns.pop_front() {
            if let Some(input) = next.deferred.take() {
                if input.disposition.send(InputDisposition::Prepare).is_ok() {
                    self.preparing = Some((next, input.prepared));
                    break;
                }
                let _ = next.reply.send(Err(RuntimeError::ActorClosed));
                continue;
            }
            if self.try_start_turn(next).await {
                break;
            }
        }
    }
}

impl ActiveTurn {
    /// Another input waits. A user steer ends the running step early where that is possible.
    fn announce_input(&mut self, boundary: InputBoundary, steer: bool, from_user: bool) {
        // Signal waiting/steer on input_control for all boundaries so native bridges
        // (including AGY CLI) can yield cleanly at tool boundaries and promote running tools on steer.
        let open_tool_calls = self.input_control.enqueue(steer);
        if from_user {
            self.input_control.mark_user_waiting();
        }
        if !steer || self.cancel.is_cancelled() {
            return;
        }
        // A steer does not wait for the model. A native run is interrupted only while it has
        // no tool call open: open calls are detached by the fence and then end the run.
        // A steer-policy notice (quota wrap-up) still waits for the native run's own boundary.
        let interrupt = match boundary {
            InputBoundary::Api => true,
            InputBoundary::ClaudeSdk | InputBoundary::NextTurn => from_user && open_tool_calls == 0,
        };
        if interrupt || (from_user && boundary == InputBoundary::NextTurn) {
            self.end_reason = Some("user_steered".to_string());
        }
        // In-flight tools get the fence, not the hard stop token.
        if interrupt && !matches!(self.phase, InFlightPhase::RunningTools(_)) {
            self.cancel.cancel();
        }
    }
}
