//! When a window is switched: how full it is, how long ago the last switch was, and what a child may still spend.

use super::*;

pub(super) const FRESH_TAIL: u64 = 5;

// Claude's next cached read costs 0.1x, a fresh 5-minute write 1.25x.
// Compare one request, not speculative future turns; common output cancels.
// Off by default: a per-request cache comparison switched windows about every
// 130k tokens in long evals (cost within 4%, 32-39% more responses, ~10 min slower).
pub(super) fn economic_flag(value: Option<&str>) -> bool {
    matches!(value.map(str::trim), Some("1" | "true" | "on" | "yes"))
}

#[cfg(test)]
thread_local! { pub(super) static ECONOMIC_OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) }; }

pub(super) fn economic_handoff_enabled() -> bool {
    #[cfg(test)]
    if let Some(v) = ECONOMIC_OVERRIDE.with(|c| c.get()) {
        return v;
    }
    economic_flag(setting("HARNESS_ECONOMIC_HANDOFF").as_deref())
}

pub(super) fn cheaper_to_rebuild(tokens: u64, prompt: &str) -> bool {
    let rebuild =
        harness_context::estimate_tokens(prompt) + harness_context::sandwich::CLAUDE_BRIDGE_FIRST_TURN_OVERHEAD_TOKENS;
    u128::from(tokens) * 10 > u128::from(rebuild) * 125
}

impl WindowTurn {
    /// The context tool: how full the window is, or the request for a new one.
    pub(super) fn context_tool(&self, state: &mut State, input: &Value) -> Result<Value, String> {
        let action = required(input, "action", 10)?;
        if self.kind() == WindowKind::BetweenTurns {
            if action != "status" {
                return Err("Window switches are automatic; use context(action:status)".into());
            }
            let tokens = self.last_context_tokens()?;
            return Ok(json!({"enabled":true,"automatic":true,"input_tokens":tokens,
                "limit":self.limit,"level":self.level(tokens)}));
        }
        match action {
            "new" => self.request_window(state),
            "status" => self.window_status(state),
            _ => Err("Expected action status or new".into()),
        }
    }

    fn request_window(&self, state: &mut State) -> Result<Value, String> {
        if state.batch_ledger_failed {
            return Err(LEDGER_BATCH_FAILED.into());
        }
        if self.rollover_budget.is_some_and(|limit| state.rollovers >= limit) {
            return Err(self.pause_message(state.rollovers));
        }
        if self.child_must_stop(state) {
            // Recoverable: record progress, then ask again.
            return Err("This window and the previous one record no progress yet. Record what changed with ledger_append (new next_step, status or evidence), then call context(action:new) again.".into());
        }
        if state.failed_hard_native.as_deref() == Some(state.window.native.as_str()) {
            return Err("The hard-limit handoff failed in this window; no further attempts this run.".into());
        }
        if state.failed_requested_native.as_deref() == Some(state.window.native.as_str()) {
            return Err(if state.voluntary_retry_used {
                "The voluntary handoff retry failed; no more voluntary retries in this window this run."
            } else {
                "Handoff failed. After new progress (changed next_step, task status or evidence), update the ledger before retrying once."
            }.into());
        }
        if let Some(reason) = self.voluntary(&state.window, true)? {
            return Err(reason);
        }
        // A rejected tool call must not veto a later after-turn handoff.
        state.model_requested = true;
        state.requested = true;
        Ok(
            json!({"requested":true,"message":"Switch requested, not yet approved. It will be decided after the complete tool batch; do not repeat completed work."}),
        )
    }

    fn window_status(&self, state: &State) -> Result<Value, String> {
        let mut status = json!({"enabled":true,"input_tokens":state.window.tokens,"limit":self.limit,
            "level":self.level(state.window.tokens),"requests_in_window":state.window.requests,
            "ledger_fresh":self.fresh(&state.window.native)?});
        if let Some(limit) = self.rollover_budget {
            if limit.saturating_sub(state.rollovers) <= 2 {
                status["rollovers"] = json!(state.rollovers);
                status["max_rollovers"] = json!(limit);
            }
            if let Some(warning) = self.child_rollover_warning(state.rollovers, &state.window) {
                status["warning"] = json!(warning);
            }
        } else {
            let switched = self.was_switched(&state.window.native)?;
            let (tokens, requests) = self.cooldown_left(&state.window, switched, true);
            status["cooldown_requests"] = json!(self.cooldown);
            status["cooldown_tokens"] = json!(self.cooldown_tokens);
            status["cooldown_remaining_tokens"] = json!(tokens);
            status["cooldown_remaining_requests"] = json!(requests);
        }
        Ok(status)
    }

    /// Latest reported input size in the current native API window. The sample after a turn has `settled`: it is no request,
    /// and a turn that has left its full window is counted there in the next one.
    pub(super) fn api_tokens(&self) -> Result<u64, String> {
        self.store
            .read_with(|c| {
                Ok(c.query_row(
                    "SELECT COALESCE((SELECT json_extract(payload_json,'$.context_tokens') FROM event
                WHERE stream_id=?1 AND run_id=?2 AND type='context.usage' AND json_type(payload_json,'$.settled') IS NULL
                    AND seq>COALESCE((SELECT MAX(seq) FROM event
                    WHERE stream_id=?1 AND run_id=?2 AND type=?3),0) ORDER BY seq DESC LIMIT 1),0)",
                    (&self.session, &self.run, API_WINDOW),
                    |r| r.get(0),
                )?)
            })
            .map_err(|e| e.to_string())
    }

    pub(super) fn refresh_api(&self, window: &mut Window) {
        if let Ok(tokens) = self.api_tokens() {
            if tokens > 0 {
                window.tokens = tokens;
            }
        }
        // The actor counts the requests of an API window. A command line client, which has a catalog, sends them by itself.
        if !self.catalog.is_empty() {
            if let Ok((requests, opening)) = self.client_requests() {
                window.requests = requests;
                window.opening_tokens = opening;
            }
        }
    }

    /// How many requests the client has sent in the current window, and the size of the first one.
    fn client_requests(&self) -> Result<(u64, Option<u64>), String> {
        self.store
            .read_with(|c| {
                // SQLite takes a column beside a single MIN from the row of that minimum.
                Ok(c.query_row(
                    "SELECT COUNT(*), json_extract(payload_json,'$.context_tokens'), MIN(seq) FROM event
                WHERE stream_id=?1 AND run_id=?2 AND type='context.usage' AND json_type(payload_json,'$.settled') IS NULL
                    AND seq>COALESCE((SELECT MAX(seq) FROM event WHERE stream_id=?1 AND run_id=?2 AND type=?3),0)",
                    (&self.session, &self.run, API_WINDOW),
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .map_err(|e| e.to_string())
    }

    /// Input size of the latest request, for windows recorded before this controller observed them.
    pub(super) fn last_context_tokens(&self) -> Result<u64, String> {
        self.store
            .read_with(|c| {
                Ok(c.query_row(
                    "SELECT COALESCE((SELECT json_extract(payload_json,'$.context_tokens') FROM event
                WHERE stream_id=?1 AND type='context.usage' ORDER BY seq DESC LIMIT 1),0)",
                    [&self.session],
                    |r| r.get(0),
                )?)
            })
            .map_err(|e| e.to_string())
    }

    pub(super) fn resume_input_tokens(&self, window: &Window, native: &str) -> Result<Option<u64>, String> {
        let tokens = if window.native == native && window.tokens > 0 {
            window.tokens
        } else if window.native.is_empty() {
            self.last_context_tokens()?
        } else {
            0
        };
        Ok((tokens > 0 && tokens < (1u64 << 53)).then_some(tokens))
    }

    pub(super) fn level(&self, tokens: u64) -> u8 {
        let ppm = |ratio: f32| ((ratio as f64) * 1_000_000.0).round() as u128;
        let above = |ratio| u128::from(tokens) * 1_000_000 >= u128::from(self.limit) * ppm(ratio);
        if above(self.thresholds.force) {
            3
        } else if above(self.thresholds.urge) {
            2
        } else if above(self.thresholds.hint) {
            1
        } else {
            0
        }
    }

    pub(super) async fn observe(&self, args: &Value) -> Result<Value, String> {
        let native = required(args, "native", 100)?;
        let request = required(args, "request", 200)?;
        let tokens = args["tokens"].as_u64().ok_or("Invalid token count")?;
        let mut state = self.state.lock().await;
        if state.window.native != native {
            // Keep stall tracking across native changes within a run.
            state.window = Window {
                native: native.into(),
                run: self.run.clone(),
                progressed: state.window.progressed,
                stalled: state.window.stalled,
                ..Window::default()
            };
        }
        state.observed = true;
        if state.window.request != request {
            state.batch_ledger_failed = false;
            state.high_context_hint_sent = false;
            state.window.request = request.into();
            if state.window.requests == 0 && tokens > 0 {
                state.window.opening_tokens = Some(tokens);
            }
            state.window.tokens = tokens;
            state.window.requests = state.window.requests.saturating_add(1);
            self.persist(&state.window)?;
        }
        Ok(json!({"ok":true}))
    }

    pub(super) fn was_switched(&self, native: &str) -> Result<bool, String> {
        if self.opened_for_continuation(native) {
            return Ok(true);
        }
        self.store.read_with(|c| Ok(c.query_row(
            "SELECT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND type IN (?3,?4) AND json_extract(payload_json,'$.new_native_session')=?2)",
            (&self.session,native,SWITCH,API_WINDOW), |r| r.get(0))?)).map_err(|e| e.to_string())
    }

    pub(super) fn fresh(&self, native: &str) -> Result<bool, String> {
        self.store.read_with(|c| {
            let seq: Option<u64> = c.query_row(
                "SELECT MAX(seq) FROM event WHERE stream_id=?1 AND type='context.bridge_ledger' AND run_id=?2 AND json_extract(payload_json,'$.native')=?3",
                (&self.session,&self.run,native), |r| r.get(0))?;
            let Some(seq) = seq else { return Ok(false) };
            // The record of a script comes after the entry that the script itself wrote about its changes.
            c.query_row("SELECT COUNT(*)<=?5 AND COALESCE(MAX(json_extract(payload_json,'$.mutated') AND json_extract(payload_json,'$.noted') IS NULL),0)=0 FROM event WHERE stream_id=?1 AND seq>?2 AND type=?3 AND run_id=?4",
                (&self.session,seq,ACTION,&self.run,FRESH_TAIL),|r|r.get(0)).map_err(Into::into)
        }).map_err(|e| e.to_string())
    }

    /// Return the remaining growth (unknown for pre-upgrade windows) and request
    /// fallback. Either threshold releases the cooldown. Zero growth restores
    /// request-only behavior; zero requests retains the old "no cooldown" knob.
    pub(super) fn cooldown_left(&self, window: &Window, switched: bool, explicit: bool) -> (Option<u64>, u64) {
        if !switched || (explicit && self.level(window.tokens) == 3) || window.requests >= self.cooldown {
            return (Some(0), 0);
        }
        let remaining = window
            .opening_tokens
            .filter(|_| self.cooldown_tokens != 0)
            .map(|opening| self.cooldown_tokens.saturating_sub(window.tokens.saturating_sub(opening)));
        if remaining == Some(0) {
            (Some(0), 0)
        } else {
            (remaining, self.cooldown - window.requests)
        }
    }

    pub(super) fn voluntary(&self, window: &Window, model_requested: bool) -> Result<Option<String>, String> {
        if window.native.is_empty() {
            return Ok(Some("No native context usage received yet".into()));
        }
        if !self.fresh(&window.native)? {
            return Ok(Some("Ledger is stale: record progress after the current request and recent edits".into()));
        }
        // Never tell the model to switch now and then reject its request for cooldown.
        // The completed-turn auto-wake is not a model request and keeps its original guard.
        if self.child || self.rollover_budget.is_some() || (model_requested && self.level(window.tokens) == 3) {
            return Ok(None);
        }
        let was_switched = self.was_switched(&window.native)?;
        let (tokens, requests) = self.cooldown_left(window, was_switched, model_requested);
        if requests != 0 {
            if model_requested {
                let _ = self.event(
                    "context.handoff_rejected",
                    json!({"source":self.source(),"reason":"cooldown",
                    "native":window.native,"current_usage_tokens":window.tokens,
                    "remaining_tokens":tokens,"remaining_requests":requests}),
                );
            }
            let growth = tokens.map_or_else(String::new, |n| format!("remaining growth: {n} tokens or "));
            return Ok(Some(format!(
                "Switch cooldown: {growth}{requests} more requests. Continue useful work; do not pad the context."
            )));
        }
        Ok(None)
    }

    /// A ledger checkpoint is a natural boundary. Avoid suggesting a switch the
    /// controller would not accept. Never fail a completed ledger write for a hint.
    pub(super) fn cost_advice(&self, state: &mut State) -> Option<String> {
        let window = &mut state.window;
        if self.cost_hint_tokens == 0
            || self.rollover_budget.is_some()
            || state.batch_ledger_failed
            || state.requested
            || state.failed_requested_native.is_some()
            || state.failed_hard_native.is_some()
            || window.cost_hint_sent
            || window.tokens < self.cost_hint_tokens
            || self.level(window.tokens) == 3
            || window.native.is_empty()
        {
            return None;
        }
        let switched = self.was_switched(&window.native).ok()?;
        if self.cooldown_left(window, switched, true).1 != 0 {
            return None;
        }
        let message = format!("Cost checkpoint: {} input tokens. If substantial work remains and this is a safe boundary, consider context(action:new) to reduce repeated input. Keep this window if close to done or exact context matters.", window.tokens);
        self.event(
            "context.handoff_advised",
            json!({"level":"cost","source":self.source(),"native":window.native,
            "current_usage_tokens":window.tokens,"effective_limit":self.limit,"message":message}),
        )
        .ok()?;
        window.cost_hint_sent = true;
        let _ = self.persist(window);
        Some(message)
    }

    // PreToolUse waits for the SDK to observe the native assistant message before tools run.
    pub(crate) async fn hint_batch(&self) -> Option<(String, String)> {
        let state = self.state.lock().await;
        let w = &state.window;
        (state.observed && !state.degraded && !w.native.is_empty() && !w.request.is_empty())
            .then(|| (w.native.clone(), w.request.clone()))
    }

    // Change only the successful model-facing result. Keep gate decisions, history,
    // first delivery, nonmatching warnings and the existing force reminder intact.
    pub(crate) async fn dedup_high_context_hint(
        &self,
        batch: &(String, String),
        result: &ToolExecResult,
        content: &mut [Value],
    ) {
        if result.is_error {
            return;
        }
        let Some(block) = content.first_mut() else { return };
        let Some(text) = block["text"].as_str() else { return };
        let Some(suffix) = text.strip_prefix(&result.output) else { return };
        let message = crate::runtime_bridge::HIGH_CONTEXT_STALL_MESSAGE;
        let stripped = if let Ok(mut parsed) = serde_json::from_str::<Value>(&result.output) {
            let Some(obj) = parsed.as_object_mut() else { return };
            let Some(hint) = obj.get("_harness_hint") else { return };
            if hint["rule"] != "high_context_stall" || hint["message"] != message {
                return;
            }
            obj.remove("_harness_hint");
            parsed.to_string()
        } else {
            let marker = format!("[harness_hint: {message}]");
            if result.output == marker {
                String::new()
            } else if let Some(body) = result.output.strip_suffix(&format!("\n{marker}")) {
                body.to_owned()
            } else {
                return;
            }
        };
        let mut state = self.state.lock().await;
        if !state.observed || state.degraded || state.window.native != batch.0 || state.window.request != batch.1 {
            return;
        }
        if std::mem::replace(&mut state.high_context_hint_sent, true) {
            block["text"] = json!(stripped + suffix);
        } else {
            // Count only the copy actually retained in the model view. The raw
            // action log also contains suppressed copies; never count those.
            drop(state);
            let _ = self.event("diagnostic.hint", json!({"rule":"high_context_stall"}));
        }
    }

    pub(crate) fn with_rollover_budget(mut self, budget: Option<u64>) -> Result<Self, String> {
        self.rollover_budget = budget;
        if budget.is_some() {
            // A provider step can be relaunched within the same actor turn. Only
            // durable commits count; a rejected candidate consumes no budget.
            self.own_state().rollovers = self
                .store
                .read_with(|c| {
                    Ok(c.query_row(
                        "SELECT COUNT(*) FROM event WHERE stream_id=?1 AND run_id=?2 AND type=?3",
                        (&self.session, &self.run, SWITCH),
                        |r| r.get(0),
                    )?)
                })
                .map_err(|e| e.to_string())?;
        }
        Ok(self)
    }

    pub(crate) fn budget_exhausted(&self) -> bool {
        self.budget_exhausted.load(Ordering::Relaxed)
    }

    pub(crate) fn budget_message(&self) -> String {
        self.pause_message(self.exhausted_rollovers.load(Ordering::Relaxed))
    }

    /// Why a child that has ended its turn is not done: its windows are used up, or the one it expects never came.
    pub(crate) async fn unfinished(&self) -> Option<String> {
        if self.budget_exhausted() {
            return Some(self.budget_message());
        }
        self.rollover_budget?;
        let state = self.state.lock().await;
        let reason =
            state.unfinished.clone().or_else(|| state.requested.then(|| "the request was not answered".to_owned()))?;
        Some(harness_runtime::rollover::lost_window_message(&reason))
    }

    pub(crate) async fn unread(&self) -> Vec<String> {
        self.state.lock().await.unread.clone()
    }

    pub(super) fn pause_message(&self, rollovers: u64) -> String {
        harness_runtime::rollover::rollover_pause_message(
            rollovers,
            self.rollover_budget.expect("child rollover budget"),
        )
    }

    /// The hard cap, or too many windows in a row without progress.
    pub(super) fn child_must_stop(&self, state: &State) -> bool {
        self.rollover_budget.is_some_and(|limit| {
            state.rollovers >= limit
                || (!state.window.progressed
                    && state.window.stalled + 1 >= harness_runtime::rollover::ROLLOVER_STALL_WINDOWS)
        })
    }

    /// Stay quiet until the cap is near or a window stalled.
    pub(super) fn child_rollover_warning(&self, rollovers: u64, window: &Window) -> Option<String> {
        let limit = self.rollover_budget?;
        let mut parts = Vec::new();
        let left = limit.saturating_sub(rollovers);
        if left <= 2 {
            parts.push(format!(
                "Context rollover hard limit is near: {left} left. Record what is done and what remains."
            ));
        }
        if window.stalled > 0 && !window.progressed {
            parts.push("The previous window recorded no progress. Without a file change, a changed task status or next_step, or new evidence in this window, the subagent is interrupted at the next switch.".into());
        }
        (!parts.is_empty()).then(|| parts.join(" "))
    }
}
