//! Turn submission, prefetch orchestration, execution, and interruption.

use super::persistence::lookup_dedupe_async;
use super::*;
use crate::prefetch_outcome::{ObservedRead, TurnObservations};
use serde::{Deserialize, Serialize};

/// Captured at preparation, not reloaded from possibly edited settings at the end of the turn.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct UserEpilogue {
    input_id: String,
    features: HarnessFeatures,
    prefetch_mode: String,
    slices: Vec<harness_types::PrefetchedSlice>,
    agent: Option<harness_runtime::prefetch::PrefetchAgentMeta>,
}

impl UserEpilogue {
    fn tracks_observations(&self) -> bool {
        !self.slices.is_empty() || self.agent.is_some()
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct HotUserEpilogue {
    user: UserEpilogue,
    // Raw observations, not a computed verdict: post-GO calls can still change the outcome.
    reads: Vec<ObservedRead>,
    tool_inputs: Vec<String>,
}

// Local drain diagnostics are not part of the transferable supervisor recipe.
pub(super) struct TrackedUserTurn {
    user: Arc<UserEpilogue>,
    waiting_for: &'static str,
}

const ACTOR_REPLY: &str = "actor_reply";

struct UserSupervisorGuard<'a>(&'a RuntimeService, (String, String));
impl UserSupervisorGuard<'_> {
    fn waiting_for(&self, stage: &'static str) {
        if let Some(turn) = self.0.hot_user_turns.lock().expect("hot supervisors").get_mut(&self.1) {
            turn.waiting_for = stage;
        }
    }
}
impl Drop for UserSupervisorGuard<'_> {
    fn drop(&mut self) {
        self.0.hot_user_turns.lock().expect("hot supervisors").remove(&self.1);
    }
}

// 预取期间的已接收输入也阻止回退，Drop 在所有失败路径归还计数。
// Accepted inputs awaiting prefetch also block rewinds; Drop releases every failure path.
pub(super) struct PendingSubmission {
    counts: Arc<Mutex<HashMap<String, usize>>>,
    sid: String,
}
impl PendingSubmission {
    pub(super) fn new(counts: Arc<Mutex<HashMap<String, usize>>>, sid: String) -> Self {
        *counts.lock().expect("pending").entry(sid.clone()).or_default() += 1;
        Self { counts, sid }
    }
}

pub(super) fn format_utc_iso_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let hour = sod / 3600;
    let min = (sod % 3600) / 60;
    let sec = sod % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

impl Drop for PendingSubmission {
    fn drop(&mut self) {
        let mut counts = self.counts.lock().expect("pending");
        if let Some(n) = counts.get_mut(&self.sid) {
            *n -= 1;
            if *n == 0 {
                counts.remove(&self.sid);
            }
        }
    }
}

impl RuntimeService {
    /// Wait (bounded, no polling) for an in-progress hot drain to end. Never call while holding
    /// update_gate. Err means the drain outlasted the bound or the switch is still pending.
    pub(crate) async fn wait_hot_drain(&self) -> Result<()> {
        // Under an ingress permit, waiting would stall `HotWriteGate::close()` (the drain waits for
        // this very permit). Fail fast; the client retries after the drain.
        if self.hot_drain.load(Ordering::Acquire) && crate::HOLDS_HOT_PERMIT.try_with(|held| *held).unwrap_or(false) {
            return Err(Error::rpc(-32006, "HOT_DEPLOY_DRAINING"));
        }
        let limit = Duration::from_millis(self.hot_drain_wait_ms.load(Ordering::Relaxed));
        let wait = async {
            loop {
                let notified = self.hot_drain_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !self.hot_drain.load(Ordering::Acquire) {
                    return;
                }
                notified.await;
            }
        };
        tokio::time::timeout(limit, wait).await.map_err(|_| Error::rpc(-32006, "HOT_DEPLOY_DRAINING"))
    }

    /// Return the per-session serialization mutex.
    pub(crate) fn session_gate(&self, session_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(self.session_gates.lock().expect("session_gates").entry(session_id.to_owned()).or_default())
    }

    /// Take the per-session gate only when no hot drain is active; waits outside the lock and re-checks after.
    pub(crate) async fn lock_session_gate_undrained(
        &self,
        session_id: &str,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>> {
        let gate = self.session_gate(session_id);
        loop {
            self.wait_hot_drain().await?;
            let guard = gate.clone().lock_owned().await;
            if !self.hot_drain.load(Ordering::Acquire) {
                return Ok(guard);
            }
            drop(guard);
        }
    }

    /// Take update_gate only when no drain is active; waits outside the lock and re-checks after.
    #[allow(dead_code)]
    pub(crate) async fn lock_gate_undrained(&self) -> Result<tokio::sync::OwnedMutexGuard<()>> {
        loop {
            self.wait_hot_drain().await?;
            let guard = self.update_gate.clone().lock_owned().await;
            if !self.hot_drain.load(Ordering::Acquire) {
                return Ok(guard);
            }
            drop(guard);
        }
    }

    pub async fn turn_send(&self, device: &Device, params: Value) -> Result<Value> {
        self.wait_hot_drain().await?;
        let cmd = parse_idempotent_command(device, "turn.send", &params)?;

        let session_id = params.get("session_id").and_then(Value::as_str).ok_or_else(Error::invalid)?.to_owned();
        self.reject_while_rewinding(&session_id)?;
        let service = self.clone();
        let sid = session_id.clone();
        let (
            blocks,
            attachments,
            handle,
            display_blocks,
            user_text,
            skip_prefetch,
            delivery,
            tier_ov,
            model_ov,
            thinking_ov,
        ) = crate::blocking(move || {
            // 已归档会话不接收新输入，也不为它启动执行体；取消归档由用户显式操作。
            // An archived session takes no new input and gets no actor; unarchiving stays an explicit user action.
            if sessions::is_archived(&service.store, &sid)? {
                return Err(Error::rpc(-32019, "SESSION_ARCHIVED"));
            }
            let (blocks, attachments) = crate::attachments::resolve(&service.store, &sid, &params, auth::now_ms())?;
            let display_blocks: Vec<Block> = serde_json::from_value(params["content"].clone())?;
            let user_text = crate::attachments::plain_text(&display_blocks);
            let skip_prefetch = params.get("skip_prefetch").and_then(Value::as_bool).unwrap_or(false);
            let delivery = params.get("delivery").and_then(Value::as_str).unwrap_or("queue").to_owned();
            if !matches!(delivery.as_str(), "queue" | "steer") {
                return Err(Error::invalid());
            }

            let tier_ov = params.get("tier_override").and_then(Value::as_str).map(parse_tier).transpose()?;
            let model_ov = params.get("model_override").and_then(Value::as_str).map(str::to_owned);
            let thinking_ov =
                params.get("thinking_override").and_then(Value::as_str).map(parse_thinking).transpose()?;
            if sessions::is_api_child(&service.store, &sid)? {
                return Err(Error::rpc(-32602, "PRIVATE_SUBAGENT_SESSION"));
            }
            let handle = service.ensure_session(&sid)?;
            Ok((
                blocks,
                attachments,
                handle,
                display_blocks,
                user_text,
                skip_prefetch,
                delivery,
                tier_ov,
                model_ov,
                thinking_ov,
            ))
        })
        .await?;
        // Validate provider and attachment compatibility BEFORE acquiring the per-session
        // admission gate so async provider probes never hold any gate lock or stall other sessions.
        if let Some(replayed) = lookup_dedupe_async(&self.store, &cmd).await? {
            return Ok(replayed);
        }
        self.reject_while_rewinding(&session_id)?;
        self.validate_selected_provider(&handle, &session_id, tier_ov, model_ov.as_deref()).await?;
        let attachment_delivery =
            crate::attachments::validate_model(self, &handle, &session_id, tier_ov, model_ov.as_deref(), &blocks)
                .await?;
        let update_guard = self.lock_session_gate_undrained(&session_id).await?;
        if let Some(replayed) = lookup_dedupe_async(&self.store, &cmd).await? {
            return Ok(replayed);
        }
        self.reject_while_rewinding(&session_id)?;

        let service = self.clone();
        let device = device.clone();
        crate::blocking(move || {
            // Keep the gate and admission together with the durable write even if the socket closes.
            let _update_guard = update_guard;
            let input_id = format!("inp_{}", auth::random_secret()?);
            let now = auth::now_ms();
            let content_ref = service.store.put_blob(&serde_json::to_vec(&blocks)?, "application/json")?;
            let display_content_ref =
                service.store.put_blob(&serde_json::to_vec(&display_blocks)?, "application/json")?;
            let attachment_ids: Vec<String> = attachments.iter().map(|a| a.id.clone()).collect();
            let evt_id = format!("evt_{}", auth::random_secret()?);
            let user_msg_id = format!("umsg_{}", auth::random_secret()?);

            // 在单写事务中写入 input.enqueued、user message 与 command_dedupe（含完整 acceptance）
            // Commit input.enqueued, user message row, and full acceptance in command_dedupe atomically.
            let sid_tx = session_id.clone();
            let inp_tx = input_id.clone();
            let dev_tx = device.id.clone();
            let auto_title_text = user_text.clone();
            let title_evt_id = format!("evt_{}", auth::random_secret()?);
            let override_sel = if tier_ov.is_some() || model_ov.is_some() || thinking_ov.is_some() {
                Some(harness_types::ModelSelector {
                    tier: tier_ov,
                    explicit_model: model_ov,
                    thinking: thinking_ov,
                    duration: harness_types::OverrideDuration::Turn,
                })
            } else {
                None
            };
            let cancelable_before_dispatch = delivery == "queue"
                && override_sel.is_none()
                && attachments.is_empty()
                && !user_text.trim().is_empty()
                && display_blocks.iter().all(|block| matches!(block, Block::Text { .. }));
            let payload_str = serde_json::to_string(&json!({
                "input_id": inp_tx,
                "message_id": user_msg_id,
                "command_id": cmd.command_id.as_str(),
                "text": user_text.chars().take(4000).collect::<String>(),
                "content_deferred": user_text.chars().count()>4000,
                "content_ref": content_ref,
                "model_content_ref": content_ref,
                "display_content_ref": display_content_ref,
                "requested_delivery": delivery,
                "cancelable_before_dispatch": cancelable_before_dispatch,
                "admission_version": 1,
                "skip_prefetch": skip_prefetch,
                "override_selector": override_sel,
                "device_id": dev_tx,
                "attachments": attachments,
                "attachment_delivery": attachment_delivery,
            }))?;
            let body_hash = content_ref.blake3.clone();
            let display_body_hash = display_content_ref.blake3;
            let accepted_message_id = harness_types::MessageId::new(&user_msg_id);
            let u_summary: String = user_text.chars().take(160).collect();
            let cmd_clone = cmd.clone();

            let (acceptance, was_replayed) = service.dispatcher.commit(move |store| {
                store
                    .write_with(move |tx, _| {
                        if let Some(prev) = query_dedupe_in_tx!(tx, &cmd_clone)? {
                            return Ok((prev, true));
                        }
                        harness_store::attachments::claim_in_tx(tx, &sid_tx, &attachment_ids)?;
                        let current_seq: i64 =
                            tx.query_row("SELECT last_seq FROM stream WHERE id = ?1", [&sid_tx], |r| r.get(0))?;
                        let next_seq = current_seq + 1;
                        tx.execute("UPDATE stream SET last_seq = ?1 WHERE id = ?2", (next_seq, &sid_tx))?;
                        tx.execute(
                            "INSERT INTO event (
                                event_id, stream_id, seq, type, event_version, at_ms, payload_json
                             ) VALUES (?1, ?2, ?3, 'input.enqueued', 1, ?4, ?5)",
                            (&evt_id, &sid_tx, next_seq, now, &payload_str),
                        )?;
                        let gseq = tx.last_insert_rowid() as u64;
                        tx.execute(
                            "INSERT INTO event_blob(event_id,blob_hash,purpose) VALUES
                             (?1,?2,'input_model_content'), (?1,?3,'input_display_content')",
                            (&evt_id, &body_hash, &display_body_hash),
                        )?;
                        tx.execute(
                            "INSERT INTO message (
                                id, session_id, run_id, role, finalized_seq, body_hash,
                                skeletal_summary, is_pinned, complete, source_event_id
                             ) VALUES (?1, ?2, NULL, 'user', ?3, ?4, ?5, 0, 1, ?6)",
                            (&user_msg_id, &sid_tx, next_seq, &body_hash, &u_summary, &evt_id),
                        )?;
                        // 首条用户消息把占位标题固化为规范标题；标题只由服务端决定。
                        // The first user message replaces a placeholder title; only the server decides titles.
                        let prev_title: String =
                            tx.query_row("SELECT title FROM session WHERE id=?1", [&sid_tx], |r| r.get(0))?;
                        let auto_title = if is_placeholder_session_title(&prev_title) {
                            derive_session_title(&auto_title_text)
                        } else {
                            None
                        };
                        let mut final_seq = next_seq;
                        if let Some(title) = auto_title {
                            final_seq = next_seq + 1;
                            tx.execute(
                                "UPDATE session SET title=?1, updated_at_ms=?2 WHERE id=?3",
                                (&title, now, &sid_tx),
                            )?;
                            tx.execute("UPDATE stream SET last_seq=?1 WHERE id=?2", (final_seq, &sid_tx))?;
                            let payload = serde_json::to_string(&json!({
                                "session_id": sid_tx,
                                "patch": { "title": title },
                                "revision_reason": "first_user_message",
                            }))?;
                            tx.execute(
                                "INSERT INTO event (
                                    event_id, stream_id, seq, type, event_version, at_ms, payload_json
                                 ) VALUES (?1, ?2, ?3, 'session.changed', 1, ?4, ?5)",
                                (&title_evt_id, &sid_tx, final_seq, now, &payload),
                            )?;
                        }
                        let acc = json!({
                            "input_id": inp_tx,
                            "seq": final_seq.to_string(),
                            "status": "queued",
                            "effective_at": "next_turn",
                        });
                        let acc_str = serde_json::to_string(&acc)?;
                        insert_dedupe_in_tx!(tx, &cmd_clone, gseq, &acc_str)?;
                        Ok((acc, false))
                    })
                    .map_err(Error::from)
            })?;

            if !was_replayed {
                let mut request = TurnRequest::new(crate::attachments::plain_text(&blocks))
                    .with_input_id(input_id.clone())
                    .with_content(blocks);
                request.accepted_message_id = Some(accepted_message_id);
                request.override_selector = override_sel;
                let policy = if delivery == "steer" {
                    harness_runtime::InputPolicy::Steer
                } else if request.override_selector.is_none() && attachments.is_empty() {
                    harness_runtime::InputPolicy::Queue
                } else {
                    harness_runtime::InputPolicy::NextTurn
                };
                if let Err(error) = service.schedule_accepted_input(
                    &session_id,
                    handle,
                    request,
                    policy,
                    DeviceId::new(&device.id),
                    skip_prefetch,
                ) {
                    append_observed_event(
                        &service.dispatcher,
                        &session_id,
                        "input.cancelled",
                        None,
                        json!({"input_id":input_id,"reason":error.to_string()}),
                        None,
                        auth::now_ms(),
                    );
                }
            }

            service.registry.agy_mcp.wake_jobs(&session_id);
            Ok(acceptance)
        })
        .await
    }

    pub(super) fn schedule_accepted_input(
        &self,
        session_id: &str,
        handle: SessionActorHandle,
        request: TurnRequest,
        policy: harness_runtime::InputPolicy,
        device_id: DeviceId,
        skip_prefetch: bool,
    ) -> Result<()> {
        use harness_runtime::InputDisposition;
        let (workspace_id, workspace_root, prefetch_observations, session_tool_runner) = {
            let map = self.sessions.lock().expect("sessions");
            let st = map.get(session_id).ok_or_else(Error::not_found)?;
            (
                st.workspace_id.clone(),
                st.workspace_root.clone(),
                st.observations.clone(),
                Arc::clone(&st.session_tool_runner),
            )
        };
        let inp_id = request.input_id.clone().ok_or_else(Error::invalid)?;
        let accepted_message_id = request.accepted_message_id.clone().ok_or_else(Error::invalid)?;
        let blocks = request.user_content.clone();
        let user_text = request.user_input.clone();
        let override_sel = request.override_selector.clone();
        let dispatcher = self.dispatcher.clone();
        let store = self.store.clone();
        let registry = Arc::clone(&self.registry);
        let tier_cfg = self.load_tier_config(session_id, Tier::Med, Some(&workspace_id))?;
        let price_tier_config = override_sel
            .as_ref()
            .and_then(|sel| sel.tier)
            .map(|tier| self.load_tier_config(session_id, tier, Some(&workspace_id)))
            .transpose()?;
        let sid = session_id.to_owned();
        let features = self.load_features("session", session_id)?;
        let prefetch_slots = Arc::clone(&self.prefetch_slots);
        let pending = PendingSubmission::new(Arc::clone(&self.pending_submissions), sid.clone());
        // The caller serializes admission (update_gate or startup), not network preparation.
        let channels = handle.try_admit_turn(request, policy, device_id);
        let service = self.clone();
        tokio::spawn(async move {
            let (disposition, prepared, reply_rx) = match channels {
                Ok(channels) => channels,
                Err(error) => {
                    append_observed_event(
                        &dispatcher,
                        &sid,
                        "input.cancelled",
                        None,
                        json!({"input_id":inp_id,"reason":error.to_string()}),
                        None,
                        auth::now_ms(),
                    );
                    return;
                }
            };
            match disposition.await {
                Ok(InputDisposition::Prepare) => {}
                Ok(InputDisposition::Injected | InputDisposition::Uncertain) => return,
                Err(_) => {
                    let reason = match reply_rx.await {
                        Ok(Err(RuntimeError::ActorClosed)) | Err(_) => return, // durable pending survives host shutdown
                        Ok(Err(error)) => error.to_string(),
                        Ok(Ok(_)) => return,
                    };
                    append_observed_event(
                        &dispatcher,
                        &sid,
                        "input.cancelled",
                        None,
                        json!({"input_id":inp_id,"reason":reason}),
                        None,
                        auth::now_ms(),
                    );
                    return;
                }
            }
            // 1. 真实预取决策与上下文采集（热文件、账本、近期消息）
            // 1. Real prefetch decision with workspace hot files, ledger notes, and recent turns.
            let snapshot = match handle.snapshot().await {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    drop(prepared);
                    append_observed_event(
                        &dispatcher,
                        &sid,
                        "input.cancelled",
                        None,
                        json!({"input_id":inp_id,"reason":error.to_string()}),
                        None,
                        auth::now_ms(),
                    );
                    return;
                }
            };
            let mut main_price_key = format!("{}/{}", snapshot.active.provider_id, snapshot.active.model_id);
            if let Some(sel) = &override_sel {
                if let Some(model) = &sel.explicit_model {
                    main_price_key = if model.contains('/') { model.clone() } else { String::new() };
                } else if sel.tier.is_some() {
                    if let Ok(r) = TierRouter::new(price_tier_config.unwrap_or_else(|| tier_cfg.clone())) {
                        main_price_key = format!("{}/{}", r.active().provider_id, r.active().model_id);
                    }
                }
            }
            let pf_total_start = std::time::Instant::now();
            let clock = registry.clock.as_ref();
            let manual_start = clock.is_manual().then(|| harness_runtime::clock_util::now(clock));
            let pre_turn_elapsed = || match manual_start {
                Some(start) => harness_runtime::clock_util::elapsed(clock, start),
                None => pf_total_start.elapsed(),
            };
            let timings = Arc::new(Mutex::new(PrefetchStageTimings {
                input_id: inp_id.clone(),
                main_model: main_price_key,
                ..Default::default()
            }));
            let decision_config = registry.decision.config();
            let decision_model = Arc::new(ProviderPrefetchModel {
                registry: Arc::clone(&registry),
                session_id: sid.clone(),
                workspace_root: workspace_root.clone(),
                timings: Arc::clone(&timings),
                tool_runner: Some(Arc::clone(&session_tool_runner)),
            });
            let prefetcher = SmartSlicePrefetcher::new(decision_model.clone(), Arc::new(NoopPrefetchEvents))
                .with_clock(Arc::clone(&registry.clock));
            let touched_snapshot = session_tool_runner.touched_files_snapshot();
            let collect_start = std::time::Instant::now();
            let store_bg = store.clone();
            let sid_bg = sid.clone();
            let inp_bg = inp_id.clone();
            let reg_bg = Arc::clone(&registry);
            let need_tail = decision_config.auto_tier || decision_config.auto_tier_shadow;
            let collect_history = features.enable_prefetch && !skip_prefetch;
            // The actor window is authoritative after revert, squash and handoff. The message
            // table also contains discarded history and the newly enqueued (unprepared) input.
            let window = if need_tail || collect_history {
                handle.context_snapshot().await.ok().map(|ctx| ctx.window_messages).unwrap_or_default()
            } else {
                Vec::new()
            };
            let tail = if need_tail { auto_selection::assistant_tail(&window) } else { String::new() };
            let recent_turns =
                if collect_history { prefetch_context::prefetch_recent_turns(&window) } else { Vec::new() };
            drop(window);
            let ((hot_files, ledger_text, recent_turns, recent_tool_outputs, collect_fs_ms, collect_db_ms), prep_res) = tokio::join!(
                collect_prefetch_bounded(
                    &features,
                    skip_prefetch,
                    store.clone(),
                    sid.clone(),
                    workspace_root.clone(),
                    touched_snapshot,
                    harness_runtime::prefetch_precise::has_explicit_request(&user_text),
                    recent_turns,
                    prefetch_slots,
                ),
                tokio::task::spawn_blocking(move || {
                    let sel = auto_selection::load(&store_bg, &sid_bg);
                    let auto_off = reg_bg.check_prefetch_auto_off(&sid_bg, Some(&inp_bg));
                    let reminder = ledger_nudge::reminder(&store_bg, &sid_bg, true).unwrap_or_else(|error| {
                        eprintln!("ledger reminder unavailable: {error}");
                        None
                    });
                    (sel, auto_off, reminder)
                })
            );
            let (loaded_sel, auto_off, ledger_reminder) = prep_res.unwrap_or_default();
            let selection = loaded_sel.unwrap_or_else(|| {
                harness_types::auto_tier::AutoSelection::manual(snapshot.active.tier, snapshot.active.thinking)
            });
            let selection_enabled = decision_config.auto_tier
                && selection.enabled(decision_config.auto_tier_mode)
                && override_sel.is_none();
            let shadow = decision_config.auto_tier_shadow && !selection_enabled;
            let auto_mode = (selection_enabled || shadow).then_some(decision_config.auto_tier_mode);
            let collect_total_ms = collect_start.elapsed().as_millis() as u64;
            {
                let mut t = timings.lock().expect("timings");
                t.auto_mode = auto_mode;
                t.auto_off_checked = true;
                if auto_off.is_some() {
                    t.skip_decision_reason = Some("net_negative_auto_off".into());
                }
                t.collect_fs_ms = collect_fs_ms;
                t.collect_db_ms = collect_db_ms;
                t.collect_total_ms = collect_total_ms;
            }
            // Exactly one logical pre-turn API call. It runs even for first turns, skip_prefetch,
            // disabled prefetch; manual selection adds no question unless shadow mode is enabled.
            if auto_mode.is_some() {
                let decision_text = harness_types::auto_tier::decision_input(
                    snapshot.active.tier,
                    snapshot.active.thinking,
                    &user_text,
                    &tail,
                );
                let prompt = PrefetchPrompt {
                    target: snapshot.active.clone(),
                    user_text: decision_text,
                    ledger_and_notes: ledger_text.clone(),
                    hot_files: hot_files.clone(),
                    recent_text_turns: recent_turns.clone(),
                    recent_tool_outputs: recent_tool_outputs.clone(),
                };
                let start = std::time::Instant::now();
                let result = decision_model.request_merged(&prompt).await;
                let mut t = timings.lock().expect("timings");
                t.decision_api_ms = start.elapsed().as_millis() as u64;
                t.turn_decision = Some(result);
            }
            let prefetch_mode_name = registry.decision.config().prefetch_mode;
            let mut prefetched_slices = Vec::new();
            let mut outcome_slices = Vec::new();
            let mut prefetch_harness_notes = Vec::new();
            let mut prefetch_agent_meta = None;
            if let Ok(router) = TierRouter::new(tier_cfg) {
                let run_start = std::time::Instant::now();
                let pre_out = prefetcher.run(
                    &features,
                    &router,
                    PrefetchInput {
                        input_id: InputId::new(&inp_id),
                        skip_prefetch,
                        workspace_root,
                        ledger_and_notes: ledger_text,
                        hot_files,
                        recent_text_turns: recent_turns,
                        recent_tool_outputs,
                        user_text: user_text.clone(),
                        screenshots: vec![],
                        main_supports_vision: false,
                    },
                );
                // Auto tier does not add another pre-turn latency window.
                let pre_out = if auto_mode.is_some() {
                    let budget = harness_runtime::prefetch::HARD_TIMEOUT;
                    if let Some(start) = manual_start {
                        harness_runtime::clock_util::timeout_at(clock, start + budget, pre_out).await.ok()
                    } else {
                        tokio::time::timeout(budget.saturating_sub(pre_turn_elapsed()), pre_out).await.ok()
                    }
                } else {
                    Some(pre_out.await)
                };
                if let Some(mut pre_out) = pre_out {
                    let run_ms = run_start.elapsed().as_millis() as u64;
                    prefetch_next::annotate_completion(&timings, &mut pre_out.event);
                    if let Err(e) = commit_persistent_event(&dispatcher, &sid, None, &pre_out.event) {
                        record_runtime_error(&dispatcher, &sid, None, "prefetch.event", &e.to_string());
                    }
                    if features.enable_prefetch && !skip_prefetch {
                        let mut t = timings.lock().expect("timings").clone();
                        t.prefetch_run_ms = run_ms;
                        t.materialize_ms = run_ms.saturating_sub(
                            t.rules_ms + t.decision_api_ms + t.low_locate_ms + t.locate_ms + t.subagent_duration_ms,
                        );
                        t.total_ms = pre_turn_elapsed().as_millis() as u64;
                        t.action = format!("{:?}", pre_out.action).to_lowercase();
                        if t.resolved_path.is_empty() {
                            t.resolved_path = if t.action == "skipped" { "skipped" } else { "fallback" }.into();
                        }
                        append_observed_event(
                            &dispatcher,
                            &sid,
                            "prefetch.timing",
                            None,
                            serde_json::to_value(&t).unwrap_or(Value::Null),
                            None,
                            auth::now_ms(),
                        );
                    }
                    prefetched_slices = pre_out.slices;
                    outcome_slices = pre_out.outcome_slices;
                    prefetch_harness_notes = pre_out.harness_notes;
                    prefetch_agent_meta = pre_out.agent_meta;
                } else {
                    append_observed_event(
                        &dispatcher,
                        &sid,
                        "prefetch.timeout",
                        None,
                        json!({"input_id":inp_id,"reason":"shared_pre_turn_deadline"}),
                        None,
                        auth::now_ms(),
                    );
                }
            }
            let mut req = TurnRequest::new(crate::attachments::plain_text(&blocks))
                .with_input_id(inp_id.clone())
                .with_content(blocks);
            if auto_mode.is_some() {
                let result = timings.lock().expect("timings").turn_decision.clone();
                let (direction, confidence, reason) = match result {
                    Some(harness_providers::decision::DecisionResult::Available(d)) => {
                        let reason = match d.direction.as_deref() {
                            Some("up") => "持续任务需要更深入推理",
                            Some("down") => "难任务已结束且后续更简单",
                            _ => "保持当前，避免短跟进误降",
                        };
                        (d.direction, d.confidence, reason.to_owned())
                    }
                    Some(harness_providers::decision::DecisionResult::Unavailable(r)) => (None, None, r),
                    None => (None, None, "decision_not_run".into()),
                };
                req.tier_advice = Some(harness_types::auto_tier::TierAdvice {
                    input_id: inp_id.clone(),
                    mode: auto_mode.unwrap(),
                    suggested: None,
                    suggested_effort: None,
                    baseline_tier: selection.baseline_tier,
                    baseline_effort: selection.baseline_effort,
                    score: confidence,
                    reason,
                    downgrade_confirmations: decision_config.tier_downgrade_confirmations,
                    shadow,
                    direction,
                    confidence,
                });
            }
            req.accepted_message_id = Some(accepted_message_id);
            if let Some(sel) = override_sel {
                req = req.with_override(sel);
            }
            // 保留本回合实际注入的切片，回合结束时与读取观察对照。
            // Keep this turn's injected slices for the outcome comparison at turn end.
            req.prefetched_slices = prefetched_slices.clone();
            if let Some(text) = ledger_reminder {
                prefetch_harness_notes.push(("ledger".into(), text));
            }
            if !prefetch_harness_notes.is_empty() {
                req = req.with_harness_notes(prefetch_harness_notes);
            }
            // 清空上一回合遗留的观察，保证统计只覆盖本回合。
            // Clear stale observations so the stats cover this turn only.
            prefetch_observations.clear();

            // 2. 向 SessionActor 提交回合，若 QueueFull 或关闭则显式落盘终态 input.cancelled
            // 2. Submit turn to SessionActor; commit terminal input.cancelled if QueueFull/closed.
            let user = Arc::new(UserEpilogue {
                input_id: inp_id,
                features,
                prefetch_mode: prefetch_mode_name,
                slices: outcome_slices,
                agent: prefetch_agent_meta,
            });
            // Publish supervisor identity before actor admission. Only the keeper-mode path
            // needs a second reference at the batch fence.
            service.track_user_epilogue(&sid, &user);
            let _ = prepared.send(req);
            service.finish_user_reply(sid, handle, user, pending, reply_rx).await;
        });
        Ok(())
    }

    fn tracks_hot_user_turns(&self) -> bool {
        self.registry.agy_mcp().hot_native_deployer().is_some()
            || self.registry.claude_bridge().is_some_and(|b| b.supports_hot_attach())
    }

    fn track_user_epilogue(&self, sid: &str, user: &Arc<UserEpilogue>) {
        if self.tracks_hot_user_turns() {
            self.hot_user_turns.lock().expect("hot supervisors").insert(
                (sid.to_owned(), user.input_id.clone()),
                TrackedUserTurn { user: Arc::clone(user), waiting_for: ACTOR_REPLY },
            );
        }
    }

    // Registration spans admission, execution AND finalization. Only a single supervisor
    // awaiting the transferable actor can move. Never mistake a previous turn's terminal
    // writes for the new live run in the same session.
    pub(super) fn hot_user_blockers(&self, live: &[(String, String)]) -> Vec<String> {
        let users = self.hot_user_turns.lock().expect("hot supervisors");
        let mut counts = HashMap::new();
        for (sid, _) in users.keys() {
            *counts.entry(sid).or_insert(0usize) += 1;
        }
        let mut blockers = Vec::new();
        for ((sid, input), turn) in users.iter() {
            let supervisors = counts[sid];
            if supervisors == 1 && turn.waiting_for == ACTOR_REPLY && live.iter().any(|(s, _)| s == sid) {
                continue;
            }
            blockers.push(format!(
                "session_id={sid} input_id={input} supervisors={supervisors} waiting_for={}",
                turn.waiting_for
            ));
        }
        blockers.sort();
        blockers
    }

    #[cfg(test)]
    pub(super) fn hot_user_epilogue_unsettled(&self, live: &[(String, String)]) -> bool {
        !self.hot_user_blockers(live).is_empty()
    }

    fn turn_observations(&self, sid: &str) -> Option<TurnObservations> {
        self.sessions.lock().expect("sessions").get(sid).map(|s| s.observations.clone())
    }

    pub(super) fn hot_user_epilogue(
        &self,
        sid: &str,
        input_id: Option<&str>,
    ) -> std::result::Result<HotUserEpilogue, String> {
        let unsupported = "active turn has no transferable user supervisor";
        let input = input_id.ok_or(unsupported)?;
        let tracked = self
            .hot_user_turns
            .lock()
            .expect("hot supervisors")
            .get(&(sid.to_owned(), input.to_owned()))
            .map(|turn| Arc::clone(&turn.user));
        let user = if let Some(user) = tracked {
            user
        } else {
            // Any wake from this session's own notification queue (job results, quota, deploy)
            // finishes through the same notification epilogue, so the next brain can adopt it.
            // Long-running sessions wake on background jobs constantly; refusing those turns
            // kept hot deploys from ever switching.
            let notification = input.strip_prefix("jinp_").ok_or(unsupported)?;
            let supported = self
                .store
                .read_with(|db| {
                    Ok(db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM job_notification WHERE id=?1 AND session_id=?2)",
                        (notification, sid),
                        |r| r.get::<_, bool>(0),
                    )?)
                })
                .map_err(|e| e.to_string())?;
            if !supported {
                return Err(unsupported.into());
            }
            let features = self
                .sessions
                .lock()
                .unwrap()
                .get(sid)
                .map(|session| session.features.lock().unwrap().clone())
                .ok_or(unsupported)?;
            Arc::new(UserEpilogue {
                input_id: input.to_owned(),
                features,
                prefetch_mode: "off".into(),
                slices: vec![],
                agent: None,
            })
        };
        let (reads, tool_inputs) = if user.tracks_observations() {
            self.turn_observations(sid).ok_or("missing parked session")?.at_fence()
        } else {
            (vec![], vec![])
        };
        Ok(HotUserEpilogue { user: (*user).clone(), reads, tool_inputs })
    }

    pub(super) fn restore_user_epilogue(
        &self,
        sid: &str,
        saved: HotUserEpilogue,
    ) -> std::result::Result<Arc<UserEpilogue>, String> {
        if saved.user.tracks_observations() {
            self.turn_observations(sid).ok_or("missing adopted session")?.adopt(saved.reads, saved.tool_inputs);
        }
        let user = Arc::new(saved.user);
        self.track_user_epilogue(sid, &user);
        Ok(user)
    }

    /// Both normal admission and AttachRunningStep feed this same terminal supervisor.
    /// It does not re-run preparation, register a second request, or deliver two receipts.
    pub(super) async fn finish_user_reply(
        &self,
        sid: String,
        handle: SessionActorHandle,
        user: Arc<UserEpilogue>,
        pending: PendingSubmission,
        reply_rx: oneshot::Receiver<std::result::Result<harness_runtime::TurnOutcome, RuntimeError>>,
    ) {
        let key = (sid.clone(), user.input_id.clone());
        let guard = self
            .hot_user_turns
            .lock()
            .expect("hot supervisors")
            .contains_key(&key)
            .then(|| UserSupervisorGuard(self, key));
        let waiting_for = |stage| {
            if let Some(guard) = &guard {
                guard.waiting_for(stage);
            }
        };
        let (dispatcher, store, registry) = (self.dispatcher.clone(), self.store.clone(), self.registry.clone());
        let inp_id = user.input_id.clone();
        let mut outcome = match reply_rx.await {
            Ok(Ok(o)) => o,
            Ok(Err(RuntimeError::ActorClosed)) | Err(_) => return, // recovery uses the durable claim/start barrier
            Ok(Err(err)) => {
                append_observed_event(
                    &dispatcher,
                    &sid,
                    "input.cancelled",
                    None,
                    json!({"input_id": inp_id, "reason": err.to_string()}),
                    None,
                    auth::now_ms(),
                );
                return;
            }
        };

        waiting_for("context_snapshot");
        let quota = turn_quota::request_end_sample(&registry, &store, &sid, outcome.run_id.as_str());
        if let (Ok(ctx), Ok(snap)) = (handle.context_snapshot().await, handle.snapshot().await) {
            let source = serde_json::to_value(ctx.window_usage_source)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_else(|| "local_estimated".into());
            let provider = snap.active.provider_id.as_str();
            let model = &snap.active.model_id;
            let reported = if outcome.status != RunStatus::Succeeded || source == "local_estimated" {
                context_usage::last_reported_usage(&store, &sid, provider, model, None).ok().flatten()
            } else {
                None
            };
            let mut value = if let Some((tokens, at_ms)) = reported {
                let mut value = registry.context_usage_value(provider, model, tokens, "reported_canonical");
                value["observed_at_ms"] = json!(at_ms);
                value
            } else {
                registry.context_usage_value(provider, model, ctx.effective_window_tokens, &source)
            };
            value["settled"] = json!(outcome.status == RunStatus::Succeeded);
            append_observed_event(
                &dispatcher,
                &sid,
                "context.usage",
                Some(outcome.run_id.as_str()),
                value,
                None,
                auth::now_ms(),
            );
        }
        if let Some(harness_context::SquashOutcome::DegradeToHandoffOnly { warning }) = &outcome.squash_outcome {
            append_observed_event(
                &dispatcher,
                &sid,
                "provider.warning",
                None,
                json!({"code":"SQUASH_HANDOFF_ONLY","message":warning}),
                None,
                auth::now_ms(),
            );
        }
        let run_id_str = outcome.run_id.as_str().to_owned();
        if registry.decision.config().prefetch_next {
            append_observed_event(
                &dispatcher,
                &sid,
                "prefetch.turn_link",
                None,
                json!({"input_id":inp_id,"run_id":run_id_str}),
                None,
                auth::now_ms(),
            );
        }
        // 回合结束：取走本回合的观察并写判定事件（agent 模式也记录耗时、token 与超时）。
        // Turn end: drain this turn's observations and write the verdict event.
        if let Some(prefetch_observations) = self.turn_observations(&sid).filter(|_| user.tracks_observations()) {
            waiting_for("prefetch_outcome");
            let (reads, tool_inputs) = prefetch_observations.drain();
            let status_str = serde_json::to_value(outcome.status)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default();
            let meta = crate::prefetch_outcome::PrefetchOutcomeMeta {
                prefetch_mode: user.prefetch_mode.clone(),
                subagent: user.agent.clone(),
            };
            write_prefetch_outcome_with_meta(
                &dispatcher,
                &sid,
                &inp_id,
                &run_id_str,
                &status_str,
                &user.slices,
                &reads,
                crate::prefetch_outcome::TurnSignals { final_text: &outcome.assistant_text, tool_inputs: &tool_inputs },
                Some(&meta),
            );
            let reg_ao = Arc::clone(&registry);
            let sid_ao = sid.clone();
            let inp_ao = inp_id.clone();
            let _ = tokio::task::spawn_blocking(move || reg_ao.check_prefetch_auto_off(&sid_ao, Some(&inp_ao))).await;
        }
        waiting_for("terminal_commit");
        let finalized = {
            let user = Arc::clone(&user);
            let (dispatcher, store, registry, sid, run_id) =
                (dispatcher.clone(), store.clone(), registry.clone(), sid.clone(), run_id_str.clone());
            tokio::task::spawn_blocking(move || {
                if let Err(error) = finalize_turn_outcome(
                    &dispatcher,
                    &store,
                    &registry,
                    &sid,
                    &run_id,
                    &user.features,
                    &mut outcome,
                    pending,
                    user.input_id.starts_with("jinp_"),
                    None,
                ) {
                    record_runtime_error(&dispatcher, &sid, Some(&run_id), "run.terminal", &error.to_string());
                    None
                } else {
                    Some(outcome)
                }
            })
            .await
        };
        if let Ok(Some(outcome)) = finalized {
            automation::TurnLifecycleHook::on_turn_finished(&registry.makefun, &store, &sid, &outcome);
            // A hot continuation is admitted only after the durable terminal event.
            // The actor can become idle before its server supervisor writes that event.
            if outcome.events.iter().any(|e| {
                matches!(e,
                PersistentEvent::RunFinished { reason, .. } if reason == "hot_deploy_continued")
            }) {
                if let Some(s) = self.sessions.lock().unwrap().get(&sid) {
                    s.session_tool_runner.jobs.wake_notifications();
                }
            }
            waiting_for("auto_handoff");
            let quota_write = quota.map(|q| q.persist(store.clone(), sid.clone(), run_id_str.clone()));
            let session_gate = self.session_gate(&sid);
            consider_auto_handoff(
                &registry,
                &store,
                &dispatcher,
                &session_gate,
                &self.rewinding,
                &sid,
                &run_id_str,
                &inp_id,
                &outcome,
            )
            .await;
            if guard.is_some() {
                // Keep the managed drain barrier until the optional asynchronous write is done.
                if let Some(write) = quota_write {
                    waiting_for("quota_write");
                    let _ = write.await;
                }
            }
        }
    }
}

/// User turns and explicit continuations share the same cancellable delay and
/// delivery guards. Other background notifications never start a handoff chain.
/// Tell clients that wait for a continuation (the CLI) that none was scheduled.
/// Only runs that wrote a ledger entry can be continued, so only they get the event.
fn note_handoff_skipped(store: &Store, dispatcher: &Dispatcher, sid: &str, run: &str, message: Option<&str>) {
    let had_ledger =
        store
            .read_with(|c| {
                Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND run_id=?2 AND type='context.bridge_ledger')",
        [sid, run], |r| r.get::<_, bool>(0))?)
            })
            .unwrap_or(false);
    if had_ledger {
        let mut payload = json!({"source":"claude_sdk"});
        if let Some(message) = message {
            payload["message"] = json!(message);
        }
        append_observed_event(
            dispatcher,
            sid,
            "context.bridge_auto_handoff_skipped",
            Some(run),
            payload,
            None,
            auth::now_ms(),
        );
    }
}

pub(super) async fn consider_auto_handoff(
    registry: &ProviderRegistry,
    store: &Store,
    dispatcher: &Dispatcher,
    update_gate: &tokio::sync::Mutex<()>,
    rewinding: &Mutex<std::collections::HashSet<String>>,
    sid: &str,
    run: &str,
    input: &str,
    outcome: &harness_runtime::TurnOutcome,
) {
    use crate::agy_mcp::window::AUTO_WAKE_DELAY;
    let Some(window) = registry.agy_mcp.idle_claude_window(sid) else { return };
    let wake = match window.plan_auto_handoff(run, input, outcome.status, &outcome.assistant_text).await {
        Ok(Some(wake)) => wake,
        Ok(None) => {
            let message = if outcome.status == RunStatus::Succeeded {
                window.skipped_continuation(&outcome.assistant_text).await
            } else {
                None
            };
            note_handoff_skipped(store, dispatcher, sid, run, message);
            return;
        }
        Err(error) => {
            eprintln!("automatic handoff check for {sid}: {error}");
            note_handoff_skipped(store, dispatcher, sid, run, None);
            return;
        }
    };
    tokio::time::sleep(AUTO_WAKE_DELAY).await;
    // Serialize against user input acceptance and rewinds. Check again at delivery.
    let _gate = update_gate.lock().await;
    let queued = !rewinding.lock().expect("rewinding").contains(sid)
        && registry.agy_mcp.idle_claude_window(sid).is_some_and(|w| Arc::ptr_eq(&w, &window))
        && wake.enqueue(store, sid).unwrap_or_else(|error| {
            eprintln!("automatic handoff enqueue for {sid}: {error}");
            false
        });
    if queued {
        registry.agy_mcp.wake_jobs(sid);
    } else {
        append_observed_event(
            dispatcher,
            sid,
            "context.bridge_auto_handoff_cancelled",
            Some(run),
            json!({"source":"claude_sdk"}),
            None,
            auth::now_ms(),
        );
    }
}

pub(super) fn finalize_turn_outcome(
    dispatcher: &Dispatcher,
    store: &Store,
    registry: &Arc<ProviderRegistry>,
    sid: &str,
    run_id_str: &str,
    features: &HarnessFeatures,
    outcome: &mut harness_runtime::TurnOutcome,
    pending_guard: PendingSubmission,
    terminal_committed: bool,
    delegation_partial: Option<&str>,
) -> Result<()> {
    let (msg_id, already_started, partial_text) =
        registry.take_message_id(run_id_str).unwrap_or_else(|| (format!("msg_{run_id_str}"), false, String::new()));
    if outcome.status != RunStatus::Succeeded {
        if let Some(text) = delegation_partial {
            outcome.assistant_text = text.to_owned();
        } else if !partial_text.is_empty() {
            outcome.assistant_text = partial_text;
        }
    }

    for ev in &outcome.events {
        if matches!(ev,PersistentEvent::EffortChanged{reason,..} if reason=="SLUMP_GUARD_ESCALATED") {
            continue;
        }
        if matches!(
            ev,
            PersistentEvent::MessageFinalized { .. }
                | PersistentEvent::InputDelivered { .. }
                | PersistentEvent::InputUncertain { .. }
                | PersistentEvent::NoteRecorded { .. }
                | PersistentEvent::CheckpointSealed { .. }
                | PersistentEvent::ContextActivated { .. }
                | PersistentEvent::ChapterSealed { .. }
                | PersistentEvent::PreflightChecked { .. }
                | PersistentEvent::RunFinished { .. }
        ) || matches!(
            ev,
            PersistentEvent::SessionChanged { revision_reason, .. }
                if revision_reason == "tx_start_marked"
        ) {
            continue;
        }
        if (already_started || terminal_committed) && matches!(ev, PersistentEvent::RunStarted { .. }) {
            continue;
        }
        if let Err(e) = commit_persistent_event(dispatcher, sid, Some(run_id_str), ev) {
            record_runtime_error(dispatcher, sid, Some(run_id_str), "run.event", &e.to_string());
        }
    }

    // 这一轮没写进库，只留在当前进程里，重启后模型会忘记，要让用户知道。
    // The turn could not be stored and lives only in this process; the user must know a restart drops it.
    for warning in &outcome.warnings {
        if let harness_types::events::EphemeralNotification::ServerWarning { code, message } = warning {
            if code == "TURN_PERSIST_SKIPPED" {
                append_observed_event(
                    dispatcher,
                    sid,
                    "provider.warning",
                    Some(run_id_str),
                    json!({"code":code,"message":message}),
                    None,
                    auth::now_ms(),
                );
            }
        }
    }

    if outcome.status == RunStatus::Succeeded {
        if let Err(error) = quota_automation::recover_after_success(registry, store, sid, run_id_str) {
            eprintln!("could not lift quota cooldown after a successful turn in {sid}: {error}");
        }
    }

    let has_final_assistant = outcome.events.iter().any(|e| {
        matches!(e, PersistentEvent::MessageFinalized { role: Role::Assistant, message_id, .. }
            if delegation_partial.is_none() || message_id.as_str() == msg_id)
    });
    // Actor message events are returned only after their transaction commits.
    let interrupted_assistant_committed = matches!(outcome.status, RunStatus::Cancelled | RunStatus::Failed)
        && outcome.events.iter().any(|e| {
            matches!(e,
            PersistentEvent::MessageFinalized { role: Role::Assistant, message_id, .. }
                if message_id.as_str() == msg_id)
        });
    if interrupted_assistant_committed
        || ((terminal_committed || outcome.status == RunStatus::Succeeded) && has_final_assistant)
        || (outcome.status != RunStatus::Succeeded && delegation_partial == Some(""))
    {
        let _ = dispatcher.clear_live_message(sid, &msg_id);
        return finish_turn(dispatcher, sid, run_id_str, outcome, pending_guard, terminal_committed);
    }

    let valid_seqs = load_session_seqs(store, sid);
    let mut note_res = extract_notes_with_seqs(&outcome.assistant_text, features, &valid_seqs);
    let mut attribute_diagnostics = Vec::new();
    for note in &mut note_res.notes {
        if !matches!(note.kind.as_str(), "decision" | "progress" | "constraint" | "reasoning" | "pinned_slice") {
            attribute_diagnostics.push(format!("INVALID_NOTE_KIND: {} -> progress", note.kind));
            note.kind = "progress".to_owned();
        }
        if let Some(status) = note.status.as_deref() {
            if status == "completed" {
                attribute_diagnostics.push("NORMALIZED_NOTE_STATUS: completed -> done".to_owned());
                note.status = Some("done".to_owned());
            } else if !matches!(status, "todo" | "active" | "done" | "blocked" | "revoked" | "unverified_evidence") {
                attribute_diagnostics.push(format!("INVALID_NOTE_STATUS: {status} discarded"));
                note.status = None;
            }
        }
    }
    let finalized_text = note_res.cleaned_text.clone();
    let body_ref = match store.put_blob(finalized_text.as_bytes(), "text/plain") {
        Ok(blob) => Some(blob),
        Err(e) => {
            record_runtime_error(dispatcher, sid, Some(run_id_str), "message.blob", &e.to_string());
            None
        }
    };
    let fin_evt_id = format!("evt_{}", auth::random_secret().unwrap_or_else(|_| run_id_str.to_owned()));
    let now_fin = auth::now_ms();
    let complete = outcome.status == RunStatus::Succeeded && body_ref.is_some();

    let mut note_ids = Vec::new();
    let mut note_records = Vec::new();
    for n in &note_res.notes {
        let nid = format!("note_{}", auth::random_secret().unwrap_or_else(|_| format!("{now_fin}")));
        note_ids.push(nid.clone());
        note_records.push((nid, n.clone()));
    }

    let payload = json!({
        "message_id": msg_id,
        "role": "assistant",
        "content_ref": body_ref,
        "text": finalized_text,
        "extracted_notes": note_ids,
        "note_diagnostics": note_res.diagnostics,
        "note_attribute_diagnostics": attribute_diagnostics,
        "finish": if body_ref.is_none() { "error" } else if complete { "stop" } else { "cancelled" },
        "complete": complete,
    });
    let payload_str = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_owned());
    let body_hash = body_ref.as_ref().map(|b| b.blake3.clone());
    let summary: String = finalized_text.chars().take(160).collect();

    let sid_owned = sid.to_owned();
    let run_owned = run_id_str.to_owned();
    let msg_owned = msg_id.clone();
    let finalized_commit = dispatcher.commit(move |s| {
        s.write_with(move |tx, _| {
            let cur: i64 = tx.query_row("SELECT last_seq FROM stream WHERE id = ?1", [&sid_owned], |r| r.get(0))?;
            let mut next_seq = cur;
            for (nid, note) in &note_records {
                if let Some(seq) = note.evidence_seq {
                    harness_store::part_compaction::materialize_seq(tx, &sid_owned, seq)?;
                }
                next_seq += 1;
                let n_evt_id = format!("evt_{}", auth::random_secret().unwrap_or_else(|_| nid.clone()));
                let n_payload = serde_json::to_string(&json!({
                    "note_id": nid,
                    "session_id": sid_owned,
                    "kind": note.kind,
                    "task_key": note.task_key,
                    "status": note.status,
                    "content": note.content,
                    "evidence_seq": note.evidence_seq,
                    "evidence_status": note.evidence_status,
                    "is_pinned": false,
                    "source": "inline_note",
                }))?;
                tx.execute(
                    "INSERT INTO event (
                        event_id, stream_id, seq, type, event_version, at_ms,
                        operation_id, run_id, payload_json
                     ) VALUES (?1, ?2, ?3, 'note.recorded', 1, ?4, NULL, ?5, ?6)",
                    (&n_evt_id, &sid_owned, next_seq, now_fin, &run_owned, &n_payload),
                )?;
                tx.execute(
                    "INSERT INTO ledger_note (
                        id, session_id, kind, task_key, status, content,
                        evidence_seq, is_pinned, source_event_id, created_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8, ?9, ?9)",
                    (
                        nid,
                        &sid_owned,
                        &note.kind,
                        &note.task_key,
                        &note.status,
                        &note.content,
                        note.evidence_seq.map(|v| v as i64),
                        &n_evt_id,
                        now_fin,
                    ),
                )?;
            }
            next_seq += 1;
            tx.execute(
                "INSERT INTO event (
                    event_id, stream_id, seq, type, event_version, at_ms,
                    operation_id, run_id, payload_json
                 ) VALUES (?1, ?2, ?3, 'message.finalized', 1, ?4, NULL, ?5, ?6)",
                (&fin_evt_id, &sid_owned, next_seq, now_fin, &run_owned, &payload_str),
            )?;
            if let Some(bh) = &body_hash {
                tx.execute(
                    "INSERT INTO message (
                        id, session_id, run_id, role, finalized_seq, body_hash,
                        skeletal_summary, is_pinned, complete, source_event_id
                     ) VALUES (?1, ?2, ?3, 'assistant', ?4, ?5, ?6, 0, ?7, ?8)",
                    (
                        &msg_owned,
                        &sid_owned,
                        &run_owned,
                        next_seq,
                        bh,
                        &summary,
                        if complete { 1i64 } else { 0i64 },
                        &fin_evt_id,
                    ),
                )?;
            }
            tx.execute("UPDATE stream SET last_seq = ?1 WHERE id = ?2", (next_seq, &sid_owned))?;
            Ok(())
        })
        .map_err(|e| {
            eprintln!("message finalization transaction failed: {e}");
            Error::from(e)
        })
    });
    if let Err(e) = finalized_commit {
        record_runtime_error(dispatcher, sid, Some(run_id_str), "message.finalize", &e.to_string());
        if let Err(fallback) = append_internal_event(
            dispatcher,
            sid,
            "message.finalized",
            Some(run_id_str),
            json!({"message_id": msg_id, "role": "assistant", "text": finalized_text,
                "complete": false, "finish": "error", "error": "FINALIZATION_FAILED"}),
            None,
            auth::now_ms(),
        ) {
            eprintln!("failed to persist finalization failure: {fallback}");
        }
    }
    let _ = dispatcher.clear_live_message(sid, &msg_id);
    finish_turn(dispatcher, sid, run_id_str, outcome, pending_guard, terminal_committed)
}

fn finish_turn(
    dispatcher: &Dispatcher,
    sid: &str,
    run: &str,
    outcome: &harness_runtime::TurnOutcome,
    pending: PendingSubmission,
    terminal_committed: bool,
) -> Result<()> {
    drop(pending);
    if !terminal_committed {
        persistence::persist_terminal(dispatcher, sid, run, &outcome.events)?;
    } else if let Err(error) = persistence::compact_turn_parts(dispatcher, sid, run) {
        eprintln!("part compaction failed for {sid}/{run}; will retry at startup: {error}");
    }
    Ok(())
}

impl RuntimeService {
    pub async fn turn_interrupt(&self, device: &Device, params: Value) -> Result<Value> {
        let cmd = parse_idempotent_command(device, "turn.interrupt", &params)?;
        if let Some(replayed) = lookup_dedupe_async(&self.store, &cmd).await? {
            return Ok(replayed);
        }

        let session_id = params.get("session_id").and_then(Value::as_str).ok_or_else(Error::invalid)?.to_owned();
        let run_id = params
            .get("run_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(Error::invalid)?
            .to_owned();

        self.reject_while_rewinding(&session_id)?;
        let agy = self.registry.agy_bridge();
        let was_cancelling = agy.as_ref().is_some_and(|agy| agy.is_turn_cancelling(&session_id));
        // Settings and turn submissions share the gate with this RPC. A matching
        // live resident can receive its first stop before waiting for that gate.
        let signalled_early = if let Some(agy) = agy.clone() {
            let (sid, rid, store) = (session_id.clone(), run_id.clone(), self.store.clone());
            crate::blocking(move || {
                Ok(agy.cancel_resident_run_now_with(&sid, &rid, || {
                    let (session, run) = (sid.clone(), rid.clone());
                    if let Err(error) = store.write_with(move |tx, _| {
                        harness_store::job_notifications::fence_stopped_job_wakes_in_tx(
                            tx,
                            &session,
                            &run,
                            auth::now_ms(),
                        )
                    }) {
                        eprintln!("could not fence receipts for stopped session {sid}: {error}");
                    }
                }))
            })
            .await?
        } else {
            false
        };
        // Stopping a historical run must not instantiate its backend/model: that
        // configuration may no longer exist, and its process-local actor is gone.
        // A matched resident uses the actor's own cancellation token. Do not
        // hold its acknowledgement behind settings or an actor round trip.
        let resident_fast_stop = signalled_early && !was_cancelling;
        let mut update_guard =
            if resident_fast_stop { None } else { Some(self.session_gate(&session_id).lock_owned().await) };
        // An HTTP retry can queue behind the first execution before its reply
        // is stored. Never treat the same command as a second (force) stop.
        if update_guard.is_some() {
            if let Some(replayed) = lookup_dedupe_async(&self.store, &cmd).await? {
                return Ok(replayed);
            }
        }
        let service = self.clone();
        let sid = session_id.clone();
        let live = crate::blocking(move || {
            let exists: bool = service.store.read_with(|c| {
                Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM session WHERE id=?1 AND state<>'deleted')", [&sid], |r| {
                    r.get(0)
                })?)
            })?;
            if !exists {
                return Err(Error::not_found());
            }
            Ok(service.live_handle(&sid))
        })
        .await?;
        let (actor_cancelled, provider_signalled) = if resident_fast_stop {
            (false, false)
        } else {
            cancel_with_agy_fallback(agy.as_deref(), &session_id, Some(&run_id), was_cancelling, async {
                match &live {
                    Some(handle) => handle.cancel_run(RunId::new(&run_id)).await.map_err(|_| Error::internal()),
                    None => Ok(false),
                }
            })
            .await?
        };
        let cancelled = signalled_early || actor_cancelled || provider_signalled;
        // A user stop also ends the bridge background jobs started by that run, even when the run
        // itself already finished. Bounded so a stuck job cannot hold the stop acknowledgement.
        {
            let origins = std::collections::HashSet::from([run_id.clone()]);
            let mcp = self.registry.agy_mcp();
            let _ =
                tokio::time::timeout(Duration::from_secs(10), mcp.cancel_background(&session_id, Some(&origins))).await;
        }
        if cancelled {
            if !actor_cancelled && !signalled_early {
                let store = self.store.clone();
                let (sid, rid) = (session_id.clone(), run_id.clone());
                crate::blocking(move || {
                    store.write_with(move |tx, _| {
                        harness_store::job_notifications::fence_stopped_job_wakes_in_tx(tx, &sid, &rid, auth::now_ms())
                    })?;
                    Ok(())
                })
                .await?;
            }
            let permissions = self.permissions.clone();
            let sid = session_id.clone();
            crate::blocking(move || {
                let ids: Vec<String> = permissions
                    .entries
                    .lock()
                    .expect("permissions")
                    .iter()
                    .filter(|(_, p)| {
                        p.session_id == sid && p.background_child.is_none() && p.resolved_decision.is_none()
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in ids {
                    permissions.resolve_cancelled(&id);
                }
                Ok(())
            })
            .await?;
        }
        if !cancelled {
            if let Some(claude) = self.registry.claude_bridge() {
                signal_claude_run_cancel(&claude, &run_id).await;
            }
        }
        if !cancelled {
            let idle = match &live {
                None => true,
                Some(handle) => matches!(
                    handle.snapshot().await.map_err(|_| Error::internal())?.state,
                    harness_runtime::actor::SessionActorState::Idle
                ),
            };
            let pending = self.pending_submissions.lock().expect("pending").get(&session_id).copied().unwrap_or(0);
            if idle && pending == 0 {
                let service = self.clone();
                let guard = update_guard.take();
                update_guard = crate::blocking(move || {
                    service.recover_interrupted(Some(&session_id), "用户停止")?;
                    Ok(guard)
                })
                .await?;
            }
        }
        let op_id = format!("op_{}", auth::random_secret()?);
        let status = if cancelled { "requested" } else { "already_terminal" };
        let acceptance = json!({
            "operation_id": op_id,
            "status": status,
        });
        let acceptance_str = serde_json::to_string(&acceptance)?;
        let cmd_clone = cmd.clone();
        let store = self.store.clone();
        crate::blocking(move || {
            let _update_guard = update_guard;
            Ok(store.write_with(move |tx, _| {
                if let Some(prev) = query_dedupe_in_tx!(tx, &cmd_clone)? {
                    return Ok(prev);
                }
                let gseq: u64 =
                    tx.query_row("SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='event'),0)", [], |r| {
                        r.get(0)
                    })?;
                insert_dedupe_in_tx!(tx, &cmd_clone, gseq, &acceptance_str)?;
                Ok(acceptance)
            })?)
        })
        .await
    }
}

/// Await the actor, then atomically bind escalation to the original run's receiver.
/// A snapshot, even after await, cannot authorize a session-level cancel.
/// Returns (actor_cancelled, backend_signalled) so callers can observe escalation.
pub(super) async fn cancel_with_agy_fallback<E>(
    agy: Option<&AgyBridge>,
    session_id: &str,
    expected_run_id: Option<&str>,
    was_cancelling: bool,
    cancel: impl std::future::Future<Output = std::result::Result<bool, E>>,
) -> std::result::Result<(bool, bool), E> {
    let cancelled = cancel.await?;
    let signalled = if was_cancelling || !cancelled {
        match (agy, expected_run_id) {
            (Some(agy), Some(run_id)) => agy.signal_run_cancel(session_id, run_id),
            _ => false,
        }
    } else {
        false
    };
    Ok((cancelled, signalled))
}

/// Claude already binds CancelStep's receiver to run_id under the active-turns lock.
async fn signal_claude_run_cancel(claude: &ClaudeBridge, run_id: &str) {
    use harness_providers::BackendControl;
    let _ = claude
        .command(harness_types::BackendCommand::CancelStep { run_id: RunId::new(run_id), step_id: StepId::new("") })
        .await;
}

fn load_session_seqs(store: &Store, session_id: &str) -> BTreeSet<u64> {
    let sid = session_id.to_owned();
    store.read_with(|c| harness_store::part_compaction::session_seqs(c, &sid, u64::MAX)).unwrap_or_default()
}

#[cfg(test)]
mod hot_epilogue_tests {
    use super::*;
    use crate::runtime_bridge::w11_review_tests::Fixture;

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hot_epilogue_reports_active_api_actor_before_finalization() {
        let f = Fixture::new();
        let sid = f.create();
        f.service.registry.agy_mcp().set_hot_deployer(|_, _| Box::pin(async { Err("not invoked".into()) }));
        let gate = Arc::new(tokio::sync::Notify::new());
        *f.model.pause_after_first.lock().unwrap() = Some(gate.clone());
        f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "running".into() }]);
        f.service
            .turn_send(
                &f.admin,
                w11_review_tests::command(
                    "hot-running",
                    json!({
                        "session_id":sid, "skip_prefetch":true, "content":[{"type":"text","text":"hold this step"}]
                    }),
                ),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while f.model.started_requests.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(f.service.hot_user_epilogue_unsettled(&[]));
        let text = f.service.transient_hot_blocker(&[]).await.unwrap().unwrap();
        gate.notify_one();
        assert!(
            text.contains(&format!("session_id={sid}"))
                && text.contains("state=Running")
                && text.contains("provider_id=test")
                && text.contains("waiting_for=turn completion"),
            "{text}"
        );
        f.finalized(&sid).await;
        tokio::time::timeout(Duration::from_secs(10), async {
            while f.service.hot_user_epilogue_unsettled(&[]) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hot_epilogue_retains_admission_features_and_blocks_until_finished() {
        let f = Fixture::new();
        let sid = f.create();
        let input = "synthetic-input".to_owned();
        let key = (sid.clone(), input.clone());
        let recipe = Arc::new(UserEpilogue {
            input_id: input.clone(),
            features: HarnessFeatures::ultra_saver(),
            prefetch_mode: "off".into(),
            slices: vec![],
            agent: None,
        });
        f.service
            .hot_user_turns
            .lock()
            .unwrap()
            .insert(key.clone(), TrackedUserTurn { user: recipe.clone(), waiting_for: ACTOR_REPLY });
        let guard = UserSupervisorGuard(&f.service, key);
        let live = vec![(sid.clone(), "synthetic-run".to_owned())];
        assert!(!f.service.hot_user_epilogue_unsettled(&live));
        assert!(f.service.hot_user_epilogue(&sid, Some("unrelated-wake")).is_err());
        f.service.store.enqueue_job_notification("job-wake", &sid, "job.bridge", "{}", 1).unwrap();
        let wake = f.service.hot_user_epilogue(&sid, Some("jinp_job-wake")).unwrap();
        assert_eq!(wake.user.input_id, "jinp_job-wake");
        assert!(f.service.hot_user_epilogue(&sid, Some("jinp_missing")).is_err());
        let saved = f.service.hot_user_epilogue(&sid, Some(&input)).unwrap();
        let saved = serde_json::from_slice(&serde_json::to_vec(&saved).unwrap()).unwrap();
        let restored = f.service.restore_user_epilogue(&sid, saved).unwrap();
        assert_eq!(restored.input_id, input);
        assert_eq!(restored.features, recipe.features);
        // SDK leaves the live list before terminal writes / the automatic handoff delay finish.
        assert!(f.service.hot_user_epilogue_unsettled(&[]));
        guard.waiting_for("quota_write");
        // A later live run with the same session id cannot take over a previous write.
        let text = f.service.transient_hot_blocker(&live).await.unwrap().unwrap();
        assert!(text.contains(&format!("session_id={sid}")) && text.contains("waiting_for=quota_write"), "{text}");
        drop(guard);
        assert!(!f.service.hot_user_epilogue_unsettled(&[]));
    }
}
