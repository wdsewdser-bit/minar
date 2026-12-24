//! The message loop of a session: it takes one command, timer or finished step at a time, and ends cleanly.

use super::*;

/// How long a cancelled turn may take to wind down before the actor force-finishes it.
const CANCEL_GRACE: Duration = Duration::from_secs(30);

/// 关闭时等待已 abort 的步骤/工具任务退出的上限 / Bounded wait for aborted step/tool tasks.
const SHUTDOWN_ABORT_TIMEOUT: Duration = Duration::from_secs(2);

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    pub(super) async fn run_loop(mut self, mut rx: mpsc::Receiver<ActorCommand>) {
        let mut shutdown_reply: Option<oneshot::Sender<()>> = None;
        let mut last_cache_tick = crate::clock_util::now(self.clock.as_ref());

        loop {
            // A snapshot or other control message must not postpone the next
            // probe by restarting a relative sleep from scratch.
            let cache_deadline = if self.active_turn.is_none() && self.preparing.is_none() && self.cache_probe.is_none()
            {
                self.idle_cache_deadline(last_cache_tick)
            } else {
                None
            };
            match self.active_turn.take() {
                None => match tokio::select! {
                    biased;
                    result = async { (&mut self.cache_probe.as_mut().expect("in-flight cache probe").result).await }, if self.cache_probe.is_some() => {
                        self.complete_cache_probe(result);
                        self.start_next_queued_turn().await;
                        continue;
                    }
                    cmd = rx.recv() => cmd,
                    result = async { (&mut self.preparing.as_mut().expect("polled only while preparing").1).await }, if self.preparing.is_some() => {
                        let (mut queued, _) = self.preparing.take().expect("prepared input");
                        let started = match result {
                            Ok(mut request) => {
                                request.input_id = queued.request.input_id.take();
                                request.accepted_message_id = queued.request.accepted_message_id.take();
                                request.override_selector = queued.request.override_selector.take();
                                queued.request = request;
                                self.try_start_turn(queued).await
                            }
                            Err(_) => { let _ = queued.reply.send(Err(RuntimeError::ActorClosed)); false }
                        };
                        if !started { self.start_next_queued_turn().await; }
                        continue;
                    }
                    // Notify retains one permit while busy. The worker drains the durable queue.
                    _ = self.job_wake.notified(), if self.idle_wake_tx.is_some() && self.preparing.is_none() && self.cache_probe.is_none() => {
                        if let Some(tx) = &self.idle_wake_tx {
                            let _ = tx.try_send(());
                        }
                        continue;
                    }
                    _ = crate::clock_util::sleep_until(self.clock.as_ref(), cache_deadline.unwrap_or(last_cache_tick)), if cache_deadline.is_some() => {
                        last_cache_tick = crate::clock_util::now(self.clock.as_ref());
                        self.tick_cache_keepalive();
                        continue;
                    }
                } {
                    Some(cmd) => {
                        if let Some(reply) = self.handle_command(cmd).await {
                            shutdown_reply = reply;
                            break;
                        }
                    }
                    None => break,
                },
                Some(mut turn) => {
                    // A cancelled turn that has not wound down by the deadline is force-finished.
                    let cancel_deadline = turn.cancel.is_cancelled().then(|| {
                        *turn.cancel_deadline.get_or_insert_with(|| tokio::time::Instant::now() + CANCEL_GRACE)
                    });
                    tokio::select! {
                        biased;
                        _ = tokio::time::sleep_until(cancel_deadline.unwrap_or_else(tokio::time::Instant::now)), if cancel_deadline.is_some() => {
                            self.force_finish_cancelled(turn).await;
                        }
                        maybe_cmd = rx.recv() => {
                            self.active_turn = Some(turn);
                            match maybe_cmd {
                                Some(cmd) => {
                                    if let Some(sr) = self.handle_command(cmd).await {
                                        shutdown_reply = sr;
                                        break;
                                    }
                                }
                                None => break,
                            }
                        }
                        // A job finished while this turn runs. The host queues its notice now so it
                        // is delivered at the next tool boundary; the idle wake is repeated at turn end.
                        _ = self.job_wake.notified(), if self.busy_wake_tx.is_some() => {
                            if let Some(tx) = &self.busy_wake_tx { let _ = tx.try_send(()); }
                            self.job_wake_deferred = true;
                            self.active_turn = Some(turn);
                        }
                        observation = recv_cache_observation(&mut turn.cache_observations) => {
                            if let Some(observation) = observation {
                                self.observe_cache_request(observation);
                            } else {
                                turn.cache_observations = None;
                            }
                            self.active_turn = Some(turn);
                        }
                        res = poll_inflight(&mut turn.phase) => {
                            // A terminating step may enqueue its last observation after the receive
                            // was polled. Apply it before handling the final result.
                            if let Some(mut observations) = turn.cache_observations.take() {
                                while let Ok(observation) = observations.try_recv() {
                                    self.observe_cache_request(observation);
                                }
                            }
                            self.on_inflight_completed(turn, res).await;
                        }
                    }
                }
            }
            if self.state == SessionActorState::Closed {
                break;
            }
        }

        self.shutdown_and_drain(&mut rx).await;
        // Release the store, backend, and tool runner before waking shutdown callers.
        let status = self.shutdown_status.clone();
        drop(self);
        status.send_replace(Some(Ok(())));
        if let Some(tx) = shutdown_reply {
            let _ = tx.send(());
        }
    }

    pub(super) async fn force_finish_cancelled(&mut self, mut turn: ActiveTurn) {
        match &turn.phase {
            InFlightPhase::RunningStep(h) => h.abort(),
            InFlightPhase::RunningTools(h) => h.abort(),
            InFlightPhase::ShadowConsult(_, h) => h.abort(),
            InFlightPhase::DecidingEarlyStop(h) => h.abort(),
            InFlightPhase::DiagnosingToolLoop(h) => h.abort(),
            InFlightPhase::BeforeNextStep(_) => {}
        }
        eprintln!(
            "session {} run {}: cancelled turn did not stop within {:?}; forcing it to finish",
            self.session_id, turn.run_id, CANCEL_GRACE
        );
        turn.warnings.push(EphemeralNotification::ServerWarning {
            code: "CANCEL_FORCED".into(),
            message: "cancelled turn did not stop in time and was force-finished".into(),
        });
        self.close_open_tool_calls(
            &mut turn,
            Vec::new(),
            "cancelled: the turn was force-finished after the stop grace period",
        );
        self.finish_turn(turn, RunStatus::Cancelled, None).await;
    }

    pub(super) async fn shutdown_and_drain(&mut self, rx: &mut mpsc::Receiver<ActorCommand>) {
        rx.close();
        // All persistence calls have already returned. Only Actor tasks need supervision.
        let mut phase = self.active_turn.take().map(|mut turn| {
            turn.cancel.cancel();
            let _ = self.tier_router.on_turn_finished();
            if let Some(reply) = turn.reply.take() {
                let _ = reply.send(Err(RuntimeError::ActorClosed));
            }
            turn.phase
        });
        self.pending_once_override = None;
        if let Some((queued, _)) = self.preparing.take() {
            let _ = queued.reply.send(Err(RuntimeError::ActorClosed));
        }
        while let Some(queued) = self.pending_turns.pop_front() {
            let _ = queued.reply.send(Err(RuntimeError::ActorClosed));
        }
        while let Some(rem) = rx.recv().await {
            reply_closed_to_command(rem);
        }
        self.state = SessionActorState::Closed;
        if let Some(probe) = self.cache_probe.take() {
            probe.cancel.cancel();
            // Keep the prior shutdown guarantee that a live provider finishes its
            // probe before the actor releases the backend (some RPCs only time out).
            let _ = probe.result.await;
        }
        let converge = async {
            if let Some(phase) = phase.as_mut() {
                match phase {
                    InFlightPhase::BeforeNextStep(_) => {}
                    InFlightPhase::ShadowConsult(_, h) => {
                        h.abort();
                        let _ = h.await;
                    }
                    InFlightPhase::DiagnosingToolLoop(h) => {
                        h.abort();
                        let _ = h.await;
                    }
                    InFlightPhase::DecidingEarlyStop(h) => {
                        h.abort();
                        let _ = h.await;
                    }
                    InFlightPhase::RunningStep(h) => {
                        h.abort();
                        let _ = h.await;
                    }
                    InFlightPhase::RunningTools(h) => {
                        h.abort();
                        let _ = h.await;
                    }
                }
            }
        };
        tokio::pin!(converge);
        if tokio::time::timeout(SHUTDOWN_ABORT_TIMEOUT, &mut converge).await.is_err() {
            eprintln!("session {}: aborted tasks are still running; they stay cancelled", self.session_id);
        }
    }
}
