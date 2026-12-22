use std::collections::HashSet;
use std::path::{Path, PathBuf};

use harness_types::{BackendEvent, CallId, ModelEvent, ProviderError, TokenUsage};
use serde_json::{json, Value};

use super::config::{bucket_for_model, HARNESS_MCP_SERVER_NAME, SCHEMA_DRIFT_SAMPLE_MAX_BYTES};
use super::resident::{is_transcript_error_step, IncrementalTranscriptReader};
/// Best-effort 只读尾随 `transcript_full.jsonl` 中的思考正文（不写文件、不阻塞）。
pub fn read_new_thinking_from_transcript(
    brain_dir: &Path,
    conv_id: &str,
    seen_steps: &mut HashSet<u64>,
) -> Vec<String> {
    collect_thinking(&mut IncrementalTranscriptReader::new(), brain_dir, conv_id, seen_steps)
}

fn collect_thinking(reader: &mut IncrementalTranscriptReader, brain_dir: &Path, conv_id: &str, seen_steps: &mut HashSet<u64>) -> Vec<String> {
    reader.refresh(brain_dir, conv_id);
    let mut out = Vec::new();
    for v in reader.steps.drain(..) {
        let step_idx = v
            .get("step_index")
            .and_then(Value::as_u64)
            .unwrap_or(u64::MAX);
        if step_idx != u64::MAX && seen_steps.contains(&step_idx) {
            continue;
        }
        let thinking = AgyStreamParser::extract_step_thinking(&v);
        if let Some(text) = thinking {
            if step_idx != u64::MAX {
                seen_steps.insert(step_idx);
            }
            out.push(text.to_owned());
        }
    }
    out
}

/// 将 `call_mcp_tool`（或直接内置名）还原为 harness 工具名与参数。
pub fn restore_mcp_tool_call(raw_name: &str, params: &Value) -> (String, Value) {
    if raw_name == "call_mcp_tool" {
        let server = params
            .get("ServerName")
            .and_then(Value::as_str)
            .unwrap_or("");
        let tool = params
            .get("ToolName")
            .and_then(Value::as_str)
            .unwrap_or("call_mcp_tool");
        let args = params
            .get("Arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if server == HARNESS_MCP_SERVER_NAME || server.is_empty() {
            (harness_tools::mcp::restore_legacy_anode_tool_name(tool), args)
        } else {
            (format!("{server}/{tool}"), args)
        }
    } else {
        let name = raw_name.strip_prefix("mcp_harness_").unwrap_or(raw_name);
        (harness_tools::mcp::restore_legacy_anode_tool_name(name), params.clone())
    }
}

/// AGY 在 `-p` 模式下没登录时的提示，之后它会等人登录 / What a signed-out AGY prints in `-p` mode before it waits for a sign-in.
pub(super) fn is_signed_out(stderr: &str) -> bool {
    stderr.contains("Authentication required. Please visit the URL")
}

pub(super) fn is_rate_limit_text(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    lower.contains("resource_exhausted")
        || lower.contains("429")
        || lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("quota exceeded")
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

pub(super) fn tail_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut start = s.len() - max_bytes;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

#[cfg(test)]
mod tail_tests {
    use super::*;

    #[test]
    fn stderr_tail_respects_utf8_boundaries() {
        // 9000 bytes; the naive cut at len - 8192 lands inside a character.
        let cjk = "中".repeat(3000);
        let tail = tail_utf8_bytes(&cjk, 8192);
        assert!(tail.len() <= 8192 && tail.ends_with('中'));
        let lossy = String::from_utf8_lossy(&[0xFF; 9000]).into_owned();
        let tail = tail_utf8_bytes(&lossy, 8192);
        assert!(tail.len() <= 8192 && tail.chars().all(|c| c == '\u{FFFD}'));
        assert_eq!(tail_utf8_bytes("short", 8192), "short");
    }
}

/// 无状态/流式 `agy` `stream-json` 解析器 / Stateful parser for `agy` stream-json output lines.
pub struct AgyStreamParser {
    model_id: String,
    agy_version: String,
    brain_dir: Option<PathBuf>,
    pub conversation_id: Option<String>,
    pub saw_init: bool,
    pub saw_result: bool,
    pub emitted_finished: bool,
    emitted_conv_checkpoint: bool,
    emitted_text_any: bool,
    /// 本回合是否已有工具步骤进入 ACTIVE/DONE/ERROR（即已产生副作用）。
    /// Whether any tool step reached ACTIVE/DONE/ERROR in this turn (side effects exist).
    pub had_tool_step: bool,
    pub active_tool: Option<String>,
    pub last_active_tool: Option<String>,
    pub last_tool_command: Option<String>,
    pub denied_actions: Vec<Value>,
    pub rate_limited_message: Option<String>,
    seen_thinking_steps: HashSet<u64>,
    thinking_reader: Option<IncrementalTranscriptReader>,
    pub(crate) defer_sync_thinking_poll: bool,
    pub(super) scoped_usage: bool,
    pub(super) rate_limited_summary: Option<TokenUsage>,
    step_usage_sum: Option<TokenUsage>,
    seen_usage_steps: HashSet<u64>,
    raw_sample: String,
}

impl AgyStreamParser {
    pub fn new(
        model_id: impl Into<String>,
        agy_version: impl Into<String>,
        brain_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            model_id: model_id.into(),
            agy_version: agy_version.into(),
            brain_dir,
            conversation_id: None,
            saw_init: false,
            saw_result: false,
            emitted_finished: false,
            emitted_conv_checkpoint: false,
            emitted_text_any: false,
            had_tool_step: false,
            active_tool: None,
            last_active_tool: None,
            last_tool_command: None,
            denied_actions: Vec::new(),
            rate_limited_message: None,
            seen_thinking_steps: HashSet::new(),
            thinking_reader: Some(IncrementalTranscriptReader::new()),
            defer_sync_thinking_poll: false,
            scoped_usage: false,
            rate_limited_summary: None,
            step_usage_sum: None,
            seen_usage_steps: HashSet::new(),
            raw_sample: String::new(),
        }
    }

    pub(super) fn extract_step_thinking(v: &Value) -> Option<&str> {
        v.get("thinking")
            .or_else(|| v.get("thought"))
            .or_else(|| v.get("thinking_text"))
            .or_else(|| v.get("reasoning"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub fn poll_thinking(&mut self) -> Vec<Result<BackendEvent,ProviderError>> {
        match (self.thinking_reader.as_mut(), self.brain_dir.as_deref(), self.conversation_id.as_deref()) {
            (Some(reader), Some(root), Some(cid)) => collect_thinking(reader, root, cid, &mut self.seen_thinking_steps)
                .into_iter()
                .map(|text| Ok(BackendEvent::Model(ModelEvent::ReasoningDelta { text })))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Spawn a non-blocking transcript thinking read on Tokio's blocking thread pool so
    /// the 250ms AGY thinking poll never stalls async worker threads.
    pub(crate) fn spawn_thinking_poll(
        &mut self,
    ) -> Option<tokio::task::JoinHandle<(IncrementalTranscriptReader, HashSet<u64>, Vec<Result<BackendEvent, ProviderError>>)>> {
        let root = self.brain_dir.clone()?;
        let cid = self.conversation_id.clone()?;
        let mut reader = self.thinking_reader.take()?;
        let mut seen = std::mem::take(&mut self.seen_thinking_steps);
        Some(tokio::task::spawn_blocking(move || {
            let events = collect_thinking(&mut reader, &root, &cid, &mut seen)
                .into_iter()
                .map(|text| Ok(BackendEvent::Model(ModelEvent::ReasoningDelta { text })))
                .collect();
            (reader, seen, events)
        }))
    }

    pub(crate) fn restore_thinking_poll(
        &mut self,
        reader: IncrementalTranscriptReader,
        seen: HashSet<u64>,
    ) {
        self.thinking_reader = Some(reader);
        self.seen_thinking_steps.extend(seen);
    }

    pub(crate) async fn poll_thinking_async(&mut self) -> Vec<Result<BackendEvent, ProviderError>> {
        let Some(handle) = self.spawn_thinking_poll() else {
            return Vec::new();
        };
        match handle.await {
            Ok((reader, seen, events)) => {
                self.restore_thinking_poll(reader, seen);
                events
            }
            Err(_) => {
                self.thinking_reader = Some(IncrementalTranscriptReader::new());
                Vec::new()
            }
        }
    }

    fn append_raw_sample(&mut self, line: &str) {
        if self.raw_sample.len() >= SCHEMA_DRIFT_SAMPLE_MAX_BYTES {
            return;
        }
        let rem = SCHEMA_DRIFT_SAMPLE_MAX_BYTES - self.raw_sample.len();
        if line.len() < rem {
            self.raw_sample.push_str(line);
            self.raw_sample.push('\n');
        } else {
            self.raw_sample.push_str(&truncate_utf8_bytes(line, rem));
        }
    }

    pub(super) fn maybe_capture_conv(
        &mut self,
        conv: Option<&str>,
        out: &mut Vec<Result<BackendEvent, ProviderError>>,
    ) {
        let Some(c) = conv.map(str::trim).filter(|s| !s.is_empty()) else {
            return;
        };
        if self.conversation_id.is_none() {
            self.conversation_id = Some(c.to_owned());
        }
        if !self.emitted_conv_checkpoint {
            self.emitted_conv_checkpoint = true;
            out.push(Ok(BackendEvent::CheckpointCaptured {
                backend_checkpoint_ref: c.to_owned(),
            }));
        }
    }

    fn map_usage(&self, u: &Value) -> TokenUsage {
        let input_tokens = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
        let output_tokens = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
        let cache_read_tokens = u.get("cache_read_tokens").and_then(Value::as_u64).unwrap_or(0);
        let thinking_tokens = u.get("thinking_tokens").and_then(Value::as_u64);
        TokenUsage {
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens: 0,
            reasoning_tokens: thinking_tokens,
            cache_write_known: false,
            cache_write_5m_tokens: None,
            cache_write_1h_tokens: None,
            cache_write_30m_tokens: None,
            cache_write_12h_tokens: None,
            quota_bucket_id: Some(bucket_for_model(&self.model_id)),
        }
    }

    fn emit_reasoning_step(
        &mut self,
        step_index: u64,
        text: &str,
        out: &mut Vec<Result<BackendEvent, ProviderError>>,
    ) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        if step_index != u64::MAX && !self.seen_thinking_steps.insert(step_index) {
            return;
        }
        out.push(Ok(BackendEvent::Model(ModelEvent::ReasoningDelta {
            text: trimmed.to_owned(),
        })));
    }

    fn emit_text_delta(
        &mut self,
        text: &str,
        out: &mut Vec<Result<BackendEvent, ProviderError>>,
    ) {
        if text.is_empty() {
            return;
        }
        self.emitted_text_any = true;
        out.push(Ok(BackendEvent::Model(ModelEvent::TextDelta {
            text: text.to_owned(),
        })));
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_tool_step(
        &mut self,
        call_suffix: Option<usize>,
        step_index: u64,
        raw_tool: &str,
        params: &Value,
        state: &str,
        error_msg: Option<&str>,
        out: &mut Vec<Result<BackendEvent, ProviderError>>,
    ) {
        let conv_prefix = self.conversation_id.as_deref().unwrap_or("unknown");
        let call_id = match call_suffix {
            Some(idx) if idx > 0 => CallId::new(format!("{conv_prefix}:{step_index}:{idx}")),
            _ => CallId::new(format!("{conv_prefix}:{step_index}")),
        };
        if let Some(cmd_line) = params.get("CommandLine").and_then(Value::as_str) {
            self.last_tool_command = Some(cmd_line.to_owned());
        }
        let (restored_name, restored_input) = restore_mcp_tool_call(raw_tool, params);
        if state == "ACTIVE" || state == "DONE" || state == "ERROR" {
            self.had_tool_step = true;
        }
        if state == "ACTIVE" {
            self.active_tool = Some(restored_name.clone());
            self.last_active_tool = Some(restored_name.clone());
            out.push(Ok(BackendEvent::Model(ModelEvent::ToolCall {
                call_id,
                name: restored_name,
                input: restored_input,
            })));
        } else if state == "DONE" || state == "ERROR" {
            self.active_tool = None;
            if state == "ERROR" {
                if let Some(msg) = error_msg {
                    if is_rate_limit_text(msg) {
                        self.rate_limited_message = Some(msg.to_owned());
                    }
                }
            }
        }
    }

    pub(super) fn usage_event(&self, usage: TokenUsage, turn_total: bool) -> BackendEvent {
        if self.scoped_usage {
            BackendEvent::AgyUsage { usage, turn_total }
        } else {
            // Preserve the existing turn-total usage stream for main sessions.
            BackendEvent::Model(ModelEvent::Usage { usage })
        }
    }

    fn emit_step_usage(
        &mut self,
        step_index: Option<u64>,
        step_u: TokenUsage,
        out: &mut Vec<Result<BackendEvent, ProviderError>>,
    ) {
        if let Some(idx) = step_index {
            if !self.seen_usage_steps.insert(idx) {
                return;
            }
        }
        let cumulative = match &mut self.step_usage_sum {
            None => {
                self.step_usage_sum = Some(step_u.clone());
                step_u.clone()
            }
            Some(acc) => {
                acc.input_tokens = acc.input_tokens.saturating_add(step_u.input_tokens);
                acc.output_tokens = acc.output_tokens.saturating_add(step_u.output_tokens);
                acc.cache_read_tokens = acc.cache_read_tokens.saturating_add(step_u.cache_read_tokens);
                acc.cache_write_tokens = acc.cache_write_tokens.saturating_add(step_u.cache_write_tokens);
                acc.reasoning_tokens = match (acc.reasoning_tokens, step_u.reasoning_tokens) {
                    (Some(a), Some(b)) => Some(a.saturating_add(b)),
                    (a, b) => a.or(b),
                };
                acc.clone()
            }
        };
        if self.scoped_usage {
            out.push(Ok(BackendEvent::AgyUsage {
                usage: step_u,
                turn_total: false,
            }));
            return;
        }
        // Per-request context snapshot must precede RequestCacheUsage and PartialUsage so
        // terminal cumulative `result.usage` never overwrites true window occupancy.
        let context_tokens = step_u.total_input_tokens();
        if context_tokens > 0 {
            out.push(Ok(BackendEvent::Model(ModelEvent::ContextSnapshot {
                input_tokens: context_tokens,
            })));
        }
        if context_tokens > 0 || step_u.cache_read_tokens > 0 || step_u.cache_write_tokens > 0 {
            out.push(Ok(BackendEvent::Model(ModelEvent::RequestCacheUsage {
                cache_read_tokens: step_u.cache_read_tokens,
                cache_write_tokens: step_u.cache_write_tokens,
            })));
        }
        out.push(Ok(BackendEvent::Model(ModelEvent::PartialUsage {
            usage: cumulative,
        })));
    }

    fn emit_turn_success(
        &mut self,
        fallback_response: Option<&str>,
        summary_usage: Option<TokenUsage>,
        poll_transcript_thinking: bool,
        out: &mut Vec<Result<BackendEvent, ProviderError>>,
    ) {
        self.saw_result = true;
        self.emitted_finished = true;
        self.rate_limited_message = None;
        self.rate_limited_summary = None;
        if !self.emitted_text_any {
            if let Some(resp) = fallback_response {
                self.emit_text_delta(resp, out);
            }
        }
        if let Some(usage) = summary_usage {
            out.push(Ok(self.usage_event(usage, true)));
        }
        if poll_transcript_thinking && !self.defer_sync_thinking_poll {
            out.extend(self.poll_thinking());
        }
        out.push(Ok(BackendEvent::Model(ModelEvent::Finished {
            finish_reason: "stop".to_owned(),
            native_finish_reason: Some("SUCCESS".to_owned()),
        })));
    }

    fn emit_turn_failure(
        &mut self,
        status: &str,
        err_msg: &str,
        summary_usage: Option<TokenUsage>,
        out: &mut Vec<Result<BackendEvent, ProviderError>>,
    ) {
        self.saw_result = true;
        if is_rate_limit_text(err_msg) {
            self.rate_limited_message = Some(err_msg.to_owned());
            // The runner settles this summary only if there is no replacement attempt.
            self.rate_limited_summary = summary_usage;
        } else if let Some(usage) = summary_usage {
            out.push(Ok(self.usage_event(usage, true)));
        }
        out.push(Err(ProviderError::Protocol {
            message: format!("agy turn failed (status={status}): {err_msg}"),
        }));
    }

    /// 喂入 `transcript_full.jsonl` 单步对象，复用 `stream-json` 同一套事件与工具还原逻辑。
    pub fn feed_transcript_step(
        &mut self,
        conv_id: Option<&str>,
        step: &Value,
    ) -> Vec<Result<BackendEvent, ProviderError>> {
        let mut out = Vec::new();
        self.maybe_capture_conv(conv_id, &mut out);
        if self.conversation_id.is_some() {
            self.saw_init = true;
        }
        if is_transcript_error_step(step) {
            let err = step
                .get("error")
                .and_then(Value::as_str)
                .or_else(|| step.get("error").and_then(|e| e.get("message")).and_then(Value::as_str))
                .or_else(|| step.get("content").and_then(Value::as_str))
                .unwrap_or("");
            if is_rate_limit_text(err) {
                self.rate_limited_message = Some(err.to_owned());
            }
            return out;
        }
        let is_done_model = step.get("source").and_then(Value::as_str) == Some("MODEL")
            && step.get("type").and_then(Value::as_str) == Some("PLANNER_RESPONSE")
            && step.get("status").and_then(Value::as_str) == Some("DONE");
        if !is_done_model {
            return out;
        }

        let step_index = step.get("step_index").and_then(Value::as_u64).unwrap_or(0);
        if let Some(thought) = Self::extract_step_thinking(step) {
            self.emit_reasoning_step(step_index, thought, &mut out);
        }
        if let Some(content) = step.get("content").and_then(Value::as_str) {
            self.emit_text_delta(content, &mut out);
        }
        if let Some(tool_calls) = step.get("tool_calls").and_then(Value::as_array) {
            for (idx, tc) in tool_calls.iter().enumerate() {
                let raw_tool = tc
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool");
                let params = tc
                    .get("args")
                    .or_else(|| tc.get("parameters"))
                    .unwrap_or(&Value::Null);
                self.emit_tool_step(Some(idx), step_index, raw_tool, params, "ACTIVE", None, &mut out);
                self.active_tool = None;
            }
        }
        if step.get("input_tokens").is_some()
            || step.get("output_tokens").is_some()
            || step.get("cache_read_tokens").is_some()
            || step.get("thinking_tokens").is_some()
        {
            let u = self.map_usage(step);
            self.emit_step_usage(step.get("step_index").and_then(Value::as_u64), u, &mut out);
        }
        out
    }

    /// 结束 `transcript_full.jsonl` 交互回合，发出汇总 `Usage` 与 `Finished`。
    pub fn finish_transcript_turn(
        &mut self,
        conv_id: Option<&str>,
        final_text: Option<&str>,
    ) -> Vec<Result<BackendEvent, ProviderError>> {
        let mut out = Vec::new();
        self.maybe_capture_conv(conv_id, &mut out);
        let summary = self.step_usage_sum.take();
        self.emit_turn_success(final_text, summary, false, &mut out);
        out
    }

    /// 喂入一行 JSONL，返回映射出的 `BackendEvent` 列表。
    pub fn feed_line(&mut self, line: &str) -> Vec<Result<BackendEvent, ProviderError>> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        self.append_raw_sample(trimmed);

        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            return Vec::new();
        };
        let Some(event_name) = v.get("event").and_then(Value::as_str) else {
            return Vec::new();
        };

        let mut out = Vec::new();
        match event_name {
            "init" => {
                self.saw_init = true;
                self.maybe_capture_conv(v.get("conversation_id").and_then(Value::as_str), &mut out);
            }
            "step_update" => {
                let Some(su) = v.get("step_update") else {
                    return out;
                };
                self.maybe_capture_conv(su.get("conversation_id").and_then(Value::as_str), &mut out);
                let step_type = su.get("step_type").and_then(Value::as_str).unwrap_or("");
                let state = su.get("state").and_then(Value::as_str).unwrap_or("");
                let step_index = su.get("step_index").and_then(Value::as_u64).unwrap_or(0);

                match step_type {
                    "agent_response" => {
                        if state == "ACTIVE" || state == "DONE" {
                            if let Some(delta) = su.get("text_delta").and_then(Value::as_str) {
                                self.emit_text_delta(delta, &mut out);
                            }
                        }
                        if state == "DONE" {
                            if !self.defer_sync_thinking_poll {
                                out.extend(self.poll_thinking());
                            }
                            // Per-step usage emits ContextSnapshot + RequestCacheUsage + PartialUsage;
                            // the turn-total Usage is emitted once on `result`.
                            if let Some(u) = su.get("usage") {
                                let step_idx = su.get("step_index").and_then(Value::as_u64);
                                let mapped = self.map_usage(u);
                                self.emit_step_usage(step_idx, mapped, &mut out);
                            }
                        }
                    }
                    "tool" => {
                        let info = su.get("tool_info").unwrap_or(&Value::Null);
                        let raw_tool = su
                            .get("tool_name")
                            .and_then(Value::as_str)
                            .or_else(|| info.get("name").and_then(Value::as_str))
                            .unwrap_or("tool");
                        let params = info.get("parameters").unwrap_or(&Value::Null);
                        let err_msg = info
                            .get("error")
                            .and_then(|e| e.get("message"))
                            .and_then(Value::as_str);
                        self.emit_tool_step(None, step_index, raw_tool, params, state, err_msg, &mut out);
                    }
                    _ => {}
                }
            }
            "result" => {
                self.saw_result = true;
                let Some(res) = v.get("result") else {
                    return out;
                };
                self.maybe_capture_conv(res.get("conversation_id").and_then(Value::as_str), &mut out);
                let summary_usage = res.get("usage")
                    .filter(|u| !self.scoped_usage || u.is_object())
                    .map(|u| self.map_usage(u));

                let denied = res
                    .get("denied_actions")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if !denied.is_empty() {
                    self.denied_actions = denied.clone();
                    let summary: Vec<String> = denied
                        .iter()
                        .map(|d| {
                            let act = d.get("action").and_then(Value::as_str).unwrap_or("unknown");
                            let disp = d
                                .get("display_name")
                                .and_then(Value::as_str)
                                .unwrap_or(act);
                            format!("{act}({disp})")
                        })
                        .collect();
                    let cmd_hint = self
                        .last_tool_command
                        .as_deref()
                        .map(|c| format!("; command={c}"))
                        .unwrap_or_default();
                    out.push(Ok(BackendEvent::Warning {
                        message: format!("DENIED_ACTIONS: [{}]{cmd_hint}", summary.join(", ")),
                    }));
                    if let Some(usage) = summary_usage {
                        out.push(Ok(self.usage_event(usage, true)));
                    }
                    out.push(Ok(BackendEvent::Model(ModelEvent::Finished {
                        finish_reason: "denied".to_owned(),
                        native_finish_reason: Some("denied_actions".to_owned()),
                    })));
                    return out;
                }

                let status = res.get("status").and_then(Value::as_str).unwrap_or("");
                if status != "SUCCESS" {
                    let err_msg = res
                        .get("error")
                        .and_then(Value::as_str)
                        .or_else(|| res.get("response").and_then(Value::as_str))
                        .unwrap_or(status)
                        .to_owned();
                    let failure_usage = if self.scoped_usage { summary_usage } else { None };
                    self.emit_turn_failure(status, &err_msg, failure_usage, &mut out);
                    return out;
                }

                self.emit_turn_success(
                    res.get("response").and_then(Value::as_str),
                    summary_usage,
                    true,
                    &mut out,
                );
            }
            _ => {}
        }
        out
    }

    /// 进程退出时收尾判定（Interrupted / SCHEMA_DRIFT / 异常退出）。
    pub fn finish_on_exit(
        &mut self,
        exit_code: Option<i32>,
        we_killed: bool,
        stderr: &str,
    ) -> Vec<Result<BackendEvent, ProviderError>> {
        let mut out = Vec::new();
        let has_init_or_conv = self.saw_init || self.conversation_id.is_some();

        if we_killed && !self.saw_result {
            out.push(Ok(BackendEvent::StateChanged {
                state: "interrupted".to_owned(),
            }));
            out.push(Err(ProviderError::Cancelled));
            return out;
        }

        if exit_code == Some(0) && (!has_init_or_conv || !self.saw_result) {
            let mut missing = Vec::new();
            if !has_init_or_conv {
                missing.push("init/conversation_id");
            }
            if !self.saw_result {
                missing.push("result");
            }
            let sample = truncate_utf8_bytes(&self.raw_sample, SCHEMA_DRIFT_SAMPLE_MAX_BYTES);
            out.push(Err(ProviderError::Protocol {
                message: format!(
                    "SCHEMA_DRIFT (agy {}): exit 0 missing {}; sample={}",
                    self.agy_version,
                    missing.join(" & "),
                    sample
                ),
            }));
            return out;
        }

        if !self.saw_result {
            if is_signed_out(stderr) {
                out.push(Err(ProviderError::AuthRequired {
                    message: "AGY 未登录，请在设置里登录 AGY 账号 / AGY is signed out; sign in under Settings".to_owned(),
                }));
                return out;
            }
            if is_rate_limit_text(stderr) {
                self.rate_limited_message = Some(stderr.to_owned());
            }
            let tail: String = stderr
                .chars()
                .rev()
                .take(400)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            out.push(Err(ProviderError::Protocol {
                message: format!(
                    "agy exited ({exit_code:?}) without result (agy {}): {tail}",
                    self.agy_version
                ),
            }));
        }
        out
    }
}
