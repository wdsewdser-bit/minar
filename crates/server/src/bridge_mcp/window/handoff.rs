//! The switch itself: the boundary where it may happen, the packet for the next window, and the commit.

use super::*;

pub(super) const SWITCH: &str = "context.bridge_handoff";
/// A native API channel opened a fresh window inside a run.
pub(super) const API_WINDOW: &str = "context.api_window";
/// The model reads it with the results of the finished batch. The next window would never see it.
const MESSAGE_WAITS: &str = "a message for you has just arrived";
/// How long no other call may begin or end until the calls of a reply count as complete.
const REPLY_QUIET: std::time::Duration = std::time::Duration::from_millis(400);

#[derive(Clone)]
pub(super) struct Pending {
    pub(super) token: String,
    pub(super) epoch: String,
    pub(super) old: String,
    pub(super) forced: bool,
    pub(super) resume: bool,
    pub(super) tokens: u64,
    pub(super) first_sdk_request: Option<BridgeFirstRequestMetrics>,
    pub(super) compressed_handoff: bool,
}

pub(super) fn unsafe_boundary_reason(reg: &SessionMcpRegistration) -> Option<String> {
    if reg.turn_cancel.lock().expect("turn_cancel").is_cancelled() {
        return Some("the run was cancelled".into());
    }
    if reg.activity.is_active() {
        return Some("a foreground tool call is still active".into());
    }
    reg.tool_runner.window_handoff_block_reason()
}

/// A switch that the gate let through.
struct Candidate {
    /// The window that is left.
    old: String,
    /// The turn after this one, which nobody started by hand.
    automatic: bool,
    /// A child goes on after it was stopped.
    resume: bool,
    /// The old window cannot go on: the hard limit, a resumed child, or a refusal by the safety check of the provider.
    forced: bool,
    /// The model asked for it.
    asked: bool,
    /// Nobody asked, but a new window costs less than to go on.
    economic: bool,
}

enum Gate {
    Stay(Value),
    Go(Candidate),
}

struct Packet {
    standing: String,
    /// The numbered notes that fit; empty without them.
    experience: String,
    stored: harness_store::stored_values::StoredValues,
    ledger: String,
    snippets: String,
    actions: Value,
}

/// Images go along when the next step needs them, or when no ledger says what the next step is.
fn needs_images(entries: &[Value]) -> bool {
    entries.is_empty()
        || entries.iter().any(|e| {
            let step = e["next_step"].as_str().unwrap_or_default().to_lowercase();
            matches!(e["status"].as_str(), Some("in_progress" | "blocked"))
                && ["image", "screenshot", "photo", "图片", "截图", "图像", "附图", "看图"]
                    .iter()
                    .any(|word| step.contains(word))
        })
}

impl WindowTurn {
    /// The end of one complete tool batch on a native API window.
    pub(in crate::bridge_mcp) async fn boundary(
        &self,
        reg: &SessionMcpRegistration,
        boundary: &WindowBoundary,
    ) -> WindowVerdict {
        let mut state = self.state.lock().await;
        state.window.tokens = boundary.input_tokens;
        if state.window.requests == 0 && boundary.input_tokens > 0 {
            state.window.opening_tokens = Some(boundary.input_tokens);
        }
        state.window.requests = state.window.requests.saturating_add(1);
        state.high_context_hint_sent = false;
        // A request belongs to one tool batch.
        let requested = std::mem::take(&mut state.requested);
        let ledger_failed = std::mem::take(&mut state.batch_ledger_failed);
        state.model_requested = false;
        if boundary.hard {
            return WindowVerdict::Switch;
        }
        let mut notice = None;
        if requested && ledger_failed {
            notice = Some(LEDGER_BATCH_FAILED.to_owned());
        } else if requested {
            let reason = boundary
                .blocked
                .clone()
                .or_else(|| unsafe_boundary_reason(reg))
                .or_else(|| self.voluntary(&state.window, true).unwrap_or_else(Some));
            match reason {
                None => return WindowVerdict::Switch,
                Some(reason) => {
                    notice = self
                        .reject_at_boundary(&state.window.native, &reason)
                        .ok()
                        .and_then(|v| v["switch_rejected"].as_str().map(str::to_owned))
                }
            }
        }
        if boundary.forced || state.window.force_asked {
            if !state.window.force_asked && !self.fresh(&state.window.native).unwrap_or(false) {
                state.window.force_asked = true;
                return WindowVerdict::Stay(Some(NEED_LEDGER.to_owned()));
            }
            return WindowVerdict::Switch;
        }
        WindowVerdict::Stay(notice)
    }

    /// A command line client does not say when its model answers again, but it runs no tool for a while before that.
    /// `idle` is how long none ran until this call. A failed ledger write only blocks a switch in its own reply.
    pub(in crate::bridge_mcp) async fn begin_client_call(&self, idle: Option<std::time::Duration>) {
        if self.kind() == WindowKind::ApiInTurn && idle.is_some_and(|idle| idle >= REPLY_QUIET) {
            self.state.lock().await.batch_ledger_failed = false;
        }
    }

    /// The model of a command line client asked for a new window. The client runs its loop by itself, so its step has to
    /// end first. It asks its model again as soon as it has every result of the reply: the caller keeps this one back
    /// until the other calls are done. `Some`: the window stays, and why.
    pub(in crate::bridge_mcp) async fn end_client_step(&self, reg: &SessionMcpRegistration) -> Option<String> {
        let step = reg.turn_jobs.as_ref().filter(|_| self.kind() == WindowKind::ApiInTurn)?;
        // The request counts once the step ends for it. Until then the user may stop the turn.
        self.state.lock().await.requested = false;
        reg.activity.wait_quiet(REPLY_QUIET).await;
        let mut state = self.state.lock().await;
        let refused = if state.batch_ledger_failed {
            Some(LEDGER_BATCH_FAILED.to_owned())
        } else {
            unsafe_boundary_reason(reg).or_else(|| self.voluntary(&state.window, true).unwrap_or_else(Some))
        };
        let Some(reason) = refused else {
            state.requested = true;
            step.stop_provider_step();
            return None;
        };
        state.model_requested = false;
        let refusal = self.reject_at_boundary(&state.window.native, &reason).ok()?;
        refusal["switch_rejected"].as_str().map(str::to_owned)
    }

    /// Open the next window's state and build its first message from the same sources as Claude's.
    pub(in crate::bridge_mcp) async fn switched(
        &self,
        reg: &SessionMcpRegistration,
        retained: &[(String, Value)],
    ) -> String {
        let mut state = self.state.lock().await;
        let old = state.window.native.clone();
        let rollovers = state.rollovers.saturating_add(1);
        let native = format!("{}#{}", self.run, auth::random_secret().unwrap_or_else(|_| rollovers.to_string()));
        if let Err(error) = self.event(API_WINDOW, json!({"native":old,"new_native_session":native})) {
            eprintln!("could not record the native window switch: {error}");
        }
        *state = State {
            rollovers,
            degraded: state.degraded,
            window: Window { native, run: self.run.clone(), ..Window::default() },
            ..State::default()
        };
        drop(state);
        self.first_message_of_actor(reg, retained).await
    }

    /// The first message of a window that the actor opens. The model calls in `retained` are still there.
    pub(super) async fn first_message_of_actor(
        &self,
        reg: &SessionMcpRegistration,
        retained: &[(String, Value)],
    ) -> String {
        match self.handoff_prompt(reg, retained).await {
            Ok(prompt) => prompt,
            Err(error) => {
                eprintln!("native handoff prompt unavailable: {error}");
                format!("[Harness context handoff: continue the current task]\nRead ledger_read before continuing.{HANDOFF_NEXT}")
            }
        }
    }

    pub(super) async fn handoff_prompt(
        &self,
        reg: &SessionMcpRegistration,
        retained: &[(String, Value)],
    ) -> Result<String, String> {
        // Mistake notes already travel in the system memory tower.
        let Packet { mut standing, experience, stored, ledger, snippets, mut actions } =
            self.packet(reg, &self.run, self.entries(None)?, false).await?;
        let actions_for_keys = actions.clone();
        // Calls still present as retained messages are not sent twice.
        if let Some(actions) = actions.as_array_mut() {
            actions.retain(|action| {
                !retained.iter().any(|(name, input)| {
                    action["name"] == name.as_str()
                        && action["input"].as_str().and_then(|s| serde_json::from_str::<Value>(s).ok()).as_ref()
                            == Some(input)
                })
            });
        }
        if !standing.is_empty()
            && retained.iter().any(|(name, input)| {
                name.ends_with("ledger_append") && input["standing"].as_str() == Some(standing.as_str())
            })
        {
            standing = "(the standing field of your ledger_append call above)".into();
        }
        let actions_text = actions.to_string();
        let sections = [
            "(the request kept in the messages above)",
            "(carried in the system memory tower)",
            &ledger,
            &snippets,
            &actions_text,
        ];
        let plain_experience = join_experience(&experience, &stored);
        let prompt = prepare_prompt(sections, &standing, &plain_experience, None, 1).0;
        if let Some(reader) = reg.handoff_pictures {
            if let Some((plan, _)) =
                hybrid_plan(&prompt, sections, &standing, &experience, &stored, &actions_for_keys, None, 1, reader)
            {
                // The actor stores the original exact text. The wire step matches its hash before drawing.
                plan.remember(&self.store, &self.session);
            }
        }
        Ok(prompt)
    }

    /// No switch, and why. Keep ids and counts out: the host classifies errors by their text.
    pub(super) fn declined(reason: &str) -> Value {
        json!({"switch":false,"reason":reason})
    }

    pub(super) fn reject_at_boundary(&self, native: &str, reason: &str) -> Result<Value, String> {
        let message = format!("Context switch cancelled at the tool boundary: {reason}. Continue in this window; request a switch again only when ready.");
        self.event("context.bridge_handoff_cancelled", json!({"native":native,"message":message}))?;
        Ok(json!({"switch":false,"reason":reason,"switch_rejected":message}))
    }

    /// Leaves the window when that is possible now: checks, collects the first message of the next one, and waits for the commit.
    pub(super) async fn prepare(&self, reg: &SessionMcpRegistration, args: &Value) -> Result<Value, String> {
        let mut state = self.state.lock().await;
        if matches!(args["op"].as_str(), Some("prepare" | "complete")) {
            // The bridge asks again, so the last plan never reached it.
            state.pending = None;
        }
        let answer = self.plan(reg, &mut state, args).await?;
        // Otherwise the request of the model stays open: until the commit, or until the model hears why there is none.
        if ["switch_rejected", "ledger_rejected", "need_ledger"].iter().any(|refusal| answer.get(refusal).is_some()) {
            state.requested = false;
        }
        Ok(answer)
    }

    async fn plan(&self, reg: &SessionMcpRegistration, state: &mut State, args: &Value) -> Result<Value, String> {
        let candidate = match self.gate(reg, state, args)? {
            Gate::Stay(answer) => return Ok(answer),
            Gate::Go(candidate) => candidate,
        };
        let actor = reg.actor.as_ref().and_then(|actor| actor.upgrade()).ok_or("No session actor")?;
        let preview = actor.bridge_handoff(self.run.clone(), None, None).await.map_err(|e| e.to_string())?;
        let entries = self.entries(None)?;
        if candidate.economic
            && !entries
                .iter()
                .any(|e| e["status"] == "in_progress" && e["next_step"].as_str().is_some_and(|s| !s.trim().is_empty()))
        {
            return Ok(json!({"switch":false}));
        }
        let include_images = candidate.resume || (!candidate.automatic && needs_images(&entries));
        let epoch = required(&preview, "epoch_id", 120)?.to_owned();
        let (prompt, first_sdk_request, pictures, compressed_handoff) =
            self.first_message(reg, &candidate, &preview, entries, &args["messages"]).await?;
        if candidate.economic && !cheaper_to_rebuild(state.window.tokens, &prompt) {
            return Ok(json!({"switch":false}));
        }
        self.keep_old_reference(&candidate.old)?;
        if candidate.economic {
            self.event(
                "context.economic_handoff",
                json!({"reason":"cheaper_to_rebuild",
                "window_tokens":state.window.tokens,"prompt_tokens":harness_context::estimate_tokens(&prompt)}),
            )?;
        }
        if candidate.asked {
            state.model_requested = true;
        }
        let token = auth::random_secret().map_err(|e| e.to_string())?;
        state.pending = Some(Pending {
            token: token.clone(),
            epoch,
            old: candidate.old.clone(),
            forced: candidate.forced,
            resume: candidate.resume,
            tokens: state.window.tokens,
            first_sdk_request,
            compressed_handoff,
        });
        Ok(
            json!({"switch":true,"token":token,"prompt":prompt,"pictures":pictures,"include_images":include_images,"limit_tokens":self.limit,"old":candidate.old}),
        )
    }

    /// Whether the window may be left now. Every "no" is an answer that the host of the bridge knows.
    fn gate(&self, reg: &SessionMcpRegistration, state: &mut State, args: &Value) -> Result<Gate, String> {
        let automatic = args["op"] == "prepare_auto";
        let old = if automatic {
            &self.after_turn.as_ref().ok_or("No authorized automatic handoff")?.native
        } else {
            required(args, "native", 100)?
        };
        let resume = args["op"] == "prepare_resume";
        // The provider's safety classifier rejected the old window's context: switch unconditionally,
        // skipping the budget, level and ledger-freshness gates (the old window can no longer be used).
        let safety = args["op"] == "prepare_safety";
        if safety {
            if state.pending.is_some() {
                return Ok(Gate::Stay(Self::declined("another window switch is already in progress")));
            }
            if state.window.native != old {
                state.window = Window { native: old.into(), ..Window::default() };
            }
            self.persist(&state.window)?;
        }
        if resume && !self.resume_past_the_force_line(state, old, args)? {
            return Ok(Gate::Stay(json!({"switch":false})));
        }
        if state.window.native != old || state.pending.is_some() {
            return Ok(Gate::Stay(Self::declined(if state.pending.is_some() {
                "another window switch is already in progress"
            } else {
                "the request came from a window that is no longer current"
            })));
        }
        let explicit = !automatic && !resume && !safety && state.requested;
        let ledger_rejected = explicit && state.batch_ledger_failed;
        if explicit {
            state.model_requested = false;
        }
        let message_waits = (args["message_waits"] == true).then(|| MESSAGE_WAITS.to_owned());
        if let Some(reason) = unsafe_boundary_reason(reg).or(message_waits) {
            if explicit && !ledger_rejected {
                return self.reject_at_boundary(old, &reason).map(Gate::Stay);
            }
            return Ok(Gate::Stay(if ledger_rejected {
                json!({"switch":false,"ledger_rejected":LEDGER_BATCH_FAILED})
            } else {
                Self::declined(&reason)
            }));
        }
        if automatic && !self.wake_is_valid(self.after_turn.as_ref().expect("automatic wake"))? {
            return Ok(Gate::Stay(Self::declined("a new message arrived, or the session changed after the last turn")));
        }
        let hard = !automatic && !resume && !safety && state.window.tokens >= self.limit;
        if hard && state.failed_hard_native.as_deref() == Some(old) {
            return Ok(Gate::Stay(json!({"switch":false})));
        }
        let level = self.level(state.window.tokens);
        let rejected = if explicit && !ledger_rejected { self.voluntary(&state.window, true)? } else { None };
        let requested = automatic || (explicit && !ledger_rejected && rejected.is_none());
        if let Some(limit) = self.rollover_budget.filter(|_| !safety) {
            if self.child_must_stop(state) {
                if level == 3 {
                    // Let a stalled window record its progress before judging it.
                    if state.rollovers < limit && !state.window.force_asked && !self.fresh(old)? {
                        state.window.force_asked = true;
                        self.persist(&state.window)?;
                        return Ok(Gate::Stay(json!({"switch":false,"need_ledger":true})));
                    }
                    self.exhausted_rollovers.store(state.rollovers, Ordering::Relaxed);
                    if !self.budget_exhausted.swap(true, Ordering::Relaxed) {
                        if let Err(error) = self.event(
                            "context.bridge_handoff_budget_exhausted",
                            json!({
                                "native": old, "request": state.window.request, "input_tokens": state.window.tokens,
                                "rollovers": state.rollovers, "max_rollovers": limit,
                            }),
                        ) {
                            eprintln!("could not record Claude rollover budget exhaustion: {error}");
                        }
                    }
                    return Ok(Gate::Stay(json!({"switch":false,"budget_exhausted":true})));
                }
                return Ok(Gate::Stay(json!({"switch":false})));
            }
        }
        let forced = hard || resume || safety;
        if ledger_rejected && !forced {
            return Ok(Gate::Stay(json!({"switch":false,"ledger_rejected":LEDGER_BATCH_FAILED})));
        }
        if let Some(reason) = rejected.filter(|_| !forced) {
            return self.reject_at_boundary(old, &reason).map(Gate::Stay);
        }
        if !forced && !requested && level == 3 && !state.window.force_asked && !self.fresh(old)? {
            state.window.force_asked = true;
            self.persist(&state.window)?;
            return Ok(Gate::Stay(json!({"switch":false,"need_ledger":true})));
        }
        // Only act at a fresh authorized checkpoint. A cost switch is voluntary:
        // never spend a child's finite rollover budget or replay a failed attempt.
        let economic = !forced && !requested;
        if economic && !economic_handoff_enabled() {
            return Ok(Gate::Stay(json!({"switch":false})));
        }
        if economic
            && (self.rollover_budget.is_some()
                || state.batch_ledger_failed
                || state.failed_requested_native.is_some()
                || state.failed_hard_native.is_some()
                || !cheaper_to_rebuild(state.window.tokens, "")
                || self.voluntary(&state.window, false)?.is_some())
        {
            return Ok(Gate::Stay(json!({"switch":false})));
        }
        Ok(Gate::Go(Candidate { old: old.into(), automatic, resume, forced, asked: explicit && requested, economic }))
    }

    /// A resumed child can carry an old window already past the force line (its budget ran out,
    /// the limit was lowered, or it predates rollover). Switch before the first request so that
    /// context is not written to the cache again in full.
    /// Without budget left the run continues in the old window; this is not an exhaustion stop.
    fn resume_past_the_force_line(&self, state: &mut State, old: &str, args: &Value) -> Result<bool, String> {
        if self.rollover_budget.is_none_or(|limit| state.rollovers >= limit) || state.pending.is_some() {
            return Ok(false);
        }
        let recorded = if state.window.native == old { state.window.tokens } else { self.last_context_tokens()? };
        let tokens = if recorded > 0 { recorded } else { args["tokens"].as_u64().unwrap_or(0) };
        if self.level(tokens) < 3 {
            return Ok(false);
        }
        if state.window.native != old {
            state.window = Window { native: old.into(), ..Window::default() };
        }
        state.window.tokens = tokens;
        self.persist(&state.window)?;
        Ok(true)
    }

    /// No new message came and the session did not change since the turn that asked for a continuation.
    fn wake_is_valid(&self, wake: &AutoHandoff) -> Result<bool, String> {
        self.store
            .read_with(|db| {
                Ok(db.query_row(AUTO_WAKE_VALID, wake.guard_params(&self.session, Some(&self.run)), |row| row.get(0))?)
            })
            .map_err(|e| e.to_string())
    }

    /// The first message of the next window, with the sizes that the bridge confirms after it has sent it.
    async fn first_message(
        &self,
        reg: &SessionMcpRegistration,
        candidate: &Candidate,
        preview: &Value,
        entries: Vec<Value>,
        messages: &Value,
    ) -> Result<(String, Option<BridgeFirstRequestMetrics>, Vec<Value>, bool), String> {
        let Candidate { automatic, resume, forced, .. } = *candidate;
        let run = self.after_turn.as_ref().filter(|_| automatic).map_or(&self.run, |wake| &wake.origin_run);
        let original = if automatic { AUTO_WAKE_PROMPT } else { preview["user_request"].as_str().unwrap_or("") };
        // A resumed child is receiving a new instruction, not a repeat. For an
        // ordinary continuation link to the exact accepted input (not a later steer).
        let input_seq = if resume || automatic { None } else { self.accepted_input(run)? };
        let mut request = with_messages(continuation_request(original, input_seq), messages);
        // The old window was told the rule of the session. This one knows nothing of it.
        let rule = crate::runtime_bridge::rule_text(&self.store, &self.session).map_err(|e| e.to_string())?;
        if let Some(rule) = rule {
            request = format!("{rule}\n\n{request}");
        }
        let mut tower = dedupe_tower(preview["tower"].as_str().unwrap_or(""));
        let mut packet = self.packet(reg, run, entries, self.mistake_trial() && !automatic && !resume).await?;
        // The old window may have no ledger at all, so carry the public history too.
        let history = resume
            .then(|| crate::runtime_bridge::build_child_history_fallback_summary(&self.store, &self.session, &[]));
        let switch_mode = match (automatic, resume, forced) {
            (true, ..) => 2,
            (_, true, _) => 3,
            (.., true) => 1,
            _ => 0,
        };
        let mut pictures = Vec::new();
        let actions_for_keys = packet.actions.clone();
        let mut drawn_bytes = 0;
        let mut drawn_pages = 0;
        if let Some(reader) = reg.text_pictures {
            let (kept, rest) = crate::text_picture::split_tower(&tower);
            let actions = packet.actions.as_array().into_iter().flatten().map(|action| format!("\n{action}"));
            let overview = format!("{rest}\nRecent actions:{}", actions.collect::<String>());
            let drawn = tokio::task::spawn_blocking(move || crate::text_picture::draw(&overview, reader));
            if let Some(drawn) = drawn.await.map_err(|e| e.to_string())? {
                drawn_bytes = drawn.pages.iter().map(Vec::len).sum();
                drawn_pages = drawn.pages.len();
                tower = format!("{kept}\n{OVERVIEW_IN_PICTURES}");
                packet.actions = json!("in the pictures");
                pictures.push(json!({"type":"text","text":format!("{OVERVIEW_LABEL} {}", drawn.legend())}));
                pictures.extend(drawn.pages.iter().map(|page| {
                    let data = harness_providers::encode_base64(page);
                    json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":data}})
                }));
            }
        }
        let action_text = packet.actions.to_string();
        let sections = [&request, &tower, &packet.ledger, &packet.snippets, &action_text].map(String::as_str);
        let (prompt, metrics) = prepare_prompt(
            sections,
            &packet.standing,
            &join_experience(&packet.experience, &packet.stored),
            history.as_deref(),
            switch_mode,
        );
        let has_lookup = reg.catalogs.lock().expect("mcp catalogs").iter().any(|(id, tools)| {
            id == &self.catalog
                && tools.iter().any(|tool| {
                    tool["name"] == "ledger_read" && tool["inputSchema"]["properties"]["stored_keys"].is_object()
                })
                && tools.iter().any(|tool| tool["name"] == "history")
        });
        if let Some(reader) = reg.handoff_pictures.filter(|_| has_lookup) {
            if let Some((plan, mut candidate_metrics)) = hybrid_plan(
                &prompt,
                sections,
                &packet.standing,
                &packet.experience,
                &packet.stored,
                &actions_for_keys,
                history.as_deref(),
                switch_mode,
                reader,
            ) {
                let picture_text = plan.archive.clone();
                // A failed renderer or an ineligible archive is an ordinary text handoff.
                if let Ok(Some(drawn)) =
                    tokio::task::spawn_blocking(move || crate::text_picture::draw(&picture_text, reader)).await
                {
                    let candidate = plan.prompt(&drawn.legend());
                    let bytes = drawn.pages.iter().map(Vec::len).sum::<usize>();
                    if drawn_bytes + bytes <= 16 * 1024 * 1024
                        && drawn_pages + drawn.pages.len() <= if self.limit > 200_000 { 500 } else { 80 }
                        && plan.cheaper(
                            &prompt,
                            reader,
                            &candidate,
                            drawn.pages.iter().map(|page| crate::text_picture::handoff::dimensions(page)),
                        )
                    {
                        if let Some(metrics) = &mut candidate_metrics {
                            let extra = candidate.len() - plan.core.len();
                            metrics.intro_bytes += extra as u64;
                            metrics.text_utf8_bytes += extra as u64;
                        }
                        pictures.extend(drawn.pages.iter().map(|page| {
                            let data = harness_providers::encode_base64(page);
                            json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":data}})
                        }));
                        return Ok((candidate, candidate_metrics, pictures, true));
                    }
                }
            }
        }
        Ok((prompt, metrics, pictures, false))
    }

    /// What both kinds of a switch take from the store and the workspace.
    async fn packet(
        &self,
        reg: &SessionMcpRegistration,
        run: &str,
        mut entries: Vec<Value>,
        include_mistakes: bool,
    ) -> Result<Packet, String> {
        let workspace = reg.workspace_root.clone();
        let snapshot = entries.clone();
        let snippets =
            tokio::task::spawn_blocking(move || snippets(&workspace, &snapshot)).await.map_err(|e| e.to_string())?;
        // One opt-in excerpt at most, from the newest active task. A
        // reference is never a command and must not cause work at handoff.
        let progress_seq = entries
            .first()
            .filter(|entry| entry["status"] == "in_progress")
            .and_then(|entry| entry["progress_seq"].as_u64());
        let actions = self.recent_actions(run, progress_seq)?;
        let standing = standing_text(&entries);
        for entry in entries.iter_mut().filter_map(Value::as_object_mut) {
            entry.remove("standing");
        }
        let ledger = self.handoff_ledger(entries, include_mistakes)?;
        let stored = self.store.read_with(|db| harness_store::stored_values::get(db, &self.session));
        let experience = self.experience()?.section();
        let stored = stored.map_err(|e| e.to_string())?;
        Ok(Packet { standing, experience, stored, ledger, snippets, actions })
    }

    /// The number of the message that the run answers.
    fn accepted_input(&self, run: &str) -> Result<Option<u64>, String> {
        self.store
            .read_with(|db| {
                Ok(db.query_row(
                    "SELECT MAX(i.seq) FROM event r JOIN json_each(r.payload_json,'$.input_ids') a
             JOIN event i ON i.stream_id=r.stream_id AND i.seq<r.seq AND i.type='input.enqueued'
                AND json_extract(i.payload_json,'$.input_id')=a.value
             JOIN message m ON m.session_id=i.stream_id AND m.source_event_id=i.event_id
             WHERE r.stream_id=?1 AND r.run_id=?2 AND r.type='run.started'",
                    (&self.session, run),
                    |r| r.get::<_, Option<u64>>(0),
                )?)
            })
            .map_err(|e| e.to_string())
    }

    /// The old native result is already closed at this SDK boundary. Keep its reference
    /// durable if the host exits before the candidate's atomic activation.
    fn keep_old_reference(&self, old: &str) -> Result<(), String> {
        let key = format!("provider_resume:{}:{}", self.backend, self.session);
        let value = json!({"native_ref":old}).to_string();
        self.store.write_with(move |tx,_| {
            tx.execute("INSERT INTO meta(key,value_json) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json
                WHERE json_extract(meta.value_json,'$.native_ref') IS NOT json_extract(excluded.value_json,'$.native_ref')",(key,value))?;
            Ok(())
        }).map_err(|e|e.to_string())
    }

    pub(super) async fn commit(&self, reg: &SessionMcpRegistration, args: &Value) -> Result<Value, String> {
        let token = required(args, "token", 120)?;
        let new = required(args, "native", 100)?;
        let mut state = self.state.lock().await;
        // Retrying the same private request after losing its HTTP response is safe.
        if self.store.read_with(|c| Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND run_id=?2 AND type=?3 AND json_extract(payload_json,'$.request_id')=?4 AND json_extract(payload_json,'$.new_native_session')=?5)",
            (&self.session,&self.run,SWITCH,token,new),|r|r.get::<_,bool>(0))?)).map_err(|e|e.to_string())? { return Ok(json!({"committed":true})); }
        let pending = state
            .pending
            .as_ref()
            .filter(|p| p.token == token && p.old != new)
            .cloned()
            .ok_or("No matching candidate")?;
        if let Some(reason) = unsafe_boundary_reason(reg) {
            return Err(format!("Cannot commit window switch at unsafe boundary: {reason}"));
        }
        if let Some(wake) = &self.after_turn {
            if pending.old == wake.native && !self.wake_is_valid(wake)? {
                return Err("Automatic handoff is no longer safe".into());
            }
        }
        let migration = NativeHandoffCommit {
            backend_kind: self.backend.clone(),
            run_id: self.run.clone(),
            old_ref: pending.old,
            new_ref: new.into(),
            token: token.into(),
            input_tokens: pending.tokens,
            forced: pending.forced,
            system_prompt: args["system_prompt"].as_str().map(str::to_owned),
            first_sdk_request: confirm_first_sdk_request(pending.first_sdk_request, &args["first_sdk_request"]),
        };
        reg.actor
            .as_ref()
            .and_then(|actor| actor.upgrade())
            .ok_or("No session actor")?
            .bridge_handoff(self.run.clone(), Some(pending.epoch), Some(migration))
            .await
            .map_err(|e| e.to_string())?;
        if pending.compressed_handoff || crate::text_picture::handoff::sdk_active(&self.store, &self.session) {
            crate::text_picture::handoff::note_sdk_commit(&self.store, &self.session, pending.compressed_handoff);
        }
        // Carry only run-level counters. Request, observed, terminal, hint and retry
        // flags belong to the previous native window, not to the rest of the run.
        let stalled = if pending.resume || state.window.progressed { 0 } else { state.window.stalled + 1 };
        *state = State {
            rollovers: state.rollovers.saturating_add(1),
            degraded: state.degraded,
            window: Window { native: new.into(), run: self.run.clone(), stalled, ..Window::default() },
            ..State::default()
        };
        if self.rollover_budget.is_some() {
            self.persist(&state.window)?;
        }
        Ok(json!({"committed":true}))
    }

    /// The bridge could not ask for a window or did not open it. The answer has what a model must hear that asked for one.
    /// After the turn nobody can tell it. Then its request stays open, and the end of the turn has to deal with it.
    async fn give_up(&self, args: &Value) -> Result<Value, String> {
        let mut state = self.state.lock().await;
        let pending = state.pending.take();
        let tell = state.requested && args["continuing_old_window"] == true;
        state.requested &= !tell;
        state.model_requested = false;
        let old = pending.as_ref().map(|p| p.old.clone()).unwrap_or_else(|| state.window.native.clone());
        if args["message_waits"] == true {
            // Nothing is wrong with the new window. The model may ask again as soon as it has read the message.
            return if tell { self.reject_at_boundary(&old, MESSAGE_WAITS) } else { Ok(json!({"ok":true})) };
        }
        let reason = pending.map(|p| {
            if p.forced {
                state.failed_hard_native = Some(old.clone());
                "force"
            } else {
                state.failed_requested_native = Some(old.clone());
                "requested"
            }
        });
        self.event(
            "context.bridge_handoff_failed",
            json!({"native":old,"message":args["message"],"code":args["code"],
            "reason":reason,"continuing_old_window":args["continuing_old_window"]}),
        )?;
        if tell {
            let message = args["message"].as_str().unwrap_or("unknown error");
            return Ok(json!({"ok":true,"switch_rejected":
                format!("Context switch failed at the tool boundary: {message}. Continue in this window.")}));
        }
        Ok(json!({"ok":true}))
    }

    /// The turn has ended. A model that got no answer to its request for a new window ended it because it expects the
    /// next window to go on. So the request is decided now. If that is impossible, the work is not done.
    async fn complete(&self, reg: &SessionMcpRegistration, args: &Value) -> Result<Value, String> {
        let normal = args["normal"] == true;
        {
            let mut state = self.state.lock().await;
            state.terminal_normal = normal;
            state.unread = serde_json::from_value(args["unread"].clone()).unwrap_or_default();
            if state.requested && args["at_batch"] == true {
                // The next turn begins with what the user wrote, in this window.
                state.requested = false;
                state.model_requested = false;
                self.reject_at_boundary(&state.window.native, "a new message of the user comes first")?;
            }
            if !state.requested || !normal {
                return Ok(json!({"ok":true}));
            }
        }
        let answer = if args["native"].is_string() {
            self.prepare(reg, args).await
        } else {
            Err("the bridge of an older release cannot open one after the turn".to_owned())
        };
        let refusal = match &answer {
            Ok(plan) if plan["switch"] == true || plan["budget_exhausted"] == true => return answer,
            Ok(plan) => {
                plan["reason"].as_str().or(plan["ledger_rejected"].as_str()).unwrap_or("no new window is allowed")
            }
            Err(error) => error,
        };
        let mut state = self.state.lock().await;
        state.requested = false;
        if self.rollover_budget.is_some() {
            state.unfinished = Some(refusal.to_owned());
        } else {
            // The page shows this event.
            self.event(
                "context.bridge_handoff_failed",
                json!({"native":args["native"],"message":refusal,"reason":"requested","continuing_old_window":true}),
            )?;
        }
        Ok(json!({"ok":true}))
    }

    pub(super) async fn control(&self, reg: &SessionMcpRegistration, args: Value) -> Result<Value, String> {
        match args["op"].as_str() {
            Some("observe") => self.observe(&args).await,
            Some("prepare" | "prepare_auto" | "prepare_resume" | "prepare_safety") => self.prepare(reg, &args).await,
            Some("commit") => self.commit(reg, &args).await,
            Some("complete") => self.complete(reg, &args).await,
            Some("failed") => self.give_up(&args).await,
            Some("draw_programs") => self.draw_programs(reg, &args).await,
            // The bridge did not show what was drawn, so the model has not read the rules.
            Some("drop_programs") => {
                reg.shown.lock().expect("shown lines").forget_rules();
                Ok(json!({"ok":true}))
            }
            Some("degraded") => {
                self.state.lock().await.degraded = true;
                self.event(
                    "context.bridge_handoff_mode",
                    json!({"enabled":false,"transport":"cli","message":"The Claude CLI cannot open a new window inside this turn."}),
                )?;
                Ok(json!({"ok":true}))
            }
            Some("enabled") => {
                self.event("context.bridge_handoff_mode", json!({"enabled":true,"transport":"sdk"}))?;
                Ok(json!({"ok":true}))
            }
            _ => Err("Unsupported window operation".into()),
        }
    }
}

pub(crate) async fn handle(
    State(inner): axum::extract::State<Arc<BridgeMcpInner>>,
    headers: HeaderMap,
    Json(args): Json<Value>,
) -> McpHttpReply {
    let reg = match authorized_session(&inner, &headers) {
        Ok(reg) => reg,
        Err(res) => return res,
    };
    let nonce = headers.get("x-harness-window-nonce").and_then(|h| h.to_str().ok());
    let Some(turn) =
        reg.window.as_ref().filter(|turn| turn.kind() == WindowKind::ClaudeSdk && Some(turn.nonce.as_str()) == nonce)
    else {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error":"Invalid window control token"})));
    };
    match turn.control(&reg, args).await {
        Ok(v) => (StatusCode::OK, Json(v)),
        Err(error) => (StatusCode::CONFLICT, Json(json!({"error":error}))),
    }
}
