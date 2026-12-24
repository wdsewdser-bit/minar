use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use harness_types::{ProviderError, QuotaBucketId, TokenUsage};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::bridge::ClaudeBridge;
use super::{
    parse_claude_usage, resolve_claude_transcript_path, resolve_node_bin, BridgeProcessClient, ClaudeCacheBaseline,
    PreparedClaudeBatch, CACHE_PREFIX_CHANGED,
};
use crate::{BoxFuture, ClaudeChannel};

impl ClaudeBridge {
    /// Validate membership of an already sealed anchor in the current native transcript.
    /// The caller is responsible for obtaining the anchor from this session's sealed checkpoints.
    pub fn validate_transcript_rewind(&self, native: &str, cwd: &Path, anchor: &str) -> Result<(), ProviderError> {
        let unsafe_anchor =
            |reason: &str| ProviderError::Protocol { message: format!("UNSAFE_REWIND_ANCHOR: {reason}") };
        let path = resolve_claude_transcript_path(native, cwd, self.rewind_config_dir())
            .ok_or_else(|| unsafe_anchor("no transcript path for the current Claude session"))?;
        let file = std::fs::File::open(path)
            .map_err(|err| unsafe_anchor(&format!("cannot open the current Claude transcript: {err}")))?;
        for line in BufReader::new(file).lines() {
            let line =
                line.map_err(|err| unsafe_anchor(&format!("cannot read the current Claude transcript: {err}")))?;
            let Ok(row) = serde_json::from_str::<Value>(&line) else { continue };
            if row["uuid"].as_str() != Some(anchor)
                || anchor.is_empty()
                || row["type"] != "assistant"
                || row["isSidechain"] == true
                || (!row["sessionId"].is_null() && row["sessionId"] != native)
            {
                continue;
            }
            if row["message"]["content"].as_array().is_some_and(|content| {
                content.iter().any(|block| {
                    block["type"].as_str().is_some_and(|kind| !matches!(kind, "thinking" | "redacted_thinking"))
                }) && !content.iter().any(|block| block["type"] == "tool_use")
            }) {
                return Ok(());
            }
        }
        Err(unsafe_anchor("checkpoint UUID is not in the current Claude transcript"))
    }

    pub(super) fn rewind_config_dir(&self) -> Option<&Path> {
        self.config.effective_claude_config_dir()
    }

    /// The last completed SDK prefix, without prompts or credentials.
    pub fn cache_baseline(&self, session_id: &str) -> Option<ClaudeCacheBaseline> {
        let entry = self.sessions.lock().expect("sessions").get(session_id).cloned()?;
        let baseline = entry.cache_baseline.lock().expect("cache baseline").clone();
        baseline
    }

    pub fn restored_cache_keepalive(
        &self,
        session: &str,
        cwd: PathBuf,
        baseline: ClaudeCacheBaseline,
        remaining: Duration,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<(TokenUsage, Option<f64>, Option<u64>), ProviderError>> {
        let selected = Arc::clone(&self.channel);
        let cfg = self.config.clone();
        let runner = Arc::clone(&self.runner);
        let env = self.build_spawn_env(baseline.channel);
        let entry = self.ensure_session_entry(session, "", "", &[]);
        let active = Arc::clone(&self.active_turns);
        let session = session.to_owned();
        let kills = self.kills.clone();
        let expiry = tokio::time::Instant::now() + remaining;
        Box::pin(async move {
            let mismatch = || ProviderError::CapabilityUnsupported { capability: CACHE_PREFIX_CHANGED.into() };
            let gate = entry.state.lock().await.start_gate.clone();
            let _gate = gate.lock().await;
            {
                let state = entry.state.lock().await;
                if active
                    .lock()
                    .expect("active turns")
                    .get(&session)
                    .is_some_and(|turn| !turn.finished.load(Ordering::Acquire))
                    || state.claude_session_id.as_ref().is_some_and(|id| id != &baseline.native_id)
                {
                    return Err(mismatch());
                }
            }
            if baseline.channel == ClaudeChannel::InteractiveCli
                || *selected.lock().expect("Claude channel") != baseline.channel
            {
                return Err(mismatch());
            }
            let transcript =
                resolve_claude_transcript_path(&baseline.native_id, &cwd, cfg.effective_claude_config_dir())
                    .filter(|p| p.is_file())
                    .ok_or_else(mismatch)?;
            let script = cfg.bridge_script.as_deref().ok_or_else(mismatch)?;
            let client = BridgeProcessClient::start(
                runner.spawn(&resolve_node_bin(cfg.node_bin.as_deref()), script, &cwd, &env)?,
                Arc::default(),
                kills,
            );
            let work = async {
                let mut init = json!({"cwd":harness_process::path_for_node(&cwd),"model":baseline.recipe.model,"session_id":baseline.native_id});
                if let Some(exe) = &cfg.cli_executable {
                    init["cli_executable"] = json!(harness_process::path_for_node(exe));
                }
                client.call_rpc("initialize", init, cfg.init_timeout).await?;
                let mcp_script = cfg.mcp_server_script.as_deref().map(harness_process::path_for_node);
                client.call_rpc("restore_cache_baseline", json!({"recipe":baseline.recipe,"transcript_path":harness_process::path_for_node(&transcript),"mcp_script":mcp_script}), cfg.rpc_timeout).await?;
                if tokio::time::Instant::now() >= expiry {
                    return Err(ProviderError::CapabilityUnsupported { capability: "cache_ttl_expired".into() });
                }
                let value =
                    client.call_rpc("cache_keepalive", json!({"timeout_ms":60000}), Duration::from_secs(70)).await?;
                Ok((
                    parse_claude_usage(&value["usage"], &QuotaBucketId::new("claude:weekly")),
                    value["cost_usd"].as_f64(),
                    value["max_output_tokens"].as_u64(),
                ))
            };
            let result =
                tokio::select! { biased; _ = cancel.cancelled() => Err(ProviderError::Cancelled), res = work => res };
            client.kill().await;
            result
        })
    }

    /// Ephemeral SDK fork. Shares the real-turn start gate; never changes native refs or emits model messages.
    pub fn cache_keepalive(
        &self,
        session_id: &str,
    ) -> BoxFuture<Result<(TokenUsage, Option<f64>, Option<u64>), ProviderError>> {
        let entry = self.sessions.lock().expect("sessions").get(session_id).cloned();
        let selected = Arc::clone(&self.channel);
        Box::pin(async move {
            let entry = entry
                .ok_or_else(|| ProviderError::Protocol { message: "keepalive has no live SDK baseline".into() })?;
            let gate = entry.state.lock().await.start_gate.clone();
            let _lock = gate.lock().await;
            let client = {
                let state = entry.state.lock().await;
                let channel = *selected.lock().expect("Claude channel");
                if channel == ClaudeChannel::InteractiveCli {
                    return Err(ProviderError::CapabilityUnsupported {
                        capability: "Interactive Claude CLI has no verified ephemeral fork; keepalive unavailable"
                            .into(),
                    });
                }
                if state.process_channel != channel {
                    return Err(ProviderError::CapabilityUnsupported {
                        capability: "keepalive requires a completed turn on the selected Claude channel".into(),
                    });
                }
                state
                    .process
                    .clone()
                    .ok_or_else(|| ProviderError::Protocol { message: "keepalive bridge closed".into() })?
            };
            let value =
                client.call_rpc("cache_keepalive", json!({"timeout_ms":60000}), Duration::from_secs(70)).await?;
            Ok((
                parse_claude_usage(&value["usage"], &QuotaBucketId::new("claude:weekly")),
                value["cost_usd"].as_f64(),
                value["max_output_tokens"].as_u64(),
            ))
        })
    }

    pub async fn hot_control(
        &self,
        session_id: &str,
        run_id: &str,
        op: &str,
        id: u64,
        line: Option<&str>,
    ) -> Result<Value, ProviderError> {
        // A cancelling turn cannot be armed, but its interrupt ACK may itself
        // be behind the keeper's stdout fence. Release that exact transport
        // even during cancellation; never target a replacement turn.
        let client = if op == "hot_release" {
            let turns = self.active_turns.lock().expect("active_turns");
            let Some(turn) = turns.get(session_id).filter(|t| t.run_id == run_id) else {
                return Ok(json!({"released":false}));
            };
            turn.process
                .clone()
                .ok_or_else(|| ProviderError::Protocol { message: "Claude release has no transport".into() })?
        } else {
            self.hot_turn(session_id, run_id)?.0
        };
        let mut params = json!({"deploy_id":id,"turn_id":run_id});
        if let Some(line) = line {
            params["line"] = json!(line);
        }
        client.call_rpc(op, params, self.config.rpc_timeout).await
    }

    /// Park a turn inside a tool batch that cannot go on: `held` are its calls (by the tool_use id of the
    /// SDK) that wait for the verdict, and the caller knows that no other call runs.
    ///
    /// The SDK runs the tools of a batch one after the other but lists all of them as open. The later
    /// ones have not been sent yet, so they are parked along with the one they wait for.
    pub async fn hot_park_held(
        &self,
        sid: &str,
        run: &str,
        deploy: u64,
        held: &[String],
    ) -> Result<bool, ProviderError> {
        let (client, _) = self.hot_turn(sid, run)?;
        let status = client.call_rpc("status", json!({}), self.config.rpc_timeout).await?;
        let Some(open) = tools_waiting_for(&status, held) else { return Ok(false) };
        let reply = client
            .call_rpc("hot_park_wait", json!({"deploy_id":deploy,"tool_use_ids":open}), self.config.rpc_timeout)
            .await?;
        Ok(reply["parked"] == true)
    }
    /// Park a turn that is still inside one model stream. Err says why it was not cut (open tools,
    /// nested work, host calls, or an older bridge without the op); the caller keeps waiting.
    pub async fn hot_park_stream(&self, sid: &str, run: &str, deploy: u64) -> Result<(), String> {
        let (client, _) = self.hot_turn(sid, run).map_err(|e| e.to_string())?;
        let reply = client
            .call_rpc("hot_park_stream", json!({"deploy_id":deploy}), self.config.rpc_timeout)
            .await
            .map_err(|e| e.to_string())?;
        if reply["parked"] == true {
            return Ok(());
        }
        Err(reply["reason"].as_str().unwrap_or("bridge refused").to_owned())
    }
    fn hot_turn(
        &self,
        sid: &str,
        run: &str,
    ) -> Result<(Arc<BridgeProcessClient>, Arc<tokio::sync::watch::Sender<Option<u64>>>), ProviderError> {
        self.active_turns
            .lock()
            .unwrap()
            .get(sid)
            .filter(|t| t.run_id == run && !t.cancel_started.load(Ordering::Acquire))
            .and_then(|t| Some((t.process.clone()?, t.parked.clone())))
            .ok_or_else(|| ProviderError::Protocol { message: "Claude turn no longer active".into() })
    }

    pub fn hot_active_turns(&self) -> Vec<(String, String)> {
        self.active_turns.lock().unwrap().iter().map(|(sid, t)| (sid.clone(), t.run_id.clone())).collect()
    }

    pub fn hot_is_parked(&self, sid: &str, run: &str, id: u64) -> bool {
        self.hot_turn(sid, run).is_ok_and(|(_, parked)| *parked.borrow() == Some(id))
    }

    /// Only after a durable, accepted fence; shutdown/drops may not terminate this SDK iterator.
    pub fn supports_hot_attach(&self) -> bool {
        self.runner.supports_hot_attach()
    }

    /// Open the retained keeper session before READY. No initialize, command or stream
    /// parser is started, and the keeper still holds all bytes after the fence.
    pub fn prepare_running_batch(&self, sid: &str) -> Result<PreparedClaudeBatch, ProviderError> {
        let transport = self.runner.attach_session(sid)?;
        Ok(PreparedClaudeBatch { transport, tool_cancel: CancellationToken::new() })
    }

    pub fn hot_preserve(&self, sid: &str, run: &str) -> Result<(), ProviderError> {
        let (p, _) = self.hot_turn(sid, run)?;
        p.detached.store(true, Ordering::Release);
        Ok(())
    }
}

/// All open tools of a turn, if one of `held` keeps their batch open. `None` while a tool of the SDK
/// itself is open, because nobody holds that one.
fn tools_waiting_for(status: &Value, held: &[String]) -> Option<Vec<String>> {
    let open = status["pending"]["open_tools"].as_array()?;
    let is_held = |tool: &Value| held.iter().any(|id| tool["id"] == **id);
    let is_ours = |tool: &Value| tool["name"].as_str().is_some_and(|name| name.starts_with("mcp__"));
    (open.iter().any(is_held) && open.iter().all(|tool| is_held(tool) || is_ours(tool)))
        .then(|| open.iter().filter_map(|tool| tool["id"].as_str().map(str::to_owned)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_held_call_parks_the_rest_of_its_batch_unless_the_sdk_runs_a_tool_itself() {
        let status = |tools: &[(&str, &str)]| {
            let open: Vec<_> = tools.iter().map(|(id, name)| json!({"id":id, "name":name, "openedAt":1})).collect();
            json!({"state":"gated", "pending":{"requests":[], "open_tools":open}})
        };
        let held = ["b1".to_owned()];
        let (first, second) = (("b1", "mcp__harness__bash"), ("b2", "mcp__harness__bash"));
        assert_eq!(tools_waiting_for(&status(&[first, second]), &held).unwrap(), ["b1", "b2"]);
        assert_eq!(tools_waiting_for(&status(&[second]), &held), None, "a late receipt of an older batch");
        assert_eq!(tools_waiting_for(&status(&[first, ("w", "WebSearch")]), &held), None);
        assert_eq!(tools_waiting_for(&status(&[]), &held), None);
        assert_eq!(tools_waiting_for(&json!({}), &held), None);
    }
}
