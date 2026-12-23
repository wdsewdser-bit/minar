use super::*;

/// 会话 Actor 外部句柄（可克隆，全部通信经由单一消息通道）。
/// Cloneable handle to the single-task `SessionActor`.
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

    /// 启动新的会话 Actor 任务并返回句柄 / Spawn a new `SessionActor` task and return its handle.
    pub fn spawn<B, T>(
        config: SessionActorConfig,
        backend: Arc<B>,
        tools: Arc<T>,
    ) -> Result<Self, RuntimeError>
    where
        B: RuntimeBackend,
        T: ToolRunner,
    {
        // Initialization completes synchronously before a handle is exposed.
        // The tiny downgrade file uses path-scoped in-process and OS file locks.
        let guard = match config.downgrade_store {
            Some((store, version, clock)) => {
                CacheInvalidationGuard::with_store(version, clock, store)
            }
            None => CacheInvalidationGuard::new(),
        };
        let mut router = TierRouter::new_with_guard(config.router_config.clone(), guard)?;
        if let Some(selector) = config.initial_baseline {
            router.update_baseline(selector).map_err(RuntimeError::Rejected)?;
        }
        let (tx, rx) = mpsc::channel(64);
        let (shutdown_status_tx, shutdown_status) = watch::channel(None);
        let (
            tower_engine,
            window_messages,
            checkpoints,
            active_checkpoint,
            tx_start_checkpoint,
            next_msg_seq,
            last_file_change_cut,
            completed_turns,
            last_cache_activity_ms,
            last_canonical_input_usage,
            estimated_window_tokens,
            window_usage_source,
        ) = if let Some(reconstructed) = config.reconstructed_context {
            let max_msg_seq = reconstructed
                .window_messages
                .iter()
                .map(|m| m.seq)
                .max()
                .unwrap_or(0)
                + 1;
            let active_cp = reconstructed
                .active_checkpoint_id
                .as_ref()
                .and_then(|id| {
                    reconstructed
                        .checkpoints
                        .iter()
                        .find(|c| &c.checkpoint_id == id)
                        .cloned()
                });
            let tx_cp = reconstructed
                .tx_start_checkpoint_id
                .as_ref()
                .and_then(|id| {
                    reconstructed
                        .checkpoints
                        .iter()
                        .find(|c| &c.checkpoint_id == id)
                        .cloned()
                });
            let file_cut = active_cp
                .as_ref()
                .map(|c| c.file_change_cut)
                .or_else(|| reconstructed.checkpoints.last().map(|c| c.file_change_cut))
                .unwrap_or(0);
            let engine = config
                .context_config
                .map(|cfg| TowerEngine::from_snapshot(cfg, reconstructed.tower_state));
            let (reported, win_tokens, source) =
                if let Some(u) = reconstructed.last_canonical_input_usage.filter(|u| u.total_input_tokens > 0) {
                    (
                        Some(u),
                        u.total_input_tokens,
                        WindowUsageSource::ReportedCanonical,
                    )
                } else {
                    let est = if config.estimated_window_tokens > 0 {
                        config.estimated_window_tokens
                    } else {
                        estimate_local_window_tokens(engine.as_ref(), &reconstructed.window_messages)
                    };
                    (None, est, WindowUsageSource::LocalEstimated)
                };
            (
                engine,
                reconstructed.window_messages,
                reconstructed.checkpoints,
                active_cp,
                tx_cp,
                max_msg_seq,
                file_cut,
                reconstructed.completed_turns,
                reconstructed.last_cache_activity_ms,
                reported,
                win_tokens,
                source,
            )
        } else {
            (
                config.context_config.map(TowerEngine::new),
                Vec::new(),
                Vec::new(),
                None,
                None,
                1,
                0,
                0,
                None,
                None,
                config.estimated_window_tokens,
                WindowUsageSource::LocalEstimated,
            )
        };

        let pending_slump: bool = config.store.as_ref().map(|store| store.read_with(|c| Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM meta WHERE key=?1)", [format!("pending_slump:{}", config.session_id.as_str())], |r|r.get(0))?))).transpose()?.unwrap_or(false);
        let auto_slump_protection=config.store.as_ref().and_then(|s|s.read_with(|c|Ok(c.query_row("SELECT value_json FROM meta WHERE key=?1",[format!("auto_slump_protection:{}",config.session_id.as_str())],|r|r.get::<_,String>(0)).ok())).ok().flatten()).and_then(|s|s.parse().ok()).unwrap_or(0);
        let behavior_gate = if config.features.soft_gate {
            let gate = Arc::new(std::sync::Mutex::new(
                crate::behavior_gate::BehaviorGate::new(),
            ));
            tools.attach_behavior_gate(Some(Arc::clone(&gate)), Some(Arc::clone(&config.clock)));
            Some(gate)
        } else {
            None
        };
        let mut tower_engine = tower_engine;
        if let Some(engine) = &mut tower_engine {
            engine.set_feature_handoff_thresholds(
                config.features.handoff_soft_remind_percent,
                config.features.handoff_force_percent,
            );
        }
        if let (Some(engine), Some(schema)) = (&mut tower_engine, config.delegation_tools_schema) {
            engine.configure_delegation(schema);
        }
        if let (Some(engine), Some((layers, schema))) =
            (&mut tower_engine, config.initial_prompt_prefix)
        {
            let state = engine.state_mut();
            state.legacy_prompt_prefix = Some((state.epoch_no, layers, schema));
        }
        let mut actor = SessionActor {
            session_id: config.session_id,
            state: SessionActorState::Idle,
            features: config.features,
            behavior_gate,
            tier_router: router,
            slump_guard: SlumpGuard::new(),
            estimated_window_tokens,
            last_canonical_input_usage,
            window_usage_source,
            max_steps_per_turn: config.max_steps_per_turn,
            auto_continue_on_truncation: config.auto_continue_on_truncation,
            auto_retry_safety_block: config.auto_retry_safety_block,
            in_turn_rollover_limit: config.in_turn_rollover_limit,
            max_pending_turns: config.max_pending_turns,
            backend,
            tools,
            store: config.store,
            workspace_id: config.workspace_id,
            workspace_root: config.workspace_root,
            tower_engine,
            window_messages,
            checkpoints,
            active_checkpoint,
            tx_start_checkpoint,
            exploration_basis_checkpoint: None,
            cumulative_tx_exploration_tokens: 0,
            cumulative_tx_thinking_tokens: 0,
            last_assembled: None,
            last_file_change_cut,
            last_cache_activity_ms,
            clock: config.clock,
            shutdown_status: shutdown_status_tx,
            pending_turns: VecDeque::new(),
            safety_retry_count: 0,
            safety_switch_pending: false,
            safety_window_switched: false,
            preparing: None,
            active_turn: None,
            hot_cache_preserved: true,
            completed_turns,
            next_run_seq: config.initial_run_seq.max(1),
            next_input_seq: 1,
            next_msg_seq,
            startup_warnings_emitted: false,
            next_step_routing_mode: RoutingMode::InPlace,
            pending_once_override: None,
            tier_history: Default::default(),
            auto_slump_protection,
            pending_slump,
            cache_keeper:Default::default(), cache_request:None, pending_cache_request:None, cache_policy:None,
            cache_probe: None,
            job_wake: config.job_wake,
            idle_wake_tx: config.idle_wake_tx,
            busy_wake_tx: config.busy_wake_tx,
            job_wake_deferred: false,
        };
        if let Some((request, saved)) = actor.backend.cache_keepalive_restore(&actor.session_id) {
            if let Some(policy) = actor.backend.cache_keepalive_policy(&request) {
                let now = crate::clock_util::now(actor.clock.as_ref());
                let started_ms = saved.started_ms;
                actor.cache_keeper = crate::cache_keepalive::Keeper::restore(saved, actor.clock.as_ref(), policy.ttl_secs);
                if actor.cache_keeper.paused.is_none() { actor.last_cache_activity_ms = Some(started_ms); }
                actor.cache_keeper.set_quota_wake(actor.backend.cache_keepalive_quota_wake(&request));
                actor.cache_policy = Some(policy);
                actor.cache_request = Some((request, now));
                actor.publish_cache_status(false);
            }
        }
        tokio::spawn(actor.run_loop(rx));
        Ok(Self {
            tx,
            shutdown_status,
        })
    }

    /// 提交回合请求并返回结果接收端（不借用 `&self` 跨越等待，便于在释放全部句柄后等待收敛）。
    /// Submit a turn and return its reply channel without borrowing `&self` across `.await`.
    pub async fn submit_turn_channel(
        &self,
        request: TurnRequest,
    ) -> Result<oneshot::Receiver<Result<TurnOutcome, RuntimeError>>, RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::SubmitTurn {
                request,
                deferred: None,
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        Ok(reply_rx)
    }

    /// Reserve a FIFO position before any independent preparation.
    pub async fn admit_turn(&self, request: TurnRequest, policy: InputPolicy) -> Result<AcceptedInputChannels, RuntimeError> {
        let (command, channels) = Self::accepted_command(request, policy, DeviceId::new("local-device"));
        self.tx.send(command).await.map_err(|_| RuntimeError::ActorClosed)?;
        Ok(channels)
    }

    pub fn try_admit_turn(&self, request: TurnRequest, policy: InputPolicy, device_id: DeviceId) -> Result<AcceptedInputChannels, RuntimeError> {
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
        let (reply, received) = oneshot::channel();
        self.tx.send(ActorCommand::WithdrawQueuedInput { input_id, commit: Box::new(commit), reply })
            .await.map_err(|_| RuntimeError::ActorClosed)?;
        received.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    fn accepted_command(request: TurnRequest, policy: InputPolicy, device_id: DeviceId) -> (ActorCommand, AcceptedInputChannels) {
        let (disposition, rx) = oneshot::channel();
        let (prepare, prepared) = oneshot::channel();
        let (reply, outcome) = oneshot::channel();
        let deferred = Some(DeferredInput { policy, route: None, origin_run: None, device_id, disposition, prepared });
        (ActorCommand::SubmitTurn { request, deferred, reply }, (rx, prepare, outcome))
    }

    /// 提交一条回合消息（并发提交将由 Actor 严格按 FIFO 串行化执行）。
    /// Submit a turn; concurrent submissions are strictly serialized by the actor queue.
    pub async fn submit_turn(&self, request: TurnRequest) -> Result<TurnOutcome, RuntimeError> {
        let reply_rx = self.submit_turn_channel(request).await?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 对应 `session.update` 更新会话基准档位，不打断运行中的 `Turn`/`Once` 越级或熔断提档。
    /// Update session baseline without interrupting an active temporary override or slump escalation.
    pub async fn update_baseline(
        &self,
        selector: ModelSelector,
    ) -> Result<OverrideOutcome, RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::UpdateBaseline {
                selector,
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 通知运行时上下文已执行 `Rewind-Squash` / `Skeletal Handoff`，重置缓存守卫基线。
    /// Notify runtime that context compaction occurred, resetting cache guard baselines.
    pub async fn notify_context_compacted(&self) -> Result<(), RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::NotifyContextCompacted { reply: reply_tx })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 显式设置模型/思考越级（`Once` / `Turn` / `Pinned`）/ Apply an explicit effort override.
    pub async fn set_effort(
        &self,
        selector: ModelSelector,
    ) -> Result<OverrideOutcome, RuntimeError> {
        Self::send_effort(&self.tx, selector).await
    }

    async fn send_effort(
        tx: &mpsc::Sender<ActorCommand>,
        selector: ModelSelector,
    ) -> Result<OverrideOutcome, RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(ActorCommand::SetEffort {
                selector,
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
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
                    (Ok(selector), Some(tx)) => Self::send_effort(&tx, selector).await.map_err(|err| err.to_string()),
                    (Ok(_), None) => Err(RuntimeError::ActorClosed.to_string()),
                    (Err(err), _) => Err(err),
                };
                match result {
                    Ok(outcome) => ToolExecResult::ok_readonly(json!({
                        "ok": true, "active_tier": outcome.active.tier,
                        "active_model": outcome.active.alias.as_deref().unwrap_or(&outcome.active.model_id),
                        "active_thinking": outcome.active.thinking, "duration": outcome.duration,
                        "routing_mode": outcome.routing_mode,
                    }).to_string()),
                    Err(err) => ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly(err) },
                }
            })
        }
    }

    /// 动态更新特性开关（如开启/关闭 `enable_anti_slump`）/ Update runtime `HarnessFeatures`.
    pub async fn update_features(&self, features: HarnessFeatures) -> Result<(), RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::UpdateFeatures {
                features,
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 立即取消当前正在运行的回合（不会阻塞在流/工具等待上）；返回是否有运行中回合被取消。
    /// Cancel the active turn immediately without blocking on pending turns or tool gates.
    pub async fn cancel_active_turn(&self) -> Result<bool, RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::CancelActiveTurn { reply: reply_tx })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 仅当当前活动回合 ID 匹配 expected_run_id 时才取消，防止旧中断取消新回合。
    /// Cancel only if the active turn matches expected_run_id, preventing stale interrupts from cancelling newer turns.
    pub async fn cancel_run(&self, expected_run_id: RunId) -> Result<bool, RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::CancelRun {
                expected_run_id,
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 刷新 Actor 内部四档位绑定与模型池 / Refresh all four tier bindings and enabled pool inside the actor.
    pub async fn refresh_tier_bindings(
        &self,
        tier_bindings: Vec<harness_types::TierBindingInfo>,
        enabled_pool: Vec<harness_types::ModelPoolItem>,
    ) -> Result<(), RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::RefreshTierBindings {
                tier_bindings,
                enabled_pool,
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 手动清除指定「模型 + 通道」的跨会话降级记录 / Clear downgrade for a specific model+channel.
    pub async fn clear_capability_downgrade(
        &self,
        provider_id: ProviderId,
        model_id: impl Into<String>,
    ) -> Result<(), RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::ClearCapabilityDowngrade {
                provider_id,
                model_id: model_id.into(),
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 手动清除全部能力降级记录 / Clear all capability downgrades.
    pub async fn clear_all_capability_downgrades(&self) -> Result<(), RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::ClearAllCapabilityDowngrades { reply: reply_tx })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// Check for an idle actor under the caller's admission gate. If busy, keep a wake
    /// pending so the worker snapshots the durable queue after the actor is idle again.
    pub async fn ready_for_job_wake(&self) -> Result<bool, RuntimeError> {
        let (reply, result) = oneshot::channel();
        self.tx.send(ActorCommand::ReadyForJobWake { reply }).await.map_err(|_| RuntimeError::ActorClosed)?;
        result.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// Forget queued child reports the running turn has already read, before it ends for them.
    pub async fn drop_read_reports(&self) -> Result<(), RuntimeError> {
        let (reply, result) = oneshot::channel();
        self.tx.send(ActorCommand::DropReadReports { reply }).await.map_err(|_| RuntimeError::ActorClosed)?;
        result.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 获取当前 Actor 状态快照 / Fetch a point-in-time snapshot of the actor state.
    pub async fn snapshot(&self) -> Result<SessionActorSnapshot, RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::Snapshot { reply: reply_tx })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 执行三向回退（仅对话 / 仅文件 / 同步回退）/ Execute three-way revert (ContextOnly / FilesOnly / Both).
    pub async fn revert(&self, request: ActorRevertRequest) -> Result<RevertOutcome, RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::Revert {
                request,
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 显式执行上下文压缩或抽骨换窗（对应 session.compact）/ Explicitly execute Rewind-Squash or Skeletal Handoff.
    pub async fn compact(
        &self,
        request: ActorCompactRequest,
    ) -> Result<CompactOutcome, RuntimeError> {
        self.compact_checked(request, None).await
    }

    /// Read-only preview: a cutoff exists only if explicit squash would rewind.
    pub async fn compact_rewind_cutoff(&self, request: ActorCompactRequest, expected_seq: u64) -> Result<Option<u64>, RuntimeError> {
        let (reply, response) = oneshot::channel();
        self.tx.send(ActorCommand::CompactRewindCutoff { request, expected_seq, reply })
            .await.map_err(|_| RuntimeError::ActorClosed)?;
        response.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// Actor 串行门内检查版本 / Check the revision inside the actor serialization boundary.
    pub async fn compact_checked(&self, request: ActorCompactRequest, expected_seq: Option<u64>) -> Result<CompactOutcome, RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::Compact {
                request,
                expected_seq,
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 切换消息 / 文件切片 / 账本记录的永久 Pin 状态（对应 pin.toggle）/ Toggle permanent Pin state.
    pub async fn toggle_pin(
        &self,
        target_kind: PinTargetKind,
        target_id: impl Into<String>,
        pinned: bool,
    ) -> Result<PinToggleOutcome, RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::TogglePin {
                target_kind,
                target_id: target_id.into(),
                pinned,
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 写入或更新工作记忆账本笔记 / Upsert a ledger note entry into the skeletal tower.
    pub async fn bridge_handoff(&self, run_id: String, preview_epoch: Option<String>, migration: Option<crate::rewind::NativeHandoffCommit>) -> Result<Value, RuntimeError> {
        let (reply, rx) = oneshot::channel();
        self.tx.send(ActorCommand::BridgeHandoff { run_id, preview_epoch, migration, reply }).await.map_err(|_| RuntimeError::ActorClosed)?;
        rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    pub async fn record_note(&self, note: LedgerNoteEntry) -> Result<(), RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::RecordNote {
                note,
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 登记或更新热文件工作集摘要 / Upsert a hot file workset entry into the skeletal tower.
    pub async fn upsert_hot_file(&self, file: HotFileEntry) -> Result<(), RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::UpsertHotFile {
                file,
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 读取当前上下文窗口、记忆塔与检查点的只读快照 / Read point-in-time context & tower snapshot.
    pub async fn context_snapshot(&self) -> Result<ContextStateSnapshot, RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::ContextSnapshot { reply: reply_tx })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 按当前会话窗口拼装一次 15k 四层三明治请求（便于校验前缀缓存稳定与预算）/ Assemble current 15k sandwich context.
    pub async fn assemble_current_context(
        &self,
        prefetched_slices: Vec<PrefetchedSlice>,
        user_steer_notes: Vec<String>,
    ) -> Result<AssembledContext, RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::AssembleCurrentContext {
                prefetched_slices,
                user_steer_notes,
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 从 Store 事件流重建并覆盖会话内存上下文与记忆塔状态 / Reconstruct live context state from Store events.
    pub async fn restore_from_store_events(&self) -> Result<ContextStateSnapshot, RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::RestoreFromStoreEvents { reply: reply_tx })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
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
            status
                .changed()
                .await
                .map_err(|_| RuntimeError::ActorClosed)?;
        }
    }
}

