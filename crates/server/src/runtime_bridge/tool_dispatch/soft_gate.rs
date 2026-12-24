//! The soft gate: advice next to a result, or one refusal, for calls that waste steps.

use super::*;

const REPEATED_CALL_MESSAGE: &str =
    "自上次文件写入以来重复调用了相同参数操作；建议先调整参数范围或改用更直接的工具路径。";
pub(crate) const HIGH_CONTEXT_STALL_MESSAGE: &str = "上下文占用较高，连续多轮没有新增读取得到的证据或文件修改。若在重复探索，请收敛范围或验证已有结论；不要为了提示而改文件。";
const DELEGATION_MESSAGE: &str = "高上下文多步只读侦察可委派只读 subagent 隔离上下文。";

impl SessionToolRunner {
    fn behavior_gate_now_ms(&self) -> u64 {
        if let Some(clock) = self.behavior_gate_clock.lock().expect("behavior_gate_clock").as_ref() {
            clock.now_ms().max(0) as u64
        } else {
            auth::now_ms().max(0) as u64
        }
    }

    fn ensure_behavior_gate(&self) -> Arc<Mutex<harness_runtime::BehaviorGate>> {
        let mut slot = self.behavior_gate.lock().expect("behavior_gate");
        if let Some(existing) = slot.as_ref() {
            return Arc::clone(existing);
        }
        let created = Arc::new(Mutex::new(harness_runtime::BehaviorGate::new()));
        *slot = Some(Arc::clone(&created));
        created
    }

    pub(super) fn behavior_gate_record_subagent_adoption(&self) {
        let gate_arc = self.ensure_behavior_gate();
        let mut gate = gate_arc.lock().expect("behavior_gate lock");
        gate.record_positive_adoption(&self.session_id, &harness_runtime::RuleId::SubagentDelegation);
    }

    pub(super) fn behavior_gate_record_no_write(&self) {
        let gate_arc = self.ensure_behavior_gate();
        let mut gate = gate_arc.lock().expect("behavior_gate lock");
        gate.record_no_write_step(&self.session_id);
    }

    /// What the gate may assume about a call that passed the checks before it.
    fn gate_context(&self) -> harness_runtime::PrecheckContext {
        harness_runtime::PrecheckContext {
            permission_ok: true,
            params_and_rationale_ok: true,
            in_ptc_inner: false,
            user_forbids_delegation: self.behavior_gate_forbids_delegation.load(Ordering::Relaxed),
            user_readonly_intent: self.behavior_gate_readonly_intent.load(Ordering::Relaxed),
            now_ms: self.behavior_gate_now_ms(),
        }
    }

    pub(super) fn behavior_gate_precheck(
        &self,
        features: &HarnessFeatures,
        call_id: &CallId,
        name: &str,
        input: &Value,
        effect_class: &str,
        permission_ok: bool,
    ) -> std::result::Result<Option<harness_runtime::SoftGateHint>, ToolExecResult> {
        use harness_runtime::{PreExecDecision, RuleId};
        if !features.soft_gate || !permission_ok {
            return Ok(None);
        }
        let session = self.session_id.as_str();
        let tool = canonical_permission_action(name);
        let signature = build_action_signature(name, input);
        let repeatable = effect_class != "read"
            && !matches!(tool, "daemon_list" | "daemon_status")
            && !(name == "job" && matches!(input["action"].as_str(), Some("status" | "wait")));
        let repeat_key = if repeatable { build_repeat_key(name, input) } else { None };
        let context_tokens = self.behavior_gate_context_tokens.load(Ordering::Relaxed);
        let subagent_exposed = self.behavior_gate_subagent_exposed.load(Ordering::Relaxed);
        let ctx = self.gate_context();

        let gate = self.ensure_behavior_gate();
        let mut gate = gate.lock().expect("behavior_gate lock");
        if let Some(rule) = gate.has_matching_pending_retry(session, &signature, ctx.now_ms) {
            let _ = gate.evaluate_pre_exec(features, session, rule, signature, true, "", None, ctx);
            if let Some(key) = repeat_key {
                gate.record_executed_key(session, key);
            }
            return Ok(None);
        }

        // The first rule with something to say wins; the others wait for a later call.
        let mut hint: Option<harness_runtime::SoftGateHint> = None;
        for rule in [RuleId::NoStateChangeRepeat, RuleId::HighContextStall, RuleId::SubagentDelegation] {
            let (fires, message, suggested) = match rule {
                RuleId::NoStateChangeRepeat => (
                    repeat_key.as_ref().is_some_and(|key| gate.check_repeat_since_write(session, key)),
                    REPEATED_CALL_MESSAGE,
                    Some(tool),
                ),
                // Never suggests h.edit: a task that only analyses would be led to change files it should not touch.
                RuleId::HighContextStall => (
                    !ctx.user_readonly_intent && gate.stalled(session, context_tokens, &rule),
                    HIGH_CONTEXT_STALL_MESSAGE,
                    subagent_exposed.then_some("subagent"),
                ),
                _ => (
                    subagent_exposed
                        && !ctx.user_forbids_delegation
                        && !is_mutating_tool(name)
                        && name != "subagent"
                        && gate.stalled(session, context_tokens, &rule),
                    DELEGATION_MESSAGE,
                    Some("subagent"),
                ),
            };
            if !fires || !gate.claim_advisory(session, &rule, ctx.now_ms) {
                continue;
            }
            let suggested = suggested.map(str::to_owned);
            match gate.evaluate_pre_exec(features, session, rule, signature.clone(), true, message, suggested, ctx) {
                PreExecDecision::BehaviorSoftReject(reject) => {
                    return self.resolve_behavior_gate_hit(
                        features,
                        call_id,
                        name,
                        effect_class,
                        &mut gate,
                        reject,
                        repeat_key,
                        ctx,
                    );
                }
                PreExecDecision::Allow { pending_hint, .. } => hint = pending_hint,
                _ => {}
            }
            if hint.is_some() {
                break;
            }
        }

        // A small tip about a classic tool, when no rule had anything to say.
        if let (None, Some((message, api))) =
            (&hint, classic_micro_hint_spec(name, input).filter(|_| name != "run_code"))
        {
            let api = Some(api.to_owned());
            let rule = RuleId::MicroHintOnly;
            if let PreExecDecision::Allow { pending_hint, .. } =
                gate.evaluate_pre_exec(features, session, rule, signature, true, message, api, ctx)
            {
                hint = pending_hint;
            }
        }
        if let Some(key) = repeat_key {
            gate.record_executed_key(session, key);
        }
        Ok(hint)
    }

    fn resolve_behavior_gate_hit(
        &self,
        features: &HarnessFeatures,
        call_id: &CallId,
        name: &str,
        effect_class: &str,
        gate: &mut harness_runtime::BehaviorGate,
        reject: harness_runtime::BehaviorSoftReject,
        repeat_key: Option<String>,
        ctx: harness_runtime::PrecheckContext,
    ) -> std::result::Result<Option<harness_runtime::SoftGateHint>, ToolExecResult> {
        if name != "run_code" {
            emit_behavior_soft_reject_state(&self.dispatcher, &self.session_id, call_id, name, effect_class, &reject);
            return Err(ToolExecResult::behavior_soft_reject(&reject));
        }
        // Consume the matching grant here: preserve the rule's grace period without
        // forcing the model to spend a request replaying a call we already validated.
        let _ = gate.evaluate_pre_exec(
            features,
            &self.session_id,
            reject.rule_id.clone(),
            reject.signature,
            true,
            "",
            None,
            ctx,
        );
        if let Some(key) = repeat_key {
            gate.record_executed_key(&self.session_id, key);
        }
        Ok(Some(harness_runtime::SoftGateHint {
            suggested_api: match reject.rule_id {
                harness_runtime::RuleId::SubagentDelegation => Some("subagent".into()),
                harness_runtime::RuleId::HighContextStall
                    if self.behavior_gate_subagent_exposed.load(Ordering::Relaxed) =>
                {
                    Some("subagent".into())
                }
                harness_runtime::RuleId::NoStateChangeRepeat => Some(canonical_permission_action(name).to_owned()),
                _ => None,
            },
            rule_id: reject.rule_id,
            phase: harness_runtime::GatePhase::Grace,
            message: reject.message,
        }))
    }

    pub(super) fn behavior_gate_postprocess_run_code(
        &self,
        features: &HarnessFeatures,
        applied_changes: usize,
        h_summary: Option<&run_code_host::HSummary>,
        macro_hint: Option<harness_runtime::SoftGateHint>,
        output: String,
    ) -> String {
        if !features.soft_gate {
            return output;
        }
        let ctx = self.gate_context();
        let gate_arc = self.ensure_behavior_gate();
        let mut gate = gate_arc.lock().expect("behavior_gate lock");
        if applied_changes > 0 {
            gate.record_effective_write(&self.session_id);
        } else {
            if let Some(summary) = h_summary {
                for fingerprint in &summary.read_fingerprints {
                    gate.record_read_progress(&self.session_id, fingerprint);
                }
            }
            gate.record_no_write_step(&self.session_id);
        }
        let micro_hint = h_summary.and_then(|summary| {
            let spec = run_code_micro_hint_spec(summary);
            gate.evaluate_post_result(
                features,
                &self.session_id,
                harness_runtime::RuleId::MicroHintOnly,
                harness_runtime::ActionSignature::new("run_code", "micro"),
                spec.is_some(),
                spec.map_or("", |(message, _)| message),
                spec.map(|(_, api)| api.to_owned()),
                ctx,
            )
        });
        let final_hint = macro_hint.as_ref().or(micro_hint.as_ref());
        harness_runtime::apply_hint_to_output(features, &output, final_hint, false)
    }

    pub(in crate::runtime_bridge) fn behavior_gate_postprocess_classic(
        &self,
        features: &HarnessFeatures,
        applied_changes: usize,
        pending_hint: Option<&harness_runtime::SoftGateHint>,
        read_check: Option<(&str, &Value, &Value)>,
        output: String,
    ) -> String {
        if !features.soft_gate {
            return output;
        }
        let ctx = self.gate_context();
        let gate_arc = self.ensure_behavior_gate();
        let post_hint = {
            let mut gate = gate_arc.lock().expect("behavior_gate lock");
            if applied_changes > 0 {
                gate.record_effective_write(&self.session_id);
            } else {
                if let Some((name, args, result)) = read_check {
                    let action = canonical_permission_action(name);
                    let observed = run_code_host::read_fingerprint(action, result).or_else(|| {
                        (action == "bash" && result["status"] == "succeeded")
                            .then(|| run_code_host::command_fingerprint(args))
                    });
                    if let Some(key) = observed {
                        gate.record_read_progress(&self.session_id, &key);
                    }
                }
                gate.record_no_write_step(&self.session_id);
            }
            if pending_hint.is_none() {
                if let Some((name, input, result_val)) = read_check {
                    classic_read_micro_hint_spec(name, input, result_val).and_then(|(msg, api)| {
                        gate.evaluate_post_result(
                            features,
                            &self.session_id,
                            harness_runtime::RuleId::MicroHintOnly,
                            harness_runtime::ActionSignature::new("read", "micro"),
                            true,
                            msg,
                            Some(api.to_owned()),
                            ctx,
                        )
                    })
                } else {
                    None
                }
            } else {
                None
            }
        };
        let effective_hint = pending_hint.or(post_hint.as_ref());
        harness_runtime::apply_hint_to_output(features, &output, effective_hint, false)
    }
}

fn emit_behavior_soft_reject_state(
    dispatcher: &Dispatcher,
    session_id: &str,
    call_id: &CallId,
    name: &str,
    effect_class: &str,
    reject: &harness_runtime::BehaviorSoftReject,
) {
    append_observed_event(
        dispatcher,
        session_id,
        "tool.state",
        None,
        json!({
            "call_id": call_id.as_str(),
            "state": "behavior_soft_reject",
            "name": name,
            "effect_class": effect_class,
            "code": reject.code,
            "rule_id": reject.rule_id,
            "message": reject.message,
        }),
        None,
        auth::now_ms(),
    );
}

/// The user has clearly asked for a session that changes no files. Only clear phrases count: "do not touch the existing
/// tests" limits a part of the work.
pub(super) fn text_is_readonly_intent(user_input: &str) -> bool {
    let lower = user_input.to_ascii_lowercase();
    [
        "只读",
        "不改文件",
        "不要改文件",
        "不要修改文件",
        "不修改文件",
        "不要修改任何",
        "不改任何",
        "仅分析",
        "只分析",
        "只做分析",
        "仅审查",
        "只审查",
        "只做审查",
    ]
    .iter()
    .any(|k| user_input.contains(k))
        || [
            "read-only",
            "readonly",
            "analysis only",
            "review only",
            "do not modify any",
            "don't modify any",
            "no file changes",
            "do not edit any",
            "don't edit any",
        ]
        .iter()
        .any(|k| lower.contains(k))
}

pub(super) fn text_forbids_delegation(user_input: &str) -> bool {
    let lower = user_input.to_ascii_lowercase();
    user_input.contains("不要委派")
        || user_input.contains("别委派")
        || user_input.contains("不要使用子代理")
        || user_input.contains("不用子代理")
        || user_input.contains("亲自执行")
        || lower.contains("do not delegate")
        || lower.contains("don't delegate")
        || lower.contains("no subagent")
        || lower.contains("without delegating")
}

fn build_action_signature(name: &str, input: &Value) -> harness_runtime::ActionSignature {
    let canonical = canonical_permission_action(name);
    match canonical {
        "run_code" => harness_runtime::ActionSignature::new("run_code", "main"),
        "read" => {
            harness_runtime::ActionSignature::new("read_file", input.get("path").and_then(Value::as_str).unwrap_or(""))
        }
        "grep" => harness_runtime::ActionSignature::new(
            "grep_search",
            input.get("path").or_else(|| input.get("pattern")).and_then(Value::as_str).unwrap_or(""),
        ),
        "glob" => harness_runtime::ActionSignature::new(
            "glob_search",
            input.get("pattern").and_then(Value::as_str).unwrap_or(""),
        ),
        "bash" => harness_runtime::ActionSignature::new(
            "bash_exec",
            input
                .get("cmd")
                .or_else(|| input.get("command"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .split_whitespace()
                .next()
                .unwrap_or(""),
        ),
        "edit" | "write" => {
            harness_runtime::ActionSignature::new("file_write", input.get("path").and_then(Value::as_str).unwrap_or(""))
        }
        other => harness_runtime::ActionSignature::new(other, ""),
    }
}

fn build_repeat_key(name: &str, input: &Value) -> Option<String> {
    let canonical = canonical_permission_action(name);
    if canonical == "run_code" {
        let code = input.get("code").and_then(Value::as_str)?.trim();
        if code.is_empty() {
            return None;
        }
        return Some(format!("run_code:{}", blake3::hash(code.as_bytes()).to_hex()));
    }
    let mut normalized = input.clone();
    if let Some(obj) = normalized.as_object_mut() {
        obj.remove("rationale");
        obj.remove("timeout_ms");
        obj.remove("background");
        obj.remove("foreground_wait_ms");
    }
    Some(format!("{canonical}:{normalized}"))
}

/// A whole file up to this size is best read at once; only a larger one gets the hint to read a part.
pub(in crate::runtime_bridge) const WHOLE_FILE_READ_HINT_MIN_LINES: u64 = 200;
pub(in crate::runtime_bridge) const WHOLE_FILE_READ_HINT_MIN_BYTES: u64 = 8000;

fn is_whole_file_read_input(input: &Value) -> bool {
    let has_range = input.get("start").is_some_and(|v| !v.is_null())
        || input.get("end").is_some_and(|v| !v.is_null())
        || input.get("outline_only").and_then(Value::as_bool).unwrap_or(false);
    !has_range
}

fn classic_read_micro_hint_spec(name: &str, input: &Value, result: &Value) -> Option<(&'static str, &'static str)> {
    if canonical_permission_action(name) != "read" || !is_whole_file_read_input(input) {
        return None;
    }
    let total_lines = result.get("total_lines").and_then(Value::as_u64).unwrap_or(0);
    let bytes = result.get("bytes").and_then(Value::as_u64).unwrap_or(0);
    (total_lines > WHOLE_FILE_READ_HINT_MIN_LINES || bytes > WHOLE_FILE_READ_HINT_MIN_BYTES).then_some((
        "整文件读取消耗较多上下文；已知目标区间时可传 start/end 分段或 outline_only: true。",
        "read({ path, start, end })",
    ))
}

fn classic_micro_hint_spec(name: &str, input: &Value) -> Option<(&'static str, &'static str)> {
    match canonical_permission_action(name) {
        "grep" => {
            let has_ctx = input.get("context_lines").and_then(Value::as_u64).is_some_and(|n| n > 0)
                || input.get("before").and_then(Value::as_u64).is_some_and(|n| n > 0)
                || input.get("after").and_then(Value::as_u64).is_some_and(|n| n > 0);
            (!has_ctx).then_some((
                "grep 未传 context_lines；传 context_lines: 3 可直接获得命中上下文与 rev_short。",
                "grep({ pattern, path, context_lines: 3 })",
            ))
        }
        _ => None,
    }
}

fn run_code_micro_hint_spec(summary: &run_code_host::HSummary) -> Option<(&'static str, &'static str)> {
    if summary.grep.calls > 0
        && summary.grep.context_lines_calls == 0
        && summary.grep.before_calls == 0
        && summary.grep.after_calls == 0
    {
        return Some((
            "h.grep 未带 context_lines；传 context_lines: 3 可直接获得命中上下文与 rev_short，省去额外 h.read 往返。",
            "h.grep(pattern, { path, context_lines: 3 })",
        ));
    }
    if summary.read.large_whole_file_calls > 0 {
        return Some((
            "h.read 读取了整文件；如已知目标区域，可用 start/end 分段或 outline_only: true 减少上下文开销。",
            "h.read(path, { start, end })",
        ));
    }
    if summary.read.overlap_calls > 0 {
        return Some((
            "本次 run_code 内存在重叠区间重复 h.read；可复用已有行号切片并合并读取范围。",
            "h.read(path, { start, end })",
        ));
    }
    if summary.total_calls == 1 && summary.error_count == 0 {
        let is_single_simple_probe = summary.by_tool.len() == 1
            && summary.by_tool.keys().next().is_some_and(|k| matches!(k.as_str(), "read" | "grep" | "glob"));
        if is_single_simple_probe {
            return Some((
                "本次 run_code 仅执行了 1 次 h.* 调用；可在同一段脚本内组合搜索、读取与校验以减少往返轮次。",
                "await h.grep(...); await h.read(...);",
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::text_is_readonly_intent;
    #[test]
    fn detects_explicit_readonly_requests_only() {
        assert!(text_is_readonly_intent("只读分析这个仓库，不要提交"));
        assert!(text_is_readonly_intent("Please do a Read-Only review"));
        assert!(text_is_readonly_intent("离线分析任务（只读，不跑任何实验）"));
        assert!(!text_is_readonly_intent("补 pytest 测试，不要改动已有的测试文件"));
        assert!(!text_is_readonly_intent("修复这个 bug 并跑测试"));
    }
}
