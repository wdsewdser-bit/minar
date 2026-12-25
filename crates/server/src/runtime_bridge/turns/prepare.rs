//! An accepted input on its way to the actor: it waits for its turn, the prefetch looks for what the turn will need,
//! and a model may be asked which tier it needs.

use super::*;
use crate::runtime_bridge::prefetch_context::PrefetchInputs;
use harness_providers::decision::{DecisionConfig, DecisionResult, TurnDecision};
use harness_runtime::{
    clock_util, prefetch, AcceptedInputChannels, InputDisposition, InputPolicy, ResolvedModelTarget,
};
use harness_types::auto_tier::{decision_input, AutoSelection, AutoTierMode, TierAdvice};
use std::time::Instant;

impl RuntimeService {
    /// Gives a stored input to the actor of its session. The rest of its turn runs in the background.
    pub(in crate::runtime_bridge) fn schedule_accepted_input(
        &self,
        session_id: &str,
        handle: SessionActorHandle,
        request: TurnRequest,
        policy: InputPolicy,
        device_id: DeviceId,
        skip_prefetch: bool,
    ) -> Result<()> {
        let preparation = Preparation::read(self, session_id, &request, skip_prefetch)?;
        let pending = PendingSubmission::new(Arc::clone(&self.pending_submissions), session_id.to_owned());
        // The caller serializes admission (update_gate or startup), not network preparation.
        let admission = handle.try_admit_turn(request, policy, device_id);
        tokio::spawn(preparation.run(handle, admission, pending));
        Ok(())
    }
}

/// One accepted input, with the settings of its session at that moment.
struct Preparation {
    service: RuntimeService,
    sid: String,
    input_id: String,
    message_id: harness_types::MessageId,
    blocks: Vec<Block>,
    text: String,
    /// The model or the tier that the user chose for this turn only.
    selector: Option<harness_types::ModelSelector>,
    skip_prefetch: bool,
    features: HarnessFeatures,
    tiers: TierRouterConfig,
    /// The tiers seen from the one that `selector` names.
    chosen_tiers: Option<TierRouterConfig>,
    workspace_root: PathBuf,
    tool_runner: Arc<SessionToolRunner>,
}

/// What a preparation knows before it asks a model.
struct Gathered {
    prefetch: PrefetchInputs,
    /// The end of the last answer. Which tier the next turn needs depends on it.
    last_answer: String,
    selection: Option<AutoSelection>,
    /// The prefetch cost more than it saved lately and is off.
    prefetch_off: bool,
    ledger_reminder: Option<String>,
}

/// A model says which tier the turn needs. In a shadow run the answer is only noted.
struct AutoTier {
    mode: AutoTierMode,
    shadow: bool,
    selection: AutoSelection,
}

impl Preparation {
    fn read(service: &RuntimeService, sid: &str, request: &TurnRequest, skip_prefetch: bool) -> Result<Self> {
        let (workspace_id, workspace_root, tool_runner) = {
            let sessions = service.sessions.lock().expect("sessions");
            let session = sessions.get(sid).ok_or_else(Error::not_found)?;
            (session.workspace_id.clone(), session.workspace_root.clone(), Arc::clone(&session.session_tool_runner))
        };
        let tiers_from = |tier| service.load_tier_config(sid, tier, Some(&workspace_id));
        let selector = request.override_selector.clone();
        let chosen = selector.as_ref().and_then(|selector| selector.tier);
        Ok(Self {
            service: service.clone(),
            sid: sid.to_owned(),
            input_id: request.input_id.clone().ok_or_else(Error::invalid)?,
            message_id: request.accepted_message_id.clone().ok_or_else(Error::invalid)?,
            blocks: request.user_content.clone(),
            text: request.user_input.clone(),
            selector,
            skip_prefetch,
            features: service.load_features("session", sid)?,
            tiers: tiers_from(Tier::Med)?,
            chosen_tiers: chosen.map(tiers_from).transpose()?,
            workspace_root,
            tool_runner,
        })
    }

    /// Prepares the turn when it comes, hands it to the actor and stays until its end is stored.
    async fn run(
        self,
        handle: SessionActorHandle,
        admission: std::result::Result<AcceptedInputChannels, RuntimeError>,
        pending: PendingSubmission,
    ) {
        let Some((prepared, reply)) = self.admitted(admission).await else { return };
        let active = match handle.snapshot().await {
            Ok(snapshot) => snapshot.active,
            Err(error) => {
                drop(prepared);
                return self.cancel(&error);
            }
        };
        let registry = Arc::clone(&self.service.registry);
        let start = clock_util::now(registry.clock.as_ref());
        let model = Arc::new(ProviderPrefetchModel {
            registry: Arc::clone(&registry),
            session_id: self.sid.clone(),
            workspace_root: self.workspace_root.clone(),
            timings: Arc::new(Mutex::new(PrefetchStageTimings {
                input_id: self.input_id.clone(),
                main_model: self.answering_model(&active),
                ..Default::default()
            })),
            tool_runner: Some(Arc::clone(&self.tool_runner)),
        });
        let config = registry.decision.config();
        let gather_start = Instant::now();
        let gathered = self.gather(&handle, config.auto_tier || config.auto_tier_shadow).await;
        let auto_tier = self.auto_tier(&config, gathered.selection, &active);
        {
            let mut timings = model.timings();
            timings.auto_mode = auto_tier.as_ref().map(|auto| auto.mode);
            timings.auto_off_checked = true;
            if gathered.prefetch_off {
                timings.skip_decision_reason = Some("net_negative_auto_off".into());
            }
            timings.collect_fs_ms = gathered.prefetch.fs_ms;
            timings.collect_db_ms = gathered.prefetch.db_ms;
            timings.collect_total_ms = gather_start.elapsed().as_millis() as u64;
        }
        // Exactly one decision call before a turn: the prefetch reads the same answer. It is made even for a first
        // turn and without prefetch. A tier that the user picked adds no question, except in a shadow run.
        let advice = match auto_tier {
            Some(auto) => {
                let decision = self.decide(&model, &active, &gathered.prefetch, &gathered.last_answer).await;
                Some(self.advice(auto, decision, &config))
            }
            None => None,
        };
        let prefetch_mode = registry.decision.config().prefetch_mode;
        let found = self.prefetch(&model, gathered.prefetch, start, advice.is_some()).await;
        let (slices, outcome_slices, mut notes, agent) = found
            .map(|found| (found.slices, found.outcome_slices, found.harness_notes, found.agent_meta))
            .unwrap_or_default();
        notes.extend(gathered.ledger_reminder.map(|text| ("ledger".into(), text)));

        let Self { service, sid, input_id, message_id, blocks, selector, features, .. } = self;
        let mut request = TurnRequest::new(crate::attachments::plain_text(&blocks))
            .with_input_id(input_id.clone())
            .with_content(blocks)
            .with_harness_notes(notes);
        request.accepted_message_id = Some(message_id);
        request.override_selector = selector;
        request.tier_advice = advice;
        request.prefetched_slices = slices;
        let user = Arc::new(UserEpilogue { input_id, features, prefetch_mode, slices: outcome_slices, agent });
        // A hot switch must see who waits for the end of this turn before the actor can start it.
        service.track_user_epilogue(&sid, &user);
        let _ = prepared.send(request);
        service.finish_user_reply(sid, handle, user, pending, reply).await;
    }

    /// Waits until the actor wants the input as a turn of its own. None: a running turn took it, or it will not run.
    async fn admitted(
        &self,
        admission: std::result::Result<AcceptedInputChannels, RuntimeError>,
    ) -> Option<(oneshot::Sender<TurnRequest>, TurnReply)> {
        let (disposition, prepared, reply) = match admission {
            Ok(channels) => channels,
            Err(error) => {
                self.cancel(&error);
                return None;
            }
        };
        match disposition.await {
            Ok(InputDisposition::Prepare) => return Some((prepared, reply)),
            Ok(InputDisposition::Injected | InputDisposition::Uncertain) => return None,
            Err(_) => {}
        }
        // An input whose actor is gone stays pending in the store: the next start of the service goes on with it.
        if let Ok(Err(error)) = reply.await {
            if !matches!(error, RuntimeError::ActorClosed) {
                self.cancel(&error);
            }
        }
        None
    }

    fn cancel(&self, reason: &RuntimeError) {
        cancel_input(&self.service.dispatcher, &self.sid, &self.input_id, reason);
    }

    /// The model that will answer, as "provider/model": tokens that the prefetch saves count at its price. A chosen
    /// model without its provider has no price.
    fn answering_model(&self, active: &ResolvedModelTarget) -> String {
        if let Some(model) = self.selector.as_ref().and_then(|selector| selector.explicit_model.as_ref()) {
            return if model.contains('/') { model.clone() } else { String::new() };
        }
        let chosen = self.chosen_tiers.clone().and_then(|tiers| TierRouter::new(tiers).ok());
        let target = chosen.as_ref().map_or(active, |router| router.active());
        format!("{}/{}", target.provider_id, target.model_id)
    }

    async fn gather(&self, handle: &SessionActorHandle, asks_for_tier: bool) -> Gathered {
        let touched_files = self.tool_runner.touched_files_snapshot();
        let prefetches = self.features.enable_prefetch && !self.skip_prefetch;
        // The actor window is authoritative after revert, squash and handoff. The message
        // table also contains discarded history and the newly enqueued (unprepared) input.
        let window = if asks_for_tier || prefetches {
            handle.context_snapshot().await.map(|context| context.window_messages).unwrap_or_default()
        } else {
            Vec::new()
        };
        let last_answer = if asks_for_tier { auto_selection::assistant_tail(&window) } else { String::new() };
        let recent_turns = if prefetches { prefetch_context::prefetch_recent_turns(&window) } else { Vec::new() };
        drop(window);
        let service = &self.service;
        let prefetch = collect_prefetch_bounded(
            &self.features,
            self.skip_prefetch,
            service.store.clone(),
            self.sid.clone(),
            self.workspace_root.clone(),
            touched_files,
            harness_runtime::prefetch_precise::has_explicit_request(&self.text),
            recent_turns,
            Arc::clone(&service.prefetch_slots),
        );
        let (store, registry) = (service.store.clone(), Arc::clone(&service.registry));
        let (sid, input_id) = (self.sid.clone(), self.input_id.clone());
        let stored = tokio::task::spawn_blocking(move || {
            let selection = auto_selection::load(&store, &sid);
            let prefetch_off = registry.check_prefetch_auto_off(&sid, Some(&input_id)).is_some();
            let reminder = ledger_nudge::reminder(&store, &sid, true).unwrap_or_else(|error| {
                eprintln!("ledger reminder unavailable: {error}");
                None
            });
            (selection, prefetch_off, reminder)
        });
        let (prefetch, stored) = tokio::join!(prefetch, stored);
        let (selection, prefetch_off, ledger_reminder) = stored.unwrap_or_default();
        Gathered { prefetch, last_answer, selection, prefetch_off, ledger_reminder }
    }

    /// Whether a model is asked for the tier of this turn. A choice of the user is never overruled.
    fn auto_tier(
        &self,
        config: &DecisionConfig,
        selection: Option<AutoSelection>,
        active: &ResolvedModelTarget,
    ) -> Option<AutoTier> {
        let mode = config.auto_tier_mode;
        let selection = selection.unwrap_or_else(|| AutoSelection::manual(active.tier, active.thinking));
        let followed = config.auto_tier && selection.enabled(mode) && self.selector.is_none();
        let shadow = config.auto_tier_shadow && !followed;
        (followed || shadow).then_some(AutoTier { mode, shadow, selection })
    }

    async fn decide(
        &self,
        model: &ProviderPrefetchModel,
        active: &ResolvedModelTarget,
        inputs: &PrefetchInputs,
        last_answer: &str,
    ) -> DecisionResult<TurnDecision> {
        let prompt = PrefetchPrompt {
            target: active.clone(),
            user_text: decision_input(active.tier, active.thinking, &self.text, last_answer),
            ledger_and_notes: inputs.ledger_and_notes.clone(),
            hot_files: inputs.hot_files.clone(),
            recent_text_turns: inputs.recent_turns.clone(),
            recent_tool_outputs: inputs.tool_outputs.clone(),
        };
        let start = Instant::now();
        let decision = model.request_merged(&prompt).await;
        let mut timings = model.timings();
        timings.decision_api_ms = start.elapsed().as_millis() as u64;
        timings.turn_decision = Some(decision.clone());
        decision
    }

    fn advice(&self, auto: AutoTier, decision: DecisionResult<TurnDecision>, config: &DecisionConfig) -> TierAdvice {
        let (direction, confidence, reason) = match decision {
            DecisionResult::Available(decision) => {
                let reason = match decision.direction.as_deref() {
                    Some("up") => "The long task needs deeper thinking",
                    Some("down") => "The hard part is done and the rest is simpler",
                    _ => "Stays as it is, so that a short follow-up does not lower it",
                };
                (decision.direction, decision.confidence, reason.to_owned())
            }
            DecisionResult::Unavailable(reason) => (None, None, reason),
        };
        TierAdvice {
            input_id: self.input_id.clone(),
            mode: auto.mode,
            suggested: None,
            suggested_thinking: None,
            baseline_tier: auto.selection.baseline_tier,
            baseline_thinking: auto.selection.baseline_thinking,
            score: confidence,
            reason,
            downgrade_confirmations: config.tier_downgrade_confirmations,
            shadow: auto.shadow,
            direction,
            confidence,
        }
    }

    /// Runs the prefetch and stores what it did and how long each stage took. After a question about the tier both
    /// share the budget that began at `start`: the user must not wait longer for the turn. None: it ran out.
    async fn prefetch(
        &self,
        model: &Arc<ProviderPrefetchModel>,
        inputs: PrefetchInputs,
        start: tokio::time::Instant,
        shares_budget: bool,
    ) -> Option<prefetch::PrefetchOutcome> {
        let router = TierRouter::new(self.tiers.clone()).ok()?;
        let (dispatcher, clock) = (&self.service.dispatcher, &self.service.registry.clock);
        let prefetcher =
            SmartSlicePrefetcher::new(model.clone(), Arc::new(NoopPrefetchEvents)).with_clock(Arc::clone(clock));
        let run_start = Instant::now();
        let work = prefetcher.run(
            &self.features,
            &router,
            PrefetchInput {
                input_id: InputId::new(&self.input_id),
                skip_prefetch: self.skip_prefetch,
                workspace_root: self.workspace_root.clone(),
                ledger_and_notes: inputs.ledger_and_notes,
                hot_files: inputs.hot_files,
                recent_text_turns: inputs.recent_turns,
                recent_tool_outputs: inputs.tool_outputs,
                user_text: self.text.clone(),
            },
        );
        let outcome = if shares_budget {
            clock_util::timeout_at(clock.as_ref(), start + prefetch::HARD_TIMEOUT, work).await.ok()
        } else {
            Some(work.await)
        };
        let Some(mut outcome) = outcome else {
            self.note("prefetch.timeout", json!({"input_id":self.input_id,"reason":"shared_pre_turn_deadline"}));
            return None;
        };
        let run_ms = run_start.elapsed().as_millis() as u64;
        prefetch_next::annotate_completion(&model.timings, &mut outcome.event);
        if let Err(error) = commit_persistent_event(dispatcher, &self.sid, None, &outcome.event) {
            record_runtime_error(dispatcher, &self.sid, None, "prefetch.event", &error.to_string());
        }
        if self.features.enable_prefetch && !self.skip_prefetch {
            let mut timings = model.timings().clone();
            timings.prefetch_run_ms = run_ms;
            timings.materialize_ms = run_ms.saturating_sub(
                timings.rules_ms
                    + timings.decision_api_ms
                    + timings.low_locate_ms
                    + timings.locate_ms
                    + timings.subagent_duration_ms,
            );
            timings.total_ms = clock_util::elapsed(clock.as_ref(), start).as_millis() as u64;
            timings.action = format!("{:?}", outcome.action).to_lowercase();
            if timings.resolved_path.is_empty() {
                timings.resolved_path = if timings.action == "skipped" { "skipped" } else { "fallback" }.into();
            }
            self.note("prefetch.timing", serde_json::to_value(&timings).unwrap_or(Value::Null));
        }
        Some(outcome)
    }

    fn note(&self, kind: &str, payload: Value) {
        observe_event(&self.service.dispatcher, &self.sid, kind, None, payload, None, auth::now_ms());
    }
}
