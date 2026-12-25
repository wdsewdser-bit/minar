//! A request that only keeps the cache of a conversation warm.

use std::path::PathBuf;
use std::time::Duration;

use harness_types::{BackendEvent, ModelEvent, ProviderError, TokenUsage};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::super::{encode_stdin_user_message, kill_off_worker, resolve_agy_bin, KillTree};
use super::AgyBridge;
use crate::{AgyMcpSessionEnv, AgyStreamParser, BoxFuture};

/// What the last turn of a session was started with, for a request that only keeps the cache warm.
#[derive(Clone)]
pub(super) struct AgyLaunch {
    pub(super) args: Vec<String>,
    pub(super) cwd: PathBuf,
    pub(super) env: Vec<(String, String)>,
    pub(super) version: String,
}

struct ProbeProcessGuard {
    pid: u32,
    kill: KillTree,
    armed: bool,
}

impl Drop for ProbeProcessGuard {
    fn drop(&mut self) {
        if self.armed {
            // Dropped together with the request future, on an async worker that must not wait.
            let (kill, pid) = (KillTree::clone(&self.kill), self.pid);
            std::thread::spawn(move || kill(pid));
        }
    }
}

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
        let conv = self.session_conversation_id(&session_id);
        let config = self.config.clone();
        let runner = self.runner.clone();
        let launch = self.keepalive_launches.lock().expect("keepalive launches").get(&session_id).cloned();
        Box::pin(async move {
            let mut launch = launch
                .ok_or_else(|| ProviderError::Protocol { message: "AGY exact launch baseline missing".into() })?;
            let root = config
                .brain_dir
                .as_ref()
                .and_then(|r| r.parent())
                .ok_or_else(|| ProviderError::Protocol { message: "AGY storage unavailable".into() })?
                .join("conversations");
            let conv =
                conv.ok_or_else(|| ProviderError::Protocol { message: "AGY no conversation baseline".into() })?;
            let fork_root = root.clone();
            let fork_conv = conv.clone();
            let fork = tokio::task::spawn_blocking(move || crate::agy_fork::Fork::create(&fork_root, &fork_conv))
                .await
                .map_err(|e| ProviderError::Protocol { message: format!("AGY fork task failed: {e}") })??;
            if let Some(i) = launch.args.iter().position(|a| a == "--conversation") {
                launch.args[i + 1] = fork.id.clone();
            } else {
                launch.args.extend(["--conversation".into(), fork.id.clone()]);
            }
            // The original agent file, settings, MCP environment and model are untouched.
            let bin = resolve_agy_bin(config.agy_bin.as_deref());
            let args = launch.args;
            let cwd = launch.cwd;
            let env = launch.env;
            let input = encode_stdin_user_message("[缓存保活] 只回复 OK");
            let (tx, rx) = tokio::sync::oneshot::channel();
            tokio::task::spawn_blocking(move || {
                let r = runner.spawn_turn(&bin, &args, &cwd, &input, &env);
                if let Err(Ok(p)) = tx.send(r) {
                    (p.kill_fn)(p.pid);
                }
            });
            let mut process = tokio::time::timeout(Duration::from_secs(10), rx)
                .await
                .map_err(|_| ProviderError::Protocol { message: "AGY fork spawn deadline".into() })?
                .map_err(|e| ProviderError::Protocol { message: e.to_string() })??;
            let mut guard = ProbeProcessGuard { pid: process.pid, kill: process.kill_fn.into(), armed: true };
            let mut parser = AgyStreamParser::new(model, launch.version, config.brain_dir.clone());
            parser.conversation_id = Some(fork.id.clone());
            let deadline = tokio::time::sleep(Duration::from_secs(55));
            tokio::pin!(deadline);
            let mut usage = None;
            let mut error = None;
            let mut cache_metric_reported = false;
            loop {
                tokio::select! {line=process.stdout_lines.recv()=>match line{Some(line)=>{if let Ok(raw)=serde_json::from_str::<Value>(&line){cache_metric_reported|=raw.pointer("/result/usage/cache_read_tokens").and_then(Value::as_u64).is_some();}for e in parser.feed_line(&line){match e{Ok(BackendEvent::Model(ModelEvent::Usage{usage:u}))=>usage=Some(u),Err(e)=>error=Some(e),_=>{}}}},None=>break},_=&mut deadline=>{error=Some(ProviderError::Protocol{message:"AGY fork deadline exceeded".into()});kill_off_worker(&guard.kill,guard.pid).await;break;},_=cancel.cancelled()=>{error=Some(ProviderError::Cancelled);kill_off_worker(&guard.kill,guard.pid).await;break;}}
            }
            let exit = tokio::task::spawn_blocking(move || {
                let code = process.wait_handle.join().ok().flatten();
                let stderr = process.stderr_handle.join().unwrap_or_default();
                (code, stderr)
            })
            .await
            .map_err(|e| ProviderError::Protocol { message: e.to_string() })?;
            guard.armed = false;
            for e in parser.finish_on_exit(exit.0, error.is_some(), &exit.1) {
                if let Err(e) = e {
                    error = Some(e);
                }
            }
            tokio::task::spawn_blocking(move || {
                fork.verify()?;
                fork.cleanup()
            })
            .await
            .map_err(|e| ProviderError::Protocol { message: format!("AGY fork verify/cleanup task failed: {e}") })??;
            if let Some(e) = error {
                return Err(ProviderError::Protocol {
                    message: format!("{e}; source_hash_unchanged=true; fork_removed=true"),
                });
            }
            let hit = usage.as_ref().and_then(|u| {
                if u.cache_read_tokens > 0 || cache_metric_reported {
                    Some(u.cache_read_tokens > 0)
                } else {
                    None
                }
            });
            Ok((usage, hit))
        })
    }
}
