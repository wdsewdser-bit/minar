//! A step on its way to a channel: the run it belongs to, how it is announced, and what every channel does alike.

use super::*;
use crate::bridge_mcp::{window::WindowTurn, PinnedBridgeCatalog};
use crate::text_picture::{request::draw_texts, Reader};
use harness_runtime::StepDispatch;
use harness_types::{UsageBillingProfile as Profile, WindowMode};

/// An announced step. A channel turns it and its request into the events of an answer.
pub(super) struct Step {
    pub(super) plan: StepPlan,
    pub(super) child: Option<Arc<subagent::api::Execution>>,
    pub(super) ids: StepIds,
    pub(super) identity: StepIdentity,
    live_state: Arc<Mutex<TurnLiveState>>,
    /// The model gets large texts as pictures.
    text_pictures: Option<Reader>,
    handoff_pictures: Option<Reader>,
    active_handoff_plans: Vec<crate::text_picture::handoff::Plan>,
    /// The programs that the model wrote go as pictures too.
    pub(super) program_pictures: bool,
    /// The session itself runs in Ultra mode. Always false for a child.
    pub(super) ultra_root: bool,
    /// The rule that the user confirmed for the session. Always none for a child.
    pub(super) rule: Option<session_constraint::SessionConstraint>,
}

impl Step {
    /// Announces the step. The start of a run is stored before any request leaves.
    pub(super) async fn begin(
        plan: StepPlan,
        child: Option<Arc<subagent::api::Execution>>,
        dispatch: Option<&StepDispatch>,
        request: &mut PreparedRequest,
    ) -> StepResult<Self> {
        // The rules go in at the wire boundary, after routing and the epoch-locked system layers.
        let ultra_root = child.is_none() && append_ultra_rules(request, plan.store.as_ref());
        let ids = StepIds {
            session: request.session_id.as_str().to_owned(),
            run: request.run_id.as_str().to_owned(),
            step: request.step_id.as_str().to_owned(),
        };
        let (live_state, first_step) = join_turn(&plan, &ids);
        let identity = identity_of(&plan, request);
        let mut step = Self {
            plan,
            child,
            ids,
            identity,
            live_state,
            text_pictures: None,
            handoff_pictures: None,
            active_handoff_plans: Vec::new(),
            program_pictures: false,
            ultra_root,
            rule: None,
        };
        step.place_images(request);
        if let Some(reason) = &step.plan.fallback_reason {
            step.warn(json!({"code":"PROVIDER_FALLBACK","message":reason})).await;
        }
        if first_step {
            step.record_run_start(request).await?;
        }
        step.load_rule()?;
        if let Some(dispatch) = dispatch {
            step.place_inputs(dispatch, request);
        }
        let by_bridge = step.plan.auto_handoff.as_ref().is_some_and(|wake| !wake.by_actor);
        if by_bridge && step.plan.channel != ChannelKind::ClaudeSdk {
            return Err(ProviderError::Protocol { message: "Automatic handoff requires Claude SDK".into() });
        }
        step.join_team();
        Ok(step)
    }

    pub(super) fn store(&self) -> Option<&Store> {
        self.plan.store.as_ref()
    }

    pub(super) fn context_window(&self) -> Option<u64> {
        Some(self.plan.window.tokens)
    }

    /// Tells the user about something unusual in this step.
    pub(super) async fn warn(&self, payload: Value) {
        warn(&self.plan.dispatcher, &self.ids.session, &self.ids.run, payload).await;
    }

    /// Keeps this request as the base of children that fork this turn. `no_fork` says why they cannot;
    /// `catalog` is what a Claude bridge really offered.
    pub(super) fn remember_parent(
        &self,
        request: &PreparedRequest,
        no_fork: Option<&str>,
        catalog: Option<PinnedBridgeCatalog>,
    ) {
        let snapshot = crate::cache_keepalive::ParentTurnSnapshot {
            run_id: request.run_id.clone(),
            provider_id: request.provider_id.0.clone(),
            model_id: request.model_id.clone(),
            tier: request.tier,
            thinking: request.thinking,
            system_layers: request.system_layers.clone(),
            tools_schema: request.tools_schema.clone(),
            sealed_at_ms: auth::now_ms(),
            supports_fork: no_fork.is_none(),
            fallback_reason: no_fork.map(str::to_owned),
            catalog,
        };
        self.plan.keeper.parents.lock().expect("cache parents").insert(self.ids.session.clone(), snapshot);
    }

    /// The tools of a turn with those of its window, on a channel whose client runs the loop of its model by itself.
    /// `in_turn`: the model may ask for a new window before the turn is over, and the actor then ends the step of the
    /// client. Otherwise the next window begins with the next turn. The line is the one of the system prompt that names the
    /// tools.
    pub(super) async fn window_of_client(
        &self,
        catalog: PinnedBridgeCatalog,
        features: Option<&HarnessFeatures>,
        in_turn: bool,
    ) -> (PinnedBridgeCatalog, Option<String>, Option<Arc<WindowTurn>>) {
        let Some(store) = self.store() else {
            let line = harness_context::tool_surface_line(&*catalog.tools);
            return (catalog, Some(line), None);
        };
        let (plan, sid) = (&self.plan, &self.ids.session);
        let mode = if in_turn { WindowMode::Actor } else { WindowMode::BetweenTurns };
        // As in `WindowTurn::with_thresholds`.
        let numbered = in_turn && features.is_some_and(|features| features.numbered_experience);
        let mistake_notes = machine_mistake_notes_enabled(store);
        let pinned = plan.bridge_mcp.pin_window_tools(sid, &catalog, mode, mistake_notes, numbered);
        let Some((catalog, mistake_notes)) = pinned else {
            let (catalog, line) = self.keep_catalog(catalog).await;
            return (catalog, line, None);
        };
        let (catalog, line) = self.keep_catalog(catalog).await;
        let mut window = WindowTurn::automatic(
            catalog.id.clone(),
            sid.clone(),
            self.ids.run.clone(),
            store.clone(),
            plan.dispatcher.clone(),
            self.context_window(),
        )
        .with_mistake_trial(mistake_notes)
        .with_route(
            self.identity.provider_id.clone(),
            self.identity.model_id.clone(),
            plan.auto_handoff.clone(),
        );
        if let Some(features) = features {
            window = if in_turn {
                plan.bridge_mcp.window_in_turn(window, features)
            } else {
                window.with_thresholds(features)
            };
        }
        (catalog, line, Some(Arc::new(window)))
    }

    /// Notes, when it is called, that the model has begun to work on these messages. They are those of the actor: a note
    /// for this one request is not in the next one. So ask for this, and for `unread_from`, before a note goes in.
    pub(super) fn reads(&self, messages: &[Message]) -> impl FnOnce() + Send + 'static {
        let (live, last) = (Arc::clone(&self.live_state), messages.last().map(|message| message.id.clone()));
        move || live.lock().expect("live_state").read = last
    }

    /// Where the messages of the actor begin that the model of a conversation has not read, which goes on inside a turn:
    /// its prompt is only what is there. `None` in the first step, and when a step only runs again.
    pub(super) fn unread_from(&self, messages: &[Message]) -> Option<usize> {
        let read = self.live_state.lock().expect("live_state").read.clone()?;
        let from = messages.iter().rposition(|message| message.id == read)? + 1;
        (!native_user_text(&messages[from..]).is_empty()).then_some(from)
    }

    /// The answer as the actor reads it: who answers comes first and is stored with the message. The live message
    /// grows on the way.
    pub(super) fn into_events(self, answer: ModelStream) -> ModelStream {
        let live = LiveBridgeStream::new(answer, self.plan.dispatcher, self.ids, self.live_state, &self.identity);
        let item = harness_types::NativeItem {
            backend: self.identity.kind.clone(),
            kind: "request_backend".into(),
            payload: json!(self.identity),
        };
        let identity = futures_util::stream::once(async move { Ok(ModelEvent::NativeItemCaptured { item }) });
        Box::pin(identity.chain(live.into_stream()))
    }

    /// The images of tools go only to a model and a channel that can see them. Elsewhere a line of text stands for each.
    fn place_images(&mut self, request: &mut PreparedRequest) {
        let plan = &self.plan;
        let delivery = tool_images::delivery(&plan.cap_table, &plan.entry, plan.channel, &request.model_id);
        let visible = delivery != ImageDelivery::Nowhere;
        if !visible {
            tool_images::downgrade(request);
        }
        plan.bridge_mcp.set_image_delivery(&self.ids.session, plan.store.clone(), visible);
        let model = &request.model_id;
        let features = plan.store.as_ref().and_then(|store| session_features(store, &self.ids.session).ok().flatten());
        self.handoff_pictures = features
            .as_ref()
            .filter(|f| delivery == ImageDelivery::Everywhere && f.sends_handoff_pictures_to(model))
            .map(|f| Reader::new(model, f.picture_style(model)));
        let selected = features.as_ref().is_some_and(|f| f.picture_model_selected(model));
        let features = features.filter(|features| visible && features.sends_pictures_to(model));
        self.program_pictures = features.as_ref().is_some_and(|features| features.program_pictures);
        self.text_pictures = features.map(|features| {
            let enabled = std::env::var("MINAR_ASTRA_SINGLE_PAGE").as_deref() == Ok("1");
            Reader::for_tools(model, &plan.expanded_model, features.picture_style(model), enabled)
        });
        plan.bridge_mcp.set_text_pictures(&self.ids.session, self.text_pictures);
        plan.bridge_mcp.set_program_pictures(&self.ids.session, self.program_pictures);
        if delivery == ImageDelivery::Everywhere && selected {
            // The choice and style are set at assembly, not re-evaluated in the middle of a cached window.
            self.active_handoff_plans =
                plan.store
                    .as_ref()
                    .filter(|_| {
                        request.messages.iter().flat_map(|m| &m.blocks).any(
                            |block| matches!(block, Block::HarnessNote { source, .. } if source == "context_window"),
                        )
                    })
                    .map(|store| crate::text_picture::handoff::Plan::load(store, &self.ids.session))
                    .unwrap_or_default();
            self.active_handoff_plans.retain(|saved| saved.compatible_model(model)
                && request.messages.iter().any(|message| message.source == Provenance::CoreSynthetic
                    && message.blocks.iter().any(|block|
                        matches!(block, Block::HarnessNote { source, text } if source == "context_window" && saved.matches(text)))));
        }
        let lookup = !self.active_handoff_plans.is_empty()
            || (plan.channel == ChannelKind::ClaudeSdk
                && plan
                    .store
                    .as_ref()
                    .is_some_and(|store| crate::text_picture::handoff::sdk_active(store, &self.ids.session)));
        plan.bridge_mcp.set_handoff_pictures(&self.ids.session, self.handoff_pictures, lookup);
    }

    /// Large texts become pictures in the last moment, so that everything else that reads the request finds the texts.
    pub(super) async fn draw_texts(&self, mut request: PreparedRequest) -> StepResult<PreparedRequest> {
        let reader = self.text_pictures;
        // A retained older catalog might not yet advertise exact lookup. Never omit
        // keys/archival values until the model can recover them through that catalog.
        let plans = self.active_handoff_plans.clone();
        let has_lookup = request.tools_schema["tools"].as_array().is_some_and(|tools| {
            tools.iter().any(|tool| {
                tool["name"] == "ledger_read" && tool["parameters"]["properties"]["stored_keys"].is_object()
            }) && tools.iter().any(|tool| tool["name"] == "history")
        });
        if reader.is_none() && (plans.is_empty() || !has_lookup) {
            return Ok(request);
        }
        let window = self.context_window();
        let programs = self.program_pictures;
        let drawn = tokio::task::spawn_blocking(move || {
            let handoff = has_lookup.then_some(plans.as_slice());
            draw_texts(&mut request, reader, window, programs, handoff, |name| {
                crate::bridge_mcp::window::tool(name) || name == harness_tools::mcp::lazy::DISCOVER
            });
            request
        });
        drawn.await.map_err(|error| ProviderError::Protocol { message: format!("texts as pictures: {error}") })
    }

    /// If this write fails, the request must not go out: a restart would send it a second time.
    async fn record_run_start(&self, request: &PreparedRequest) -> StepResult<()> {
        let payload = json!({
            "run_id": self.ids.run,
            "input_ids": Vec::from_iter(self.answered_input(request)),
            "tier": request.tier,
            "backend": request.provider_id.as_str(),
            "model": request.model_id,
            "thinking": request.thinking,
        });
        persistence::commit_stream_event(
            &self.plan.dispatcher,
            &self.ids.session,
            "run.started",
            &self.ids.run,
            payload,
        )
        .await
        .map_err(|error| ProviderError::Protocol { message: format!("could not persist run start: {error}") })
    }

    /// The accepted input this run answers. The event comes before the outcome of the actor, so the id is read from
    /// the message and not from a counter of the actor.
    fn answered_input(&self, request: &PreparedRequest) -> Option<String> {
        use rusqlite::OptionalExtension;
        let is_input =
            |m: &&Message| m.starts_user_turn() || m.native_items.iter().any(|i| i.kind == "job_notification");
        let message = request.messages.iter().rev().find(is_input)?;
        let ingress = message.native_items.iter().find(|i| i.backend == "harness" && i.kind == "ingress_input");
        if let Some(id) = ingress.and_then(|item| item.payload.as_str()) {
            return Some(id.to_owned());
        }
        let stored = self.store()?.read_with(|c| {
            Ok(c.query_row(
                "SELECT json_extract(payload_json,'$.input_id') FROM event WHERE stream_id=?1 AND type='input.enqueued' AND json_extract(payload_json,'$.message_id')=?2 ORDER BY gseq DESC LIMIT 1",
                (&self.ids.session, message.id.as_str()),
                |row| row.get(0),
            )
            .optional()?)
        });
        stored.ok().flatten()
    }

    /// Inputs that arrived at a tool boundary of this turn: an API request carries them, a CLI must not get them twice.
    /// For a child on a CLI this step starts because of them.
    fn place_inputs(&self, dispatch: &StepDispatch, request: &mut PreparedRequest) {
        if self.plan.channel.calls_tools_itself() && self.child.is_none() {
            dispatch.remove_planned_messages(&mut request.messages);
            return;
        }
        // Such a reply of the user skips the normal preparation of a turn. A child gets inputs only from Harness, and
        // those answer no blocked task. The reminder is for this request only, not for the stored message.
        let store = self.store().filter(|_| self.child.is_none());
        if let Some(Ok(Some(text))) = store.map(|store| ledger_nudge::reminder(store, &self.ids.session, false)) {
            push_note(request, format!("ledger-{}-{}", self.ids.run, self.ids.step), "ledger", text);
        }
    }

    /// The prompt of a client holds the inputs of a child and goes out now. No other turn of a client has any.
    pub(super) fn begin_inputs(&self, dispatch: Option<&StepDispatch>) -> StepResult<()> {
        dispatch.filter(|_| self.child.is_some()).map_or(Ok(()), StepDispatch::begin)
    }
}

/// The live state of the turn, and whether this is its first step. A turn over AGY keeps the route of that step.
fn join_turn(plan: &StepPlan, ids: &StepIds) -> (Arc<Mutex<TurnLiveState>>, bool) {
    let live_state = {
        let mut turns = plan.live_states.lock().expect("run_live");
        let new = || Arc::new(Mutex::new(TurnLiveState::new(&ids.session, format!("msg_{}", ids.run))));
        Arc::clone(turns.entry(ids.run.clone()).or_insert_with(new))
    };
    let mut live = live_state.lock().expect("live_state");
    if plan.channel.is_agy() {
        live.agy_gateway_route = Some(plan.channel == ChannelKind::AgyGateway);
    }
    let first_step = !std::mem::replace(&mut live.run_started_emitted, true);
    drop(live);
    (live_state, first_step)
}

fn identity_of(plan: &StepPlan, request: &PreparedRequest) -> StepIdentity {
    let entry = &plan.entry;
    let (route, billing_profile) = if plan.channel == ChannelKind::ChatGpt {
        ("chatgpt_oauth", Profile::ChatGptSubscription)
    } else {
        ("api", harness_providers::direct_usage_billing_profile(&entry.kind, &entry.base_url))
    };
    StepIdentity {
        provider_id: entry.id.clone(),
        kind: entry.kind.clone(),
        ttl_secs: plan.keeper_policy.ttl_secs,
        model_id: request.model_id.clone(),
        effective_model_id: plan.expanded_model.clone(),
        // After a fallback the bucket of the request still belongs to the refused route. Only the meter corrects it:
        // accounting never changes the preparation, the checks or the route of a request.
        quota_bucket_id: if plan.fallback_reason.is_some() {
            harness_providers::resolve_quota_bucket(&request.provider_id, &plan.expanded_model, None, None)
        } else {
            request.quota_bucket_id.clone()
        },
        window: StepWindow::from(plan.window),
        thinking: request.thinking,
        route: route.to_owned(),
        billing_profile,
        session_constraint_revision: None,
    }
}

/// Whether the model has begun to answer. Before that, its client reports who answers.
pub(super) fn model_answers(event: &StepResult<BackendEvent>) -> bool {
    matches!(event, Ok(BackendEvent::Model(event)) if !matches!(event, ModelEvent::NativeItemCaptured { .. }))
}

/// Adds a note to this one request. The stored conversation does not get it.
pub(super) fn push_note(request: &mut PreparedRequest, id: String, source: &str, text: String) -> Message {
    let note = Message {
        id: harness_types::MessageId::new(id),
        seq: request.messages.last().map_or(1, |m| m.seq + 1),
        role: Role::User,
        blocks: vec![Block::HarnessNote { source: source.into(), text }],
        source: Provenance::CoreSynthetic,
        extracted_notes: vec![],
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        is_pinned: false,
        complete: true,
        native_items: vec![],
    };
    request.messages.push(note.clone());
    note
}
