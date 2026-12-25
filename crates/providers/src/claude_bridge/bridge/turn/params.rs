//! What the bridge gets with `initialize` and with a turn.

use std::path::Path;

use serde_json::{json, Value};

use super::super::super::{
    bridge_effort_params, normalize_claude_model, resolve_claude_transcript_path, thinking_level_to_bridge_params,
    ClaudeSessionState, McpBundle,
};
use super::TurnStart;
use crate::{ClaudeBridgeConfig, ClaudeChannel};

/// What every start of the bridge process sends.
pub(in crate::claude_bridge::bridge) fn initialize_params(config: &ClaudeBridgeConfig, cwd: &Path) -> Value {
    let mut params = json!({
        "cwd": harness_process::path_for_node(cwd).to_string_lossy(),
        "enable_thinking_tail_strip": config.enable_thinking_tail_strip,
    });
    if let Some(cli) = &config.cli_executable {
        params["cli_executable"] = json!(harness_process::path_for_node(cli).to_string_lossy());
    }
    params
}

impl TurnStart {
    /// The conversation, which a new process needs to know as much as a turn.
    fn add_conversation(&self, params: &mut Value, model: &str, state: &ClaudeSessionState, mcp: Option<&McpBundle>) {
        params["model"] = json!(model);
        let system = state.system_layers.join("\n\n");
        if !system.trim().is_empty() {
            params["system_prompt"] = json!(system);
        }
        if let Some(native) = self.turn.entry.native_id() {
            params["session_id"] = json!(native);
        }
        if let Some(mcp) = mcp {
            params["mcp_servers"] = mcp.mcp_servers.clone();
            params["mcp_config_path"] = json!(mcp.mcp_config_path.to_string_lossy());
        }
    }

    /// For the `initialize` of a new process of this session.
    pub(super) fn process_params(&self, state: &ClaudeSessionState, mcp: Option<&McpBundle>) -> Value {
        let mut params = initialize_params(&self.turn.config, Path::new(&state.workspace_root));
        self.add_conversation(&mut params, &normalize_claude_model(&state.model_id), state, mcp);
        params
    }

    /// For `send_turn` and `rewind`.
    pub(super) fn turn_params(&self, state: &ClaudeSessionState, mcp: Option<&McpBundle>) -> Value {
        let (turn, options) = (&self.turn, &self.request.options);
        let model = normalize_claude_model(&state.model_id);
        let mut prompt = self.request.user_prompt.clone();
        if let Some(summary) = options.system_squash.as_deref().filter(|summary| !summary.trim().is_empty()) {
            prompt = format!("[Rewind-Squash Summary]\n{summary}\n\n{prompt}");
        }
        let has_images = !options.image_content.is_empty();
        let mut params = json!({
            "streaming_input": options.streaming_input || has_images,
            "poll_quota": options.poll_quota,
        });
        if has_images {
            let mut content = vec![json!({"type":"text","text":prompt})];
            content.extend(options.image_content.iter().cloned());
            params["prompt"] = json!(content);
        } else {
            params["prompt"] = json!(prompt);
        }
        self.add_conversation(&mut params, &model, state, mcp);

        let advertised = options.effort_levels.as_deref();
        let (effort, thinking_tokens) = advertised
            .and_then(|levels| crate::capabilities::advertised_upper_effort(levels, state.thinking))
            .map(bridge_effort_params)
            .unwrap_or_else(|| thinking_level_to_bridge_params(&model, state.thinking));
        let strip_guard = *turn.entry.tail_strip_guard.lock().expect("tail_strip_guard");
        let handoff = options.context_handoff.as_ref().filter(|_| turn.channel != ClaudeChannel::InteractiveCli);
        let transcript = options.resume_session_at.as_ref().and_then(|_| turn.entry.native_id()).and_then(|native| {
            let profile = turn.config.effective_claude_config_dir();
            resolve_claude_transcript_path(&native, Path::new(&state.workspace_root), profile)
        });
        let cache_ttl = |ttl| json!({"CLAUDE_CODE_PROMPT_CACHE_TTL": if ttl == 3600 { "1h" } else { "5m" }});
        let optional = [
            ("turn_id", turn.runner.supports_hot_attach().then(|| json!(turn.run_id))),
            ("quota_run_id", options.poll_quota.then(|| json!(turn.run_id))),
            ("tail_strip_guard", (strip_guard.strikes > 0).then(|| json!(strip_guard))),
            ("env", options.cache_ttl_secs.map(cache_ttl)),
            ("context_handoff", handoff.map(|handoff| handoff.0.clone())),
            ("input_boundary_endpoint", options.input_boundary_endpoint.as_ref().map(|url| json!(url))),
            ("team_updates_endpoint", options.team_updates_endpoint.as_ref().map(|url| json!(url))),
            ("team_resume", options.team_resume.then_some(json!(true))),
            ("team_root", options.team_root.then_some(json!(true))),
            ("effort", effort.map(|effort| json!(effort))),
            ("max_thinking_tokens", thinking_tokens.map(|tokens| json!(tokens))),
            ("resume_session_at", options.resume_session_at.as_ref().map(|anchor| json!(anchor))),
            ("transcript_path", transcript.map(|path| json!(path))),
        ];
        for (name, value) in optional {
            if let Some(value) = value {
                params[name] = value;
            }
        }
        params
    }
}
