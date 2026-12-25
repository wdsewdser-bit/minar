//! The self-check at startup and the environment of the bridge process.

use std::sync::Arc;

use harness_types::ProviderError;
use serde_json::json;

use super::super::{
    check_bridge_dependencies, parse_selfcheck_from_init_result, resolve_node_bin, BridgeProcessClient,
};
use super::turn::initialize_params;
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
        self.selected.lock().expect("channel state").self_check.clone()
    }

    /// Takes `report` for the self-check of the selected channel.
    pub fn apply_self_check_report(&self, report: ClaudeSelfCheckReport) -> ClaudeSelfCheckReport {
        let mut selected = self.selected.lock().expect("channel state");
        let channel = selected.channel;
        selected.publish(channel, &report);
        report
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
        let channel = {
            let selected = self.selected.lock().expect("channel state");
            if let Some(known) = selected.self_check.clone() {
                return Box::pin(async move { known });
            }
            selected.channel
        };
        let selected = Arc::clone(&self.selected);
        let config = self.config.clone();
        let runner = Arc::clone(&self.runner);
        let env = self.build_spawn_env(channel);
        let quota = Arc::clone(self.channel_quota(channel));
        let kills = self.kills.clone();

        Box::pin(async move {
            let cwd = std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir());
            let node = resolve_node_bin(config.node_bin.as_deref());
            let spawned = match config.bridge_script.as_deref() {
                Some(script) => runner.spawn(&node, script, &cwd, &env),
                None => Err(ProviderError::Protocol {
                    message: "claude-bridge script (bridge/claude/main.mjs) not found".to_owned(),
                }),
            };
            let report = match spawned {
                Err(error) => ClaudeSelfCheckReport::degraded(error.to_string()),
                Ok(spawned) => {
                    let client = BridgeProcessClient::start(spawned, quota, kills);
                    let checked =
                        client.call_rpc("initialize", initialize_params(&config, &cwd), config.init_timeout).await;
                    let _ = client
                        .call_rpc("shutdown", json!({ "reason": "selfcheck_probe" }), config.shutdown_timeout)
                        .await;
                    client.kill().await;
                    match checked {
                        Ok(result) => parse_selfcheck_from_init_result(&result, config.enable_thinking_tail_strip),
                        Err(error) => ClaudeSelfCheckReport::degraded(format!("initialize self-check failed: {error}")),
                    }
                }
            };
            selected.lock().expect("channel state").publish(channel, &report);
            report
        })
    }
}
