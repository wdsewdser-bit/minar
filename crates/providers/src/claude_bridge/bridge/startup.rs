//! The self-check at startup and the environment of the bridge process.

use std::sync::Arc;

use harness_types::ProviderError;
use serde_json::json;

use super::super::{
    check_bridge_dependencies, parse_selfcheck_from_init_result, resolve_node_bin, BridgeProcessClient,
};
use super::ClaudeBridge;
use crate::{BoxFuture, ClaudeChannel, ClaudeSelfCheckReport};

impl ClaudeBridge {
    pub fn check_dependencies(&self) -> Option<String> {
        if self.channel() == ClaudeChannel::InteractiveCli {
            None
        } else {
            check_bridge_dependencies(self.config.bridge_script.as_deref())
        }
    }

    pub fn cached_self_check(&self) -> Option<ClaudeSelfCheckReport> {
        self.startup_selfcheck.lock().expect("startup_selfcheck").clone()
    }

    pub(crate) fn record_selfcheck(&self, report: ClaudeSelfCheckReport) -> ClaudeSelfCheckReport {
        *self.capabilities.lock().expect("capabilities") = report.capabilities.clone();
        *self.startup_selfcheck.lock().expect("startup_selfcheck") = Some(report.clone());
        report
    }

    pub fn apply_self_check_report(&self, report: ClaudeSelfCheckReport) -> ClaudeSelfCheckReport {
        self.record_selfcheck(report)
    }

    pub(crate) fn build_spawn_env(&self, channel: ClaudeChannel) -> Vec<(String, String)> {
        let mut env = self.config.extra_env.clone();
        if let Some(dir) = self.config.claude_config_dir.as_deref().filter(|_| channel != ClaudeChannel::InteractiveCli)
        {
            env.push(("CLAUDE_CONFIG_DIR".to_owned(), dir.to_string_lossy().into_owned()));
        }
        env.retain(|(key, _)| {
            !key.eq_ignore_ascii_case("HARNESS_CLAUDE_CHANNEL")
                && (channel != ClaudeChannel::SdkHarness || !key.eq_ignore_ascii_case("CLAUDE_CODE_ENTRYPOINT"))
        });
        env.push(("HARNESS_CLAUDE_CHANNEL".to_owned(), channel.as_str().to_owned()));
        if channel == ClaudeChannel::SdkHarness {
            env.push(("CLAUDE_CODE_ENTRYPOINT".to_owned(), "harness".to_owned()));
        }
        env
    }

    /// Checks at startup whether SDK and CLI work and whether `resumeSessionAt` is supported, and says why if not.
    pub fn startup_self_check(&self) -> BoxFuture<ClaudeSelfCheckReport> {
        let channel_guard = self.channel.lock().expect("Claude channel");
        if let Some(cached) = self.cached_self_check() {
            return Box::pin(async move { cached });
        }
        let channel = *channel_guard;
        drop(channel_guard);
        let selected = Arc::clone(&self.channel);
        let config = self.config.clone();
        let runner = Arc::clone(&self.runner);
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir());
        let env_vars = self.build_spawn_env(channel);
        let selfcheck_arc = Arc::clone(&self.startup_selfcheck);
        let caps_arc = Arc::clone(&self.capabilities);
        let quota = Arc::clone(self.channel_quota(channel));
        let kills = self.kills.clone();

        Box::pin(async move {
            let node_bin = resolve_node_bin(config.node_bin.as_deref());
            let spawn_res = match config.bridge_script.as_deref() {
                Some(script) => runner.spawn(&node_bin, script, &cwd, &env_vars),
                None => Err(ProviderError::Protocol {
                    message: "claude-bridge script (bridge/claude/main.mjs) not found".to_owned(),
                }),
            };
            let report = match spawn_res {
                Err(e) => ClaudeSelfCheckReport::degraded(e.to_string()),
                Ok(sp) => {
                    let client = BridgeProcessClient::start(sp, quota.clone(), kills);
                    let mut init_params = json!({
                        "cwd": harness_process::path_for_node(&cwd).to_string_lossy(),
                        "enable_thinking_tail_strip": config.enable_thinking_tail_strip,
                    });
                    if let Some(ref exe) = config.cli_executable {
                        init_params["cli_executable"] = json!(harness_process::path_for_node(exe).to_string_lossy());
                    }
                    let rep = match client.call_rpc("initialize", init_params, config.init_timeout).await {
                        Ok(res) => parse_selfcheck_from_init_result(&res, config.enable_thinking_tail_strip),
                        Err(e) => ClaudeSelfCheckReport::degraded(format!("initialize self-check failed: {e}")),
                    };
                    let _ = client
                        .call_rpc("shutdown", json!({ "reason": "selfcheck_probe" }), config.shutdown_timeout)
                        .await;
                    client.kill().await;
                    rep
                }
            };
            if *selected.lock().expect("Claude channel") == channel {
                *caps_arc.lock().expect("capabilities") = report.capabilities.clone();
                *selfcheck_arc.lock().expect("startup_selfcheck") = Some(report.clone());
            }
            report
        })
    }
}
