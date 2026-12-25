//! A request that only keeps the cache of a conversation warm.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use harness_types::{BackendEvent, ModelEvent, ProviderError, TokenUsage};
use serde_json::Value;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::super::process::{AgyProcess, Output};
use super::super::{encode_stdin_user_message, resolve_agy_bin};
use super::turn::REAP_LIMIT;
use super::AgyBridge;
use crate::agy_fork::Fork;
use crate::{AgyBridgeConfig, AgyCommandRunner, AgyMcpSessionEnv, AgyStreamParser, BoxFuture};

/// What the last turn of a session was started with, for a request that only keeps the cache warm.
#[derive(Clone)]
pub(super) struct AgyLaunch {
    pub(super) args: Vec<String>,
    pub(super) cwd: PathBuf,
    pub(super) env: Vec<(String, String)>,
    pub(super) version: String,
}

/// How long the program may take to start, and then to answer.
const START_LIMIT: Duration = Duration::from_secs(10);
const ANSWER_LIMIT: Duration = Duration::from_secs(55);

impl AgyBridge {
    /// Replay an isolated local SQLite fork with the SAME agent/model/system/MCP options.
    /// The caller serializes this with real turns. Only the disposable bridge sees the fork ID.
    pub fn cache_keepalive(
        &self,
        session_id: String,
        model: String,
        _cwd: String,
        _system: Vec<String>,
        _mcp: Option<AgyMcpSessionEnv>,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<(Option<TokenUsage>, Option<bool>), ProviderError>> {
        let (config, runner) = (self.config.clone(), Arc::clone(&self.runner));
        let conversation = self.session_conversation_id(&session_id);
        let launch = self.keepalive_launches.lock().expect("keepalive launches").get(&session_id).cloned();
        Box::pin(async move {
            let launch = launch.ok_or_else(|| failed("AGY exact launch baseline missing"))?;
            let storage = config.brain_dir.as_ref().and_then(|brain| brain.parent());
            let conversations = storage.ok_or_else(|| failed("AGY storage unavailable"))?.join("conversations");
            let conversation = conversation.ok_or_else(|| failed("AGY no conversation baseline"))?;
            let fork = tokio::task::spawn_blocking(move || Fork::create(&conversations, &conversation))
                .await
                .map_err(|e| failed(format!("AGY fork task failed: {e}")))??;
            let answer = ask_fork(runner, &config, launch, &fork.id, model, cancel).await;
            tokio::task::spawn_blocking(move || {
                fork.verify()?;
                fork.cleanup()
            })
            .await
            .map_err(|e| failed(format!("AGY fork verify/cleanup task failed: {e}")))??;
            answer.map_err(|e| failed(format!("{e}; source_hash_unchanged=true; fork_removed=true")))
        })
    }
}

/// Sends one small request to the copy. Everything else is as in the last turn, or its cache would not be hit.
/// Returns the usage, and whether the cache was hit if AGY says so.
async fn ask_fork(
    runner: Arc<dyn AgyCommandRunner>,
    config: &AgyBridgeConfig,
    launch: AgyLaunch,
    fork_id: &str,
    model: String,
    cancel: CancellationToken,
) -> Result<(Option<TokenUsage>, Option<bool>), ProviderError> {
    let AgyLaunch { mut args, cwd, env, version } = launch;
    match args.iter().position(|arg| arg == "--conversation") {
        Some(at) => args[at + 1] = fork_id.to_owned(),
        None => args.extend(["--conversation".to_owned(), fork_id.to_owned()]),
    }
    let bin = resolve_agy_bin(config.agy_bin.as_deref());
    let input = encode_stdin_user_message("[缓存保活] 只回复 OK");
    let mut process = timeout(START_LIMIT, AgyProcess::start(runner, bin, args, cwd, input, env))
        .await
        .map_err(|_| failed("AGY fork spawn deadline"))?
        .map_err(|e| failed(e.to_string()))??;
    let mut parser = AgyStreamParser::new(model, version, config.brain_dir.clone());
    parser.conversation_id = Some(fork_id.to_owned());
    let (mut usage, mut error, mut reports_cache) = (None, None, false);
    let mut note = |event: Result<BackendEvent, ProviderError>| match event {
        Ok(BackendEvent::Model(ModelEvent::Usage { usage: total })) => usage = Some(total),
        Ok(_) => {}
        Err(e) => error = Some(e),
    };
    let answer = async {
        loop {
            match process.next().await {
                Output::Line(line) => {
                    let frame = serde_json::from_str::<Value>(&line).unwrap_or_default();
                    reports_cache |= frame.pointer("/result/usage/cache_read_tokens").is_some_and(Value::is_u64);
                    parser.feed_line(&line).into_iter().for_each(&mut note);
                }
                Output::Exit((code, stderr)) => {
                    return parser.finish_on_exit(code, false, &stderr).into_iter().for_each(&mut note);
                }
            }
        }
    };
    let gave_up = tokio::select! {
        _ = answer => None,
        _ = tokio::time::sleep(ANSWER_LIMIT) => Some(failed("AGY fork deadline exceeded")),
        _ = cancel.cancelled() => Some(ProviderError::Cancelled),
    };
    if gave_up.is_some() {
        // It must be gone before the copy is removed.
        process.kill().await;
        let _ = timeout(REAP_LIMIT, process.exited()).await;
    }
    match gave_up.or(error) {
        Some(error) => Err(error),
        None => {
            let hit = usage.as_ref().map(|usage| usage.cache_read_tokens > 0).filter(|hit| *hit || reports_cache);
            Ok((usage, hit))
        }
    }
}

fn failed(message: impl Into<String>) -> ProviderError {
    ProviderError::Protocol { message: message.into() }
}
