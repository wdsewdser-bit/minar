//! The outside of a session actor: starting it and sending it commands.

use super::*;

/// Sends commands to one session actor. Clones talk to the same actor, which ends with the last of them.
#[derive(Clone)]
pub struct SessionActorHandle {
    pub(super) tx: mpsc::Sender<ActorCommand>,
    shutdown_status: watch::Receiver<Option<Result<(), RuntimeError>>>,
}

#[derive(Clone)]
pub struct WeakSessionActorHandle {
    tx: mpsc::WeakSender<ActorCommand>,
    shutdown_status: watch::Receiver<Option<Result<(), RuntimeError>>>,
}

impl WeakSessionActorHandle {
    pub fn upgrade(&self) -> Option<SessionActorHandle> {
        Some(SessionActorHandle { tx: self.tx.upgrade()?, shutdown_status: self.shutdown_status.clone() })
    }
}

impl SessionActorHandle {
    pub fn downgrade(&self) -> WeakSessionActorHandle {
        WeakSessionActorHandle { tx: self.tx.downgrade(), shutdown_status: self.shutdown_status.clone() }
    }

    /// 执行体已经退出，之后的命令都只会得到 ActorClosed / The actor has ended; every later command fails with ActorClosed.
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    /// Loads the session and starts its actor task.
    pub fn spawn<B, T>(config: SessionActorConfig, backend: Arc<B>, tools: Arc<T>) -> Result<Self, RuntimeError>
    where
        B: RuntimeBackend,
        T: ToolRunner,
    {
        let (tx, commands) = mpsc::channel(64);
        let (shutdown_status_tx, shutdown_status) = watch::channel(None);
        let actor = SessionActor::new(config, backend, tools, shutdown_status_tx)?;
        tokio::spawn(actor.run_loop(commands));
        Ok(Self { tx, shutdown_status })
    }

    async fn request<R>(&self, command: impl FnOnce(Reply<R>) -> ActorCommand) -> Result<R, RuntimeError> {
        request(&self.tx, command).await
    }

    /// Queues a turn and returns where its outcome will arrive, without borrowing the handle meanwhile.
    pub async fn submit_turn_channel(&self, turn: TurnRequest) -> Result<TurnReply, RuntimeError> {
        let (reply, outcome) = oneshot::channel();
        let command = ActorCommand::SubmitTurn { request: turn, deferred: None, reply };
        self.tx.send(command).await.map_err(|_| RuntimeError::ActorClosed)?;
        Ok(outcome)
    }

    /// Reserve a FIFO position before any independent preparation.
    pub async fn admit_turn(
        &self,
        request: TurnRequest,
        policy: InputPolicy,
    ) -> Result<AcceptedInputChannels, RuntimeError> {
        let (command, channels) = Self::accepted_command(request, policy, DeviceId::new("local-device"));
        self.tx.send(command).await.map_err(|_| RuntimeError::ActorClosed)?;
        Ok(channels)
    }

    pub fn try_admit_turn(
        &self,
        request: TurnRequest,
        policy: InputPolicy,
        device_id: DeviceId,
    ) -> Result<AcceptedInputChannels, RuntimeError> {
        let (command, channels) = Self::accepted_command(request, policy, device_id);
        self.tx.try_send(command).map_err(|error| match error {
            mpsc::error::TrySendError::Closed(_) => RuntimeError::ActorClosed,
            mpsc::error::TrySendError::Full(_) => RuntimeError::QueueFull { capacity: self.tx.max_capacity() },
        })?;
        Ok(channels)
    }

    /// Withdraw an input still in this actor's FIFO. The durable fence runs before
    /// removal, while this actor alone owns it; prepared or step-selected inputs
    /// cannot be withdrawn through this boundary.
    pub async fn withdraw_queued_input(
        &self,
        input_id: InputId,
        commit: impl FnOnce(&MessageId) -> Result<bool, RuntimeError> + Send + 'static,
    ) -> Result<bool, RuntimeError> {
        let commit = Box::new(commit);
        self.request(|reply| ActorCommand::WithdrawQueuedInput { input_id, commit, reply }).await
    }

    fn accepted_command(
        request: TurnRequest,
        policy: InputPolicy,
        device_id: DeviceId,
    ) -> (ActorCommand, AcceptedInputChannels) {
        let (disposition, rx) = oneshot::channel();
        let (prepare, prepared) = oneshot::channel();
        let (reply, outcome) = oneshot::channel();
        let deferred = Some(DeferredInput { policy, route: None, origin_run: None, device_id, disposition, prepared });
        (ActorCommand::SubmitTurn { request, deferred, reply }, (rx, prepare, outcome))
    }

    /// Runs one turn. Turns of one session never overlap; they run in the order of submission.
    pub async fn submit_turn(&self, request: TurnRequest) -> Result<TurnOutcome, RuntimeError> {
        let outcome = self.submit_turn_channel(request).await?;
        outcome.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// Changes the tier or model the session returns to. An active override stays in effect.
    pub async fn update_baseline(&self, selector: ModelSelector) -> Result<OverrideOutcome, RuntimeError> {
        self.request(|reply| ActorCommand::UpdateBaseline { selector, reply }).await
    }

    /// Overrides model or thinking for one step, one turn, or until further notice.
    pub async fn set_effort(&self, selector: ModelSelector) -> Result<OverrideOutcome, RuntimeError> {
        set_effort(&self.tx, selector).await
    }

    /// Bridge tools set effort through the actor mailbox without keeping the actor alive.
    pub fn bridge_effort_handler(&self) -> impl Fn(Value) -> BoxFuture<ToolExecResult> + Send + Sync + 'static {
        let tx = self.tx.downgrade();
        move |mut input| {
            let tx = tx.clone();
            Box::pin(async move {
                // A bridge cannot change the already-running provider request. By default,
                // apply the tool's override once, to the next model request.
                if let Some(arguments) = input.as_object_mut() {
                    if arguments.get("duration").is_none_or(Value::is_null) {
                        arguments.insert("duration".to_owned(), json!("once"));
                    }
                }
                let result = match (parse_effort_selector(&input), tx.upgrade()) {
                    (Ok(selector), Some(tx)) => set_effort(&tx, selector).await.map_err(|err| err.to_string()),
                    (Ok(_), None) => Err(RuntimeError::ActorClosed.to_string()),
                    (Err(err), _) => Err(err),
                };
                match result {
                    Ok(outcome) => ToolExecResult::ok_readonly(
                        json!({
                            "ok": true, "active_tier": outcome.active.tier,
                            "active_model": outcome.active.alias.as_deref().unwrap_or(&outcome.active.model_id),
                            "active_thinking": outcome.active.thinking, "duration": outcome.duration,
                            "routing_mode": outcome.routing_mode,
                        })
                        .to_string(),
                    ),
                    Err(err) => ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly(err) },
                }
            })
        }
    }

    pub async fn update_features(&self, features: HarnessFeatures) -> Result<(), RuntimeError> {
        self.request(|reply| ActorCommand::UpdateFeatures { features, reply }).await
    }

    /// Cancels the running turn at once, whatever it waits for. Returns whether one was running.
    pub async fn cancel_active_turn(&self) -> Result<bool, RuntimeError> {
        self.request(|reply| ActorCommand::CancelActiveTurn { reply }).await
    }

    /// Cancels only this run, so that a late interrupt does not hit the next turn.
    pub async fn cancel_run(&self, expected_run_id: RunId) -> Result<bool, RuntimeError> {
        self.request(|reply| ActorCommand::CancelRun { expected_run_id, reply }).await
    }

    /// Replaces the models of the four tiers and the pool of enabled models.
    pub async fn refresh_tier_bindings(
        &self,
        tier_bindings: Vec<harness_types::TierBindingInfo>,
        enabled_pool: Vec<harness_types::ModelPoolItem>,
    ) -> Result<(), RuntimeError> {
        self.request(|reply| ActorCommand::RefreshTierBindings { tier_bindings, enabled_pool, reply }).await
    }

    /// Check for an idle actor under the caller's admission gate. If busy, keep a wake
    /// pending so the worker snapshots the durable queue after the actor is idle again.
    pub async fn ready_for_job_wake(&self) -> Result<bool, RuntimeError> {
        self.request(|reply| ActorCommand::ReadyForJobWake { reply }).await
    }

    /// Forget queued child reports the running turn has already read, before it ends for them.
    pub async fn drop_read_reports(&self) -> Result<(), RuntimeError> {
        self.request(|reply| ActorCommand::DropReadReports { reply }).await
    }

    pub async fn snapshot(&self) -> Result<SessionActorSnapshot, RuntimeError> {
        self.request(|reply| ActorCommand::Snapshot { reply }).await
    }

    /// Takes back the conversation, the files, or both.
    pub async fn revert(&self, request: ActorRevertRequest) -> Result<RevertOutcome, RuntimeError> {
        self.request(|reply| ActorCommand::Revert { request, reply }).await
    }

    /// Shrinks the context window on demand: undoes exploration or moves to a new window.
    pub async fn compact(&self, request: ActorCompactRequest) -> Result<CompactOutcome, RuntimeError> {
        self.compact_checked(request, None).await
    }

    /// Read-only preview: a cutoff exists only if explicit squash would rewind.
    pub async fn compact_rewind_cutoff(
        &self,
        request: ActorCompactRequest,
        expected_seq: u64,
    ) -> Result<Option<u64>, RuntimeError> {
        self.request(|reply| ActorCommand::CompactRewindCutoff { request, expected_seq, reply }).await
    }

    /// Like `compact`, unless the session has moved on since `expected_seq`. The actor checks that itself, so
    /// nothing can come in between.
    pub async fn compact_checked(
        &self,
        request: ActorCompactRequest,
        expected_seq: Option<u64>,
    ) -> Result<CompactOutcome, RuntimeError> {
        self.request(|reply| ActorCommand::Compact { request, expected_seq, reply }).await
    }

    /// Pins a message, a file excerpt or a note, so that it survives every new window.
    pub async fn toggle_pin(
        &self,
        target_kind: PinTargetKind,
        target_id: impl Into<String>,
        pinned: bool,
    ) -> Result<PinToggleOutcome, RuntimeError> {
        let target_id = target_id.into();
        self.request(|reply| ActorCommand::TogglePin { target_kind, target_id, pinned, reply }).await
    }

    /// Moves a running native session to a new window.
    pub async fn bridge_handoff(
        &self,
        run_id: String,
        preview_epoch: Option<String>,
        migration: Option<crate::rewind::NativeHandoffCommit>,
    ) -> Result<Value, RuntimeError> {
        self.request(|reply| ActorCommand::BridgeHandoff { run_id, preview_epoch, migration, reply }).await
    }

    /// Adds a note to the tower or replaces the one with the same id.
    pub async fn record_note(&self, note: LedgerNoteEntry) -> Result<(), RuntimeError> {
        self.request(|reply| ActorCommand::RecordNote { note, reply }).await
    }

    pub async fn context_snapshot(&self) -> Result<ContextStateSnapshot, RuntimeError> {
        self.request(|reply| ActorCommand::ContextSnapshot { reply }).await
    }

    /// Close admission, cancel the turn, abort step/tool tasks and wait up to the
    /// deadline. Timeout only logs a warning; tools own process-tree termination
    /// via the cancellation token. Persistence is always synchronous.
    pub async fn shutdown(&self) -> Result<(), RuntimeError> {
        let (reply, _ignored) = oneshot::channel();
        let mut status = self.shutdown_status.clone();
        let _ = self.tx.send(ActorCommand::Shutdown { reply }).await;
        loop {
            if let Some(result) = status.borrow().clone() {
                return result;
            }
            status.changed().await.map_err(|_| RuntimeError::ActorClosed)?;
        }
    }
}

/// Sends one command and waits for its reply.
pub(super) async fn request<R>(
    tx: &mpsc::Sender<ActorCommand>,
    command: impl FnOnce(Reply<R>) -> ActorCommand,
) -> Result<R, RuntimeError> {
    let (reply, result) = oneshot::channel();
    tx.send(command(reply)).await.map_err(|_| RuntimeError::ActorClosed)?;
    result.await.map_err(|_| RuntimeError::ActorClosed)?
}

async fn set_effort(tx: &mpsc::Sender<ActorCommand>, selector: ModelSelector) -> Result<OverrideOutcome, RuntimeError> {
    request(tx, |reply| ActorCommand::SetEffort { selector, reply }).await
}
