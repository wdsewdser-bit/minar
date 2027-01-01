//! Changes of the model and its effort: by the user, after a slump, and by the model itself.

use super::*;

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    /// Applies a choice of the user. During a turn, a choice for a single turn or request is kept for the next one:
    /// the running step has its model already.
    pub(super) fn set_effort(&mut self, selector: ModelSelector) -> Result<OverrideOutcome, RuntimeError> {
        self.include_discovered_model(&selector);
        let caps = self.switch_capabilities(&selector);
        let window_tokens = self.estimated_window_tokens;
        if self.active_turn.is_some() {
            match (selector.duration, self.pending_turns.front_mut()) {
                (OverrideDuration::Turn, Some(next)) => {
                    if next.request.override_selector.is_some() {
                        return Err(RuntimeError::EffortOverrideConflict { input_id: next.input_id.0.clone() });
                    }
                    let preview = self.tier_router.preview_override(&selector, &caps, window_tokens);
                    let preview = preview.map_err(RuntimeError::Rejected)?;
                    next.request.override_selector = Some(selector);
                    return Ok(preview);
                }
                // The running turn may end without another request, which would return the override unused.
                (OverrideDuration::Once, _) => {
                    let preview = self.tier_router.preview_override(&selector, &caps, window_tokens);
                    let preview = preview.map_err(RuntimeError::Rejected)?;
                    self.pending_once_override = Some(selector);
                    return Ok(preview);
                }
                (OverrideDuration::Turn | OverrideDuration::Pinned, _) => {}
            }
        }

        let outcome = self
            .retarget(|router| router.apply_override(selector, &caps, window_tokens))
            .map_err(RuntimeError::Rejected)?;
        self.next_step_routing_mode = outcome.routing_mode;
        if let Some(turn) = self.active_turn.as_mut() {
            turn.note_override(outcome.clone());
        }
        Ok(outcome)
    }

    /// Changes what the session returns to when no override is active.
    pub(super) fn update_baseline(&mut self, selector: ModelSelector) -> Result<OverrideOutcome, RuntimeError> {
        self.include_discovered_model(&selector);
        let outcome = self.retarget(|router| router.update_baseline(selector)).map_err(RuntimeError::Rejected)?;
        if self.tier_router.active_override_duration().is_none() && outcome.previous != outcome.active {
            self.next_step_routing_mode = RoutingMode::InPlace;
            if let Some(turn) = self.active_turn.as_mut() {
                turn.events.push(outcome.event.clone());
            }
        }
        Ok(outcome)
    }

    pub(super) fn set_auto_slump_protection(&mut self, n: u8) {
        // Every turn start counts this down, and it is almost always zero already.
        if self.auto_slump_protection == n {
            return;
        }
        self.auto_slump_protection = n;
        let key = format!("auto_slump_protection:{}", self.session_id.as_str());
        let _ = self.store.write_with(move |tx, _| harness_store::meta::set(tx, &key, &n));
    }
    pub(super) fn set_pending_slump(&mut self, pending: bool) {
        if pending {
            self.set_auto_slump_protection(self.backend.auto_thresholds().2);
        }
        self.pending_slump = pending;
        let key = format!("pending_slump:{}", self.session_id.as_str());
        let result = self.store.write_with(move |tx, _| {
            if pending {
                tx.execute("INSERT OR REPLACE INTO meta(key,value_json) VALUES (?1,'true')", [key])?;
            } else {
                tx.execute("DELETE FROM meta WHERE key=?1", [key])?;
            }
            Ok(())
        });
        if let Err(error) = result {
            eprintln!("persist pending slump failed: {error}");
        }
    }

    pub(super) fn observe_tool_slump(
        &mut self,
        turn: &mut ActiveTurn,
        name: &str,
        res: &mut ToolExecResult,
    ) -> Option<SlumpEscalation> {
        if res.is_behavior_soft_reject() {
            return None;
        }
        let mut escalation_record = None;
        // A script reports the outcome of each of its calls, in order; any other tool has one outcome.
        let outcomes = if res.slump_outcomes.is_empty() {
            if let Some(sig) = res.slump_signal.take() {
                vec![Some(sig)]
            } else if !res.is_error
                && (SlumpGuard::is_tracked_tool(name) || res.tracked_op_succeeded || res.applied_file_changes > 0)
            {
                vec![None]
            } else {
                Vec::new()
            }
        } else {
            std::mem::take(&mut res.slump_outcomes)
        };
        let is_subagent_mode = self.features.anti_slump_mode == harness_types::features::AntiSlumpMode::Subagent;
        for outcome in outcomes {
            let Some(sig) = outcome else {
                self.slump_guard.record_tracked_success();
                continue;
            };
            let active_tier = self.tier_router.active().tier;
            if let Some(esc) = self.slump_guard.observe_failure(&self.features, active_tier, sig) {
                if is_subagent_mode {
                    // Subagent mode: keep the active tier/tool output untouched, surface escalation
                    // cleanly via ProviderWarning, harness_note advisory, rejections, and slump_escalations.
                    turn.events.push(PersistentEvent::ProviderWarning {
                        code: "SLUMP_GUARD_SUBAGENT".into(),
                        message: "Several tools failed in a row: a subagent keeps its model, so a diagnosis by another subagent was suggested".into(),
                    });
                    if !res.harness_notes.iter().any(|(src, _)| {
                        src == "harness_runtime" || src == "slump_guard_subagent" || src == "anti_slump_subagent"
                    }) {
                        res.harness_notes.push((
                            "slump_guard_subagent".into(),
                            "Consecutive tool failures detected (anti_slump_mode=subagent): stop repeating the failing call and delegate diagnosis to a subagent or switch approach.".into(),
                        ));
                    }
                } else {
                    if !self.pending_slump {
                        self.set_pending_slump(true);
                        turn.events.push(PersistentEvent::ProviderWarning {
                            code: "SLUMP_GUARD_QUEUED".into(),
                            message:
                                "Several tools failed in a row: the next full turn uses med, this turn keeps its model"
                                    .into(),
                        });
                    }
                    res.output = SlumpGuard::inject_header(&esc.header, &res.output);
                }
                turn.rejections.push(esc.rejection.clone());
                turn.slump_escalations.push(esc.clone());
                escalation_record = Some(esc);
            }
        }
        escalation_record
    }

    pub(super) fn apply_effort_tool_call(&mut self, turn: &mut ActiveTurn, input: &Value) -> ToolExecResult {
        let selector = match parse_effort_selector(input) {
            Ok(selector) => selector,
            Err(message) => return ToolExecResult::failed(message),
        };
        self.include_discovered_model(&selector);
        let caps = self.switch_capabilities(&selector);
        if self.tier_router.active().thinking != ThinkingLevel::Persistent
            && self
                .tier_router
                .preview_override(&selector, &caps, self.estimated_window_tokens)
                .is_ok_and(|preview| preview.active.thinking == ThinkingLevel::Persistent)
        {
            return ToolExecResult::failed("Persistent requires the user's explicit tier or model selection");
        }
        match self.tier_router.apply_override(selector, &caps, self.estimated_window_tokens) {
            Ok(outcome) => {
                self.next_step_routing_mode = outcome.routing_mode;
                if outcome.previous != outcome.active {
                    self.tools.on_turn_context(turn.request.user_input.clone(), outcome.active.tier);
                }
                let result = effort_result(&outcome);
                turn.note_override(outcome);
                result
            }
            Err(rejection) => {
                let text = serde_json::to_string(&rejection).unwrap_or_else(|_| rejection.to_string());
                turn.rejections.push(rejection);
                ToolExecResult::failed(text)
            }
        }
    }
}

/// What the `effort` tool answers after a switch.
pub(super) fn effort_result(outcome: &OverrideOutcome) -> ToolExecResult {
    ToolExecResult::ok_readonly(
        json!({
            "ok": true,
            "active_tier": outcome.active.tier,
            "active_model": outcome.active.alias.as_deref().unwrap_or(&outcome.active.model_id),
            "active_thinking": outcome.active.thinking,
            "duration": outcome.duration,
            "routing_mode": outcome.routing_mode,
        })
        .to_string(),
    )
}

pub(super) fn parse_effort_selector(input: &Value) -> Result<ModelSelector, String> {
    let obj = input.as_object().ok_or_else(|| "INVALID_ARGUMENT: effort input must be a JSON object".to_string())?;

    // An unknown field is an error, so that a model that uses an old name (explicit_model) is told.
    for key in obj.keys() {
        if !matches!(key.as_str(), "tier" | "model" | "thinking" | "duration" | "reason") {
            return Err(format!("INVALID_ARGUMENT: unknown field '{key}' in effort tool input"));
        }
    }

    if let Some(reason_val) = obj.get("reason") {
        if !reason_val.is_null() && !reason_val.is_string() {
            return Err("INVALID_ARGUMENT: effort field 'reason' must be a string".to_string());
        }
    }

    let tier = match obj.get("tier") {
        Some(v) if !v.is_null() => Some(
            serde_json::from_value::<Tier>(v.clone()).map_err(|e| format!("INVALID_ARGUMENT: invalid 'tier': {e}"))?,
        ),
        _ => None,
    };

    let explicit_model = match obj.get("model") {
        Some(v) if !v.is_null() => {
            let s = v.as_str().ok_or_else(|| "INVALID_ARGUMENT: effort field 'model' must be a string".to_string())?;
            Some(s.to_string())
        }
        _ => None,
    };

    let thinking = match obj.get("thinking") {
        Some(v) if !v.is_null() => Some(
            serde_json::from_value::<ThinkingLevel>(v.clone())
                .map_err(|e| format!("INVALID_ARGUMENT: invalid 'thinking': {e}"))?,
        ),
        _ => None,
    };

    let duration = match obj.get("duration") {
        Some(v) if !v.is_null() => serde_json::from_value::<OverrideDuration>(v.clone())
            .map_err(|e| format!("INVALID_ARGUMENT: invalid 'duration': {e}"))?,
        _ => OverrideDuration::Once,
    };

    Ok(ModelSelector { tier, explicit_model, thinking, duration })
}
