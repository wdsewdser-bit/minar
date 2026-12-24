use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_types::{
    BackendAck, BackendCommand, BackendEvent, ModelEvent, NativeItem, OpenSession, OpenedBackend, ProviderError,
    RequestCapabilities, ThinkingLevel,
};
use serde_json::{json, Value};
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;

use crate::{BackendControl, BackendStream, BoxFuture, SessionBackendFactory};

use super::config::*;
use super::process::*;
use super::protocol::*;
use super::session::*;
/// Claude 官方订阅桥接 Rust 控制器 / Official Claude subscription bridge controller.
pub struct ClaudeBridge {
    pub(super) config: ClaudeBridgeConfig,
    pub(super) channel: Arc<Mutex<ClaudeChannel>>,
    pub(super) runner: Arc<dyn ClaudeBridgeRunner>,
    pub(super) startup_selfcheck: Arc<Mutex<Option<ClaudeSelfCheckReport>>>,
    pub(super) quota: Arc<Mutex<QuotaCache>>,
    pub(super) interactive_quota: Arc<Mutex<QuotaCache>>,
    pub(super) usage_refreshing: Arc<AtomicBool>,
    pub(super) capabilities: Arc<Mutex<RequestCapabilities>>,
    pub(super) sessions: Arc<Mutex<HashMap<String, Arc<ClaudeSessionEntry>>>>,
    pub(super) active_turns: Arc<Mutex<HashMap<String, ActiveClaudeTurnControl>>>,
    pub(super) kills: RunningKills,
    pub(super) closing: Mutex<tokio::task::JoinSet<()>>,
    /// Per-session close tasks still stopping a keeper-owned bridge. The keeper
    /// names it session:<id>, so a fresh spawn must wait for the old one to go.
    pub(super) closing_by_session: Arc<Mutex<HashMap<String, Vec<tokio::sync::watch::Receiver<()>>>>>,
}

impl ClaudeBridge {
    pub fn new(config: ClaudeBridgeConfig) -> Self {
        Self::with_runner(config, Arc::new(SystemClaudeBridgeRunner))
    }

    pub fn with_runner(config: ClaudeBridgeConfig, runner: Arc<dyn ClaudeBridgeRunner>) -> Self {
        let mut caps = RequestCapabilities::claude_subscription();
        if !config.enable_thinking_tail_strip {
            caps.can_tail_strip_thinking = false;
            caps.thinking_counts_in_later_input = true;
        }
        Self {
            config,
            channel: Default::default(),
            runner,
            startup_selfcheck: Arc::new(Mutex::new(None)),
            quota: Arc::default(),
            interactive_quota: Arc::default(),
            usage_refreshing: Arc::new(AtomicBool::new(false)),
            capabilities: Arc::new(Mutex::new(caps)),
            sessions: Arc::new(Mutex::new(HashMap::new())),
            active_turns: Arc::new(Mutex::new(HashMap::new())),
            kills: RunningKills::default(),
            closing: Mutex::new(tokio::task::JoinSet::new()),
            closing_by_session: Arc::default(),
        }
    }

    pub(super) fn channel_quota(&self, channel: ClaudeChannel) -> &Arc<Mutex<QuotaCache>> {
        if channel == ClaudeChannel::InteractiveCli {
            &self.interactive_quota
        } else {
            &self.quota
        }
    }
    pub fn cached_usage(&self) -> Value {
        self.channel_quota(self.channel()).lock().expect("quota").reading.clone()
    }
    /// Wait (bounded) until this run no longer owns the session's bridge turn.
    /// A cancelled run finishes in the runtime at once, while its interrupt and final
    /// result frame are still in flight; a run without a live bridge turn returns immediately.
    pub async fn turn_settled(&self, session_id: &str, run_id: &str) {
        let settled = self
            .active_turns
            .lock()
            .expect("active_turns")
            .get(session_id)
            .filter(|turn| turn.run_id == run_id)
            .map(|turn| turn.settled.clone());
        if let Some(mut settled) = settled {
            // The turn task owns the sender, so its exit (even by panic) closes the channel.
            let _ = tokio::time::timeout(self.config.shutdown_timeout + Duration::from_secs(2), async {
                while settled.changed().await.is_ok() {}
            })
            .await;
        }
    }

    /// A single uncached account sample, using only an existing session's bridge.
    /// This off-path sampler never holds session state while querying the bridge.
    pub async fn sample_turn_quota(&self, session_id: &str, run_id: &str) -> Option<Value> {
        let entry = self.sessions.lock().expect("sessions").get(session_id)?.clone();
        let channel = self.channel();
        let process = {
            let state = tokio::time::timeout(Duration::from_millis(100), entry.state.lock()).await.ok()?;
            if state.process_channel != channel {
                return None;
            }
            state.process.clone()?
        };
        let value =
            process.call_rpc("usage", json!({"fresh": true, "run_id": run_id}), Duration::from_secs(2)).await.ok()?;
        apply_turn_sample(self.channel_quota(channel), &value);
        Some(value)
    }

    pub async fn refresh_usage(&self) {
        let entries: Vec<_> = self.sessions.lock().expect("sessions").values().cloned().collect();
        let channel = self.channel();
        let quota = self.channel_quota(channel);
        let process = entries.into_iter().find_map(|entry| {
            entry
                .state
                .try_lock()
                .ok()
                .filter(|g| g.process_channel == channel)
                .and_then(|g| g.process.clone())
                .filter(|p| !p.is_closed())
        });
        if let Some(p) = process {
            match p.call_rpc("usage", json!({}), Duration::from_secs(2)).await {
                Ok(value) => update_quota_cache(quota, &value),
                Err(_) => quota.lock().expect("quota").reading["stale"] = json!(true),
            }
        } else {
            quota.lock().expect("quota").reading["stale"] = json!(true);
        }
    }
    /// 后台刷新额度缓存，同一时刻只跑一个；调用方立即读 `cached_usage`，不等桥接回包。
    /// Single-flight background refresh of the quota cache. Callers read `cached_usage`
    /// right away instead of waiting up to the bridge RPC timeout on the request path.
    pub fn request_usage_refresh(self: &Arc<Self>) {
        struct Clear(Arc<AtomicBool>);
        impl Drop for Clear {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        if self.usage_refreshing.swap(true, Ordering::AcqRel) {
            return;
        }
        let clear = Clear(Arc::clone(&self.usage_refreshing));
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let _clear = clear;
            this.refresh_usage().await;
        });
    }
    pub fn config(&self) -> &ClaudeBridgeConfig {
        &self.config
    }

    pub fn check_dependencies(&self) -> Option<String> {
        if self.channel() == ClaudeChannel::InteractiveCli {
            None
        } else {
            check_bridge_dependencies(self.config.bridge_script.as_deref())
        }
    }

    pub fn capabilities(&self) -> RequestCapabilities {
        self.capabilities.lock().expect("capabilities").clone()
    }

    /// Effective request capabilities for one session, overlaid on the startup self-check.
    pub fn session_capabilities(&self, session_id: &str) -> RequestCapabilities {
        let caps = self.capabilities();
        let sessions = self.sessions.lock().expect("sessions");
        match sessions.get(session_id) {
            Some(entry) => entry.apply_capabilities(caps),
            None => caps,
        }
    }

    pub fn cached_self_check(&self) -> Option<ClaudeSelfCheckReport> {
        self.startup_selfcheck.lock().expect("startup_selfcheck").clone()
    }

    pub(super) fn record_selfcheck(&self, report: ClaudeSelfCheckReport) -> ClaudeSelfCheckReport {
        *self.capabilities.lock().expect("capabilities") = report.capabilities.clone();
        *self.startup_selfcheck.lock().expect("startup_selfcheck") = Some(report.clone());
        report
    }

    pub fn apply_self_check_report(&self, report: ClaudeSelfCheckReport) -> ClaudeSelfCheckReport {
        self.record_selfcheck(report)
    }

    pub fn channel(&self) -> ClaudeChannel {
        *self.channel.lock().expect("Claude channel")
    }

    pub fn set_channel(&self, next: ClaudeChannel) {
        let mut channel = self.channel.lock().expect("Claude channel");
        if *channel != next {
            *channel = next;
            *self.startup_selfcheck.lock().expect("startup_selfcheck") = None;
            let mut caps = RequestCapabilities::claude_subscription();
            if next == ClaudeChannel::InteractiveCli {
                caps.supports_vision = false;
            }
            caps.rewind_available = false;
            caps.can_tail_strip_thinking = false;
            *self.capabilities.lock().expect("capabilities") = caps;
        }
    }

    pub(super) fn build_spawn_env(&self, channel: ClaudeChannel) -> Vec<(String, String)> {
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

    /// 启动时自检：探测 SDK 与 CLI 可用性及 `resumeSessionAt` 支持度；失败时明确记录退化原因，绝不静默。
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

    pub fn claude_session_id(&self, session_id: &str) -> Option<String> {
        let entry = {
            let map = self.sessions.lock().expect("sessions");
            map.get(session_id).cloned()?
        };
        entry.state.try_lock().ok().and_then(|g| g.claude_session_id.clone())
    }

    pub fn session_safe_rewind_anchor(&self, session_id: &str) -> Option<String> {
        let entry = {
            let map = self.sessions.lock().expect("sessions");
            map.get(session_id).cloned()?
        };
        entry
            .state
            .try_lock()
            .ok()
            .filter(|g| g.process.as_ref().is_some_and(|p| !p.is_closed()))
            .and_then(|g| g.last_safe_rewind_anchor.clone())
    }

    pub fn session_observed_anchors(&self, session_id: &str) -> Vec<String> {
        let entry = {
            let map = self.sessions.lock().expect("sessions");
            map.get(session_id).cloned()
        };
        let Some(entry) = entry else {
            return Vec::new();
        };
        entry
            .state
            .try_lock()
            .ok()
            .filter(|g| g.process.as_ref().is_some_and(|p| !p.is_closed()))
            .map(|g| g.safe_rewind_anchors.clone())
            .unwrap_or_default()
    }

    pub fn has_active_turn(&self, session_id: &str) -> bool {
        self.active_turns
            .lock()
            .expect("active_turns")
            .get(session_id)
            .is_some_and(|c| !c.finished.load(Ordering::Acquire))
    }

    pub fn is_turn_cancelling(&self, session_id: &str) -> bool {
        self.active_turns
            .lock()
            .expect("active_turns")
            .get(session_id)
            .is_some_and(|c| c.cancel_started.load(Ordering::Acquire))
    }

    pub fn signal_session_cancel(&self, session_id: &str) -> bool {
        let ctrl = self.active_turns.lock().expect("active_turns").get(session_id).cloned();
        if let Some(c) = ctrl {
            let _ = c.cancel_tx.send(());
            true
        } else {
            false
        }
    }

    /// 运行中向活跃会话发送 Steer 插话 / Send mid-turn steer message to active Claude session.
    pub fn signal_session_steer(
        &self,
        session_id: &str,
        text: impl Into<String>,
    ) -> BoxFuture<Result<bool, ProviderError>> {
        let text = text.into();
        let proc_client = {
            let turns = self.active_turns.lock().expect("active_turns");
            turns.get(session_id).filter(|c| !c.finished.load(Ordering::Acquire)).and_then(|c| c.process.clone())
        };
        let rpc_timeout = self.config.rpc_timeout;
        Box::pin(async move {
            let Some(client) = proc_client else {
                return Ok(false);
            };
            let res = client.call_rpc("steer", json!({ "content": text }), rpc_timeout).await?;
            Ok(res.get("queued").or_else(|| res.get("steered")).and_then(Value::as_bool).unwrap_or(false))
        })
    }

    pub(super) fn ensure_session_entry(
        &self,
        session_id: &str,
        model_id: &str,
        workspace_root: &str,
        system_layers: &[String],
    ) -> Arc<ClaudeSessionEntry> {
        let mut map = self.sessions.lock().expect("sessions");
        let entry = map
            .entry(session_id.to_owned())
            .or_insert_with(|| {
                Arc::new(ClaudeSessionEntry {
                    state: tokio::sync::Mutex::new(ClaudeSessionState {
                        model_id: model_id.to_owned(),
                        thinking: ThinkingLevel::Medium,
                        workspace_root: workspace_root.to_owned(),
                        system_layers: system_layers.to_vec(),
                        claude_session_id: None,
                        safe_rewind_anchors: Vec::new(),
                        last_safe_rewind_anchor: None,
                        last_assistant_uuid: None,
                        pending_rewind: None,
                        start_gate: Arc::new(tokio::sync::Mutex::new(())),
                        pending_warnings: Vec::new(),
                        emitted_startup_warnings: false,
                        process: None,
                        process_channel: ClaudeChannel::default(),
                        adopted_bridge: None,
                        process_selfcheck: None,
                        mcp_config_file: None,
                    }),
                    tail_strip_guard: Mutex::new(TailStripGuard::default()),
                    cache_baseline: Mutex::new(None),
                })
            })
            .clone();
        if let Ok(mut g) = entry.state.try_lock() {
            let gate = g.start_gate.clone();
            let Ok(_idle) = gate.try_lock() else {
                return entry.clone();
            };
            if !model_id.is_empty() {
                g.model_id = model_id.to_owned();
            }
            if !workspace_root.is_empty() {
                g.workspace_root = workspace_root.to_owned();
            }
            if !system_layers.is_empty() {
                g.system_layers = system_layers.to_vec();
            }
        }
        entry
    }

    /// 当前活跃回合的 run_id（无活跃回合时返回 None）/ Run id of the active turn, if any.
    pub fn active_turn_run_id(&self, session_id: &str) -> Option<String> {
        self.active_turns
            .lock()
            .expect("active_turns")
            .get(session_id)
            .filter(|c| !c.finished.load(Ordering::Acquire))
            .map(|c| c.run_id.clone())
    }

    /// 服务退出时关闭全部桥接进程与临时 MCP 配置，等待完成（带超时），再强杀残留进程。
    /// Close every bridge process on service exit, bounded by `timeout`, then force-kill leftovers.
    pub async fn shutdown(&self, timeout: Duration) -> usize {
        let deadline = tokio::time::Instant::now() + timeout;
        let (mut closing, entries) = {
            // Snapshot both sets under the same lock as close_session.
            let mut closing = self.closing.lock().expect("closing sessions");
            let sids: Vec<_> = self.sessions.lock().expect("sessions").keys().cloned().collect();
            for sid in &sids {
                self.signal_session_cancel(sid);
            }
            let mut map = self.sessions.lock().expect("sessions");
            let entries: Vec<_> = sids.iter().filter_map(|sid| map.remove(sid)).collect();
            (std::mem::take(&mut *closing), entries)
        };
        let count = entries.len();
        let rpc_timeout = self.config.shutdown_timeout;
        let mut clients = Vec::new();
        let graceful = async {
            for entry in &entries {
                let mut g = entry.state.lock().await;
                if let Some(p) = g.process.take() {
                    clients.push(p);
                }
                g.cleanup_process_and_files().await;
            }
            for client in &clients {
                let _ = client.call_rpc("shutdown", json!({ "reason": "service_shutdown" }), rpc_timeout).await;
            }
        };
        let _ = tokio::time::timeout_at(deadline, graceful).await;
        // Killed in either case, and awaited: the service exits right after this.
        for client in &clients {
            client.kill().await;
        }
        // A prior close_session may have removed a still-running child from sessions.
        if tokio::time::timeout_at(deadline, async { while closing.join_next().await.is_some() {} }).await.is_err() {
            // A cancelled turn can still own its closed session entry. Force-reap
            // its child even if aborting the close task does not drop that entry.
            let clients: Vec<_> = self
                .active_turns
                .lock()
                .expect("active_turns")
                .values()
                .filter_map(|turn| turn.process.clone())
                .collect();
            for client in clients {
                client.kill().await;
            }
            closing.shutdown().await;
        }
        // Dropped turns and sessions, and the tasks aborted above, leave their kills to other threads.
        self.kills.finished().await;
        count
    }

    /// 关闭并清理会话进程与临时 MCP 配置 / Close session process and clean up temp files.
    pub fn close_session(&self, session_id: &str) {
        let mut closing = self.closing.lock().expect("closing sessions");
        while closing.try_join_next().is_some() {}
        self.signal_session_cancel(session_id);
        let removed = self.sessions.lock().expect("sessions").remove(session_id);
        if let Some(entry) = removed {
            let shutdown_timeout = self.config.shutdown_timeout;
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                // Dropping the sender (completion or abort) wakes a waiting respawn.
                let (closed_tx, closed_rx) = tokio::sync::watch::channel(());
                {
                    let mut pending = self.closing_by_session.lock().expect("closing by session");
                    pending.retain(|_, rxs| {
                        rxs.retain(|rx| rx.has_changed().is_ok());
                        !rxs.is_empty()
                    });
                    pending.entry(session_id.to_owned()).or_default().push(closed_rx);
                }
                closing.spawn_on(
                    async move {
                        let _closed = closed_tx;
                        let mut g = entry.state.lock().await;
                        if let Some(proc_client) = g.process.as_ref() {
                            let _ = proc_client
                                .call_rpc("shutdown", json!({ "reason": "session_closed" }), shutdown_timeout)
                                .await;
                        }
                        g.cleanup_process_and_files().await;
                    },
                    &rt,
                );
            } else if let Some(cleanup) = entry.state.try_lock().ok().and_then(|mut g| g.take_cleanup()) {
                cleanup();
            }
        }
    }

    /// 启动单个 Claude 回合（自动管理进程初始化、自检退化告警、MCP 透传、闪回、Idle 尾部剥离）。
    pub fn run_turn(
        &self,
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        model_id: impl Into<String>,
        workspace_root: impl Into<String>,
        system_layers: Vec<String>,
        user_prompt: impl Into<String>,
        mcp_env: Option<ClaudeMcpSessionEnv>,
        thinking: ThinkingLevel,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<BackendStream, ProviderError>> {
        let mut opts = ClaudeTurnOptions::with_thinking(thinking);
        opts.mcp_env = mcp_env;
        self.run_turn_with_options(
            session_id,
            run_id,
            model_id,
            workspace_root,
            system_layers,
            user_prompt,
            opts,
            cancel,
        )
    }

    pub fn run_turn_with_options(
        &self,
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        model_id: impl Into<String>,
        workspace_root: impl Into<String>,
        system_layers: Vec<String>,
        user_prompt: impl Into<String>,
        options: ClaudeTurnOptions,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<BackendStream, ProviderError>> {
        self.run_or_attach_batch(
            session_id.into(),
            run_id.into(),
            model_id.into(),
            workspace_root.into(),
            system_layers,
            user_prompt.into(),
            options,
            cancel,
            None,
        )
    }

    /// Reuses the running iterator and its parser. No initialize, rewind or send_turn RPC.
    pub fn attach_running_batch(
        &self,
        batch: ClaudeRunningBatch,
        prepared: PreparedClaudeBatch,
        mcp_env: ClaudeMcpSessionEnv,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<BackendStream, ProviderError>> {
        let mut options = ClaudeTurnOptions::with_thinking(batch.thinking);
        options.capture_cache_baseline = batch.capture_cache_baseline;
        options.enable_thinking_tail_strip = Some(batch.strip_for_turn);
        options.mcp_env = Some(mcp_env);
        self.run_or_attach_batch(
            batch.session_id.clone(),
            batch.run_id.clone(),
            batch.model_id.clone(),
            batch.workspace_root.clone(),
            batch.system_layers.clone(),
            String::new(),
            options,
            cancel,
            Some((batch, prepared)),
        )
    }

    fn run_or_attach_batch(
        &self,
        session_id: String,
        run_id: String,
        model_id: String,
        workspace_root: String,
        system_layers: Vec<String>,
        user_prompt: String,
        options: ClaudeTurnOptions,
        cancel: CancellationToken,
        attach: Option<(ClaudeRunningBatch, PreparedClaudeBatch)>,
    ) -> BoxFuture<Result<BackendStream, ProviderError>> {
        let sessions = Arc::clone(&self.sessions);
        let strip_for_turn = options.enable_thinking_tail_strip.unwrap_or(true);

        let config = self.config.clone();
        let runner = Arc::clone(&self.runner);
        let active_turns = Arc::clone(&self.active_turns);
        let session_entry = self.ensure_session_entry(&session_id, &model_id, &workspace_root, &system_layers);
        let selected = Arc::clone(&self.channel);
        let channel = attach.as_ref().map(|(b, _)| b.channel).unwrap_or_else(|| self.channel());
        let env_vars = self.build_spawn_env(channel);
        let rewind_config_dir = self.rewind_config_dir().map(Path::to_path_buf);
        let startup_selfcheck_arc = Arc::clone(&self.startup_selfcheck);
        let capabilities_arc = Arc::clone(&self.capabilities);
        let quota = Arc::clone(self.channel_quota(channel));
        let closing_by_session = Arc::clone(&self.closing_by_session);
        let kills = self.kills.clone();

        Box::pin(async move {
            let publish_check = |report: &ClaudeSelfCheckReport| {
                if *selected.lock().expect("Claude channel") == channel {
                    *capabilities_arc.lock().expect("capabilities") = report.capabilities.clone();
                    *startup_selfcheck_arc.lock().expect("startup_selfcheck") = Some(report.clone());
                }
            };
            let start_gate = session_entry.state.lock().await.start_gate.clone();
            let _start_guard = start_gate.lock().await;
            let turn_tool_cancel = attach.as_ref().map(|(_, p)| p.tool_cancel.clone()).unwrap_or_default();
            let turn_tool_guard = turn_tool_cancel.clone().drop_guard();

            let (
                client,
                channel_owner,
                mut frame_rx,
                initial_parser,
                mut starting_turn,
                startup_warnings,
                ws_root_for_strip,
            ) = if let Some((batch, prepared)) = attach {
                if let Some(cb) = options.mcp_env.as_ref().and_then(|mcp| mcp.on_turn_tool_cancel.as_ref()) {
                    cb(turn_tool_cancel.clone());
                }
                // Install the receiver before the pump reads even the first suffix byte.
                let spawned = prepared.transport;
                let (tx, rx) = mpsc::unbounded_channel();
                let owner = batch.next_rpc;
                let client = BridgeProcessClient::start_with_channel(
                    spawned,
                    quota.clone(),
                    kills,
                    Some((owner, tx)),
                    owner + 1,
                );
                let mut guard = session_entry.state.lock().await;
                guard.thinking = batch.thinking;
                guard.process_channel = batch.channel;
                guard.process_selfcheck = Some(batch.selfcheck.clone());
                publish_check(&batch.selfcheck);
                guard.last_assistant_uuid = batch.last_assistant_uuid;
                guard.safe_rewind_anchors = batch.safe_rewind_anchors;
                guard.last_safe_rewind_anchor = batch.last_safe_rewind_anchor;
                guard.claude_session_id = batch.parser.claude_session_id.clone();
                guard.process = Some(client.clone());
                guard.adopted_bridge = Some(AdoptedBridge::default());
                guard.mcp_config_file = batch.mcp_file;
                guard.emitted_startup_warnings = true;
                *session_entry.tail_strip_guard.lock().unwrap() = batch.tail_guard;
                (client, owner, rx, batch.parser, None, Vec::new(), batch.workspace_root)
            } else {
                let prev_turn = { active_turns.lock().expect("active_turns").get(&session_id).cloned() };
                if let Some(prev) = prev_turn {
                    if !prev.finished.load(Ordering::Acquire) {
                        if !prev.cancel_started.swap(true, Ordering::AcqRel) {
                            let _ = prev.cancel_tx.send(());
                        }
                        if tokio::time::timeout(config.shutdown_timeout + Duration::from_secs(2), async {
                            while !prev.finished.load(Ordering::Acquire) {
                                prev.done.notified().await;
                            }
                        })
                        .await
                        .is_err()
                        {
                            // Do not switch channels while the old query can still emit events.
                            prev.tool_cancel.cancel();
                            if let Some(process) = &prev.process {
                                process.kill().await;
                            }
                            let _ = prev.cancel_tx.send(());
                            tokio::time::timeout(
                                config.rpc_timeout + config.shutdown_timeout + Duration::from_secs(2),
                                async {
                                    while !prev.finished.load(Ordering::Acquire) {
                                        prev.done.notified().await;
                                    }
                                },
                            )
                            .await
                            .map_err(|_| ProviderError::Transport {
                                message:
                                    "old Claude turn did not finish cleanup after termination; refusing channel handoff"
                                        .to_owned(),
                                retryable: true,
                            })?;
                        }
                    }
                }

                let mut guard = session_entry.state.lock().await;
                *session_entry.cache_baseline.lock().expect("cache baseline") = None;
                guard.thinking = options.thinking;
                if !model_id.is_empty() {
                    guard.model_id = model_id.clone();
                }
                if !workspace_root.is_empty() {
                    guard.workspace_root = workspace_root.clone();
                }
                if !system_layers.is_empty() {
                    guard.system_layers = system_layers.clone();
                }
                // 重启续接：仅在内存中尚无原生会话时套用持久化读回的 claude_session_id。
                if let Some(restore) = options.restore_session_id.as_deref() {
                    let restore = restore.trim();
                    if options.resume_session_at.is_some()
                        && guard.claude_session_id.as_deref().is_some_and(|id| id != restore)
                    {
                        return Err(ProviderError::Protocol {
                            message: "UNSAFE_REWIND_ANCHOR: the native Claude session changed before rewind".to_owned(),
                        });
                    }
                    if !restore.is_empty() && guard.claude_session_id.is_none() {
                        guard.claude_session_id = Some(restore.to_owned());
                    }
                }

                if channel == ClaudeChannel::InteractiveCli
                    && (!options.image_content.is_empty()
                        || options.resume_session_at.is_some()
                        || options.use_safe_anchor
                        || guard.pending_rewind.is_some())
                {
                    return Err(ProviderError::CapabilityUnsupported {
                        capability: "Interactive Claude CLI does not support images or rewind; select an SDK channel"
                            .into(),
                    });
                }
                if let Some(native) = guard.claude_session_id.as_deref() {
                    let interactive = channel == ClaudeChannel::InteractiveCli;
                    let known_other_profile = guard.process_selfcheck.is_some()
                        && (guard.process_channel == ClaudeChannel::InteractiveCli) != interactive;
                    let is_interactive_transcript = std::env::var_os("USERPROFILE")
                        .map(PathBuf::from)
                        .and_then(|home| {
                            resolve_claude_transcript_path(
                                native,
                                Path::new(&guard.workspace_root),
                                Some(&home.join(".harness").join("claude-cli")),
                            )
                        })
                        .is_some_and(|p| p.is_file());
                    if known_other_profile || (!interactive && is_interactive_transcript) {
                        return Err(ProviderError::CapabilityUnsupported { capability: "旧会话属于另一 Claude 配置目录；请切回原通道或新建 Harness 会话 / Native conversation belongs to a different Claude profile".into() });
                    }
                }
                let needs_spawn =
                    guard.process_channel != channel || guard.process.as_ref().is_none_or(|p| p.is_closed());
                // The start gate serializes real turns and keepalive. Rewind still
                // needs the adopted bridge's anchor/diagnostic state for this turn.
                let mut refresh_adopted = false;
                if !needs_spawn
                    && guard.pending_rewind.is_none()
                    && options.resume_session_at.is_none()
                    && !options.use_safe_anchor
                {
                    if let (Some(adopted), Some(client), Some(native_id)) =
                        (&guard.adopted_bridge, &guard.process, &guard.claude_session_id)
                    {
                        if client.pending_rpcs.lock().expect("pending RPCs").is_empty() {
                            if let Ok(status) = client.call_rpc("status", json!({}), config.rpc_timeout).await {
                                if status["session_id"].as_str() == Some(native_id) {
                                    refresh_adopted = match status["hot_replace_ready"].as_bool() {
                                        Some(ready) => ready,
                                        None if adopted.legacy_ready(&status) => {
                                            // The deployed bridge closes its detached SDK/quota
                                            // drain within 1.5s of the result. The summary is
                                            // published after the drain was started.
                                            if let Some(at) = status["last_turn_summary"]["at_ms"].as_u64() {
                                                let elapsed = std::time::SystemTime::now()
                                                    .duration_since(std::time::UNIX_EPOCH)
                                                    .unwrap_or_default()
                                                    .as_millis()
                                                    .saturating_sub(u128::from(at));
                                                if elapsed < 1500 {
                                                    tokio::time::sleep(Duration::from_millis((1500 - elapsed) as u64))
                                                        .await;
                                                }
                                                true
                                            } else {
                                                false
                                            }
                                        }
                                        None => false,
                                    };
                                }
                            }
                            refresh_adopted &= client.pending_rpcs.lock().expect("pending RPCs").is_empty();
                        }
                    }
                }
                let needs_spawn =
                    needs_spawn || refresh_adopted || guard.process.as_ref().is_some_and(|client| client.is_closed());
                if needs_spawn {
                    let anchors = refresh_adopted.then(|| {
                        (std::mem::take(&mut guard.safe_rewind_anchors), guard.last_safe_rewind_anchor.take())
                    });
                    guard.cleanup_process_and_files().await;
                    if let Some((observed, last)) = anchors {
                        guard.safe_rewind_anchors = observed;
                        guard.last_safe_rewind_anchor = last;
                    }
                }

                let mcp_bundle =
                    build_mcp_bundle(&session_id, &config, options.mcp_env.as_ref(), &mut guard.mcp_config_file)?;

                if needs_spawn {
                    let cwd_path = PathBuf::from(&guard.workspace_root);
                    let script = config.bridge_script.as_deref().ok_or_else(|| {
                        let msg = "claude-bridge script (bridge/claude/main.mjs) not found".to_owned();
                        let degraded = ClaudeSelfCheckReport::degraded(msg.clone());
                        publish_check(&degraded);
                        ProviderError::Protocol { message: msg }
                    })?;

                    let sys_prompt = guard.system_layers.join("\n\n");
                    let norm_model = normalize_claude_model(&guard.model_id);
                    let mut init_params = json!({
                        "cwd": harness_process::path_for_node(&cwd_path).to_string_lossy(),
                        "model": norm_model,
                        "enable_thinking_tail_strip": config.enable_thinking_tail_strip,
                    });
                    if !sys_prompt.trim().is_empty() {
                        init_params["system_prompt"] = json!(sys_prompt);
                    }
                    if let Some(ref cli_exe) = config.cli_executable {
                        init_params["cli_executable"] =
                            json!(harness_process::path_for_node(cli_exe).to_string_lossy());
                    }
                    if let Some(ref csid) = guard.claude_session_id {
                        init_params["session_id"] = json!(csid);
                    }
                    if let Some(ref mb) = mcp_bundle {
                        init_params["mcp_servers"] = mb.mcp_servers.clone();
                        init_params["mcp_config_path"] = json!(mb.mcp_config_path.to_string_lossy());
                    }

                    drop(guard);
                    // A handoff/model switch closes the old conversation in the background;
                    // its keeper bridge must be stopped before the same id is spawned again.
                    let pending =
                        closing_by_session.lock().expect("closing by session").remove(&session_id).unwrap_or_default();
                    for mut closed in pending {
                        let _ =
                            tokio::time::timeout(config.shutdown_timeout + Duration::from_secs(10), closed.changed())
                                .await;
                    }
                    let node_bin = resolve_node_bin(config.node_bin.as_deref());
                    let spawned = match runner.spawn_session(&session_id, &node_bin, script, &cwd_path, &env_vars) {
                        Ok(s) => s,
                        Err(e) => {
                            let degraded = ClaudeSelfCheckReport::degraded(e.to_string());
                            publish_check(&degraded);
                            return Err(e);
                        }
                    };
                    let client = BridgeProcessClient::start(spawned, quota.clone(), kills);
                    let init_res = match client.call_rpc("initialize", init_params, config.init_timeout).await {
                        Ok(res) => res,
                        Err(e) => {
                            client.kill().await;
                            let degraded =
                                ClaudeSelfCheckReport::degraded(format!("claude-bridge initialize failed: {e}"));
                            publish_check(&degraded);
                            return Err(e);
                        }
                    };

                    let report = parse_selfcheck_from_init_result(&init_res, config.enable_thinking_tail_strip);
                    publish_check(&report);
                    guard = session_entry.state.lock().await;
                    if cancel.is_cancelled()
                        || !sessions
                            .lock()
                            .expect("sessions")
                            .get(&session_id)
                            .is_some_and(|current| Arc::ptr_eq(current, &session_entry))
                    {
                        client.kill().await;
                        return Err(ProviderError::Cancelled);
                    }
                    guard.pending_warnings = report.warnings.clone();
                    guard.emitted_startup_warnings = false;

                    if !report.available {
                        let msg =
                            report.error.clone().unwrap_or_else(|| "Claude bridge transport unavailable".to_owned());
                        client.kill().await;
                        return Err(ProviderError::CapabilityUnsupported {
                            capability: format!("claude_bridge: {msg}"),
                        });
                    }

                    guard.process = Some(client);
                    guard.process_channel = channel;
                    guard.process_selfcheck = Some(report);
                }

                let client = guard.process.clone().ok_or_else(|| ProviderError::Transport {
                    message: "claude-bridge process unavailable".to_owned(),
                    retryable: false,
                })?;

                // Explicit options are a complete reservation and take precedence over the legacy command slot.
                let queued_rewind = guard.pending_rewind.take().filter(|_| options.resume_session_at.is_none());
                if queued_rewind.as_ref().is_some_and(|pending| {
                    guard.claude_session_id.as_deref() != Some(pending.native_session_id.as_str())
                }) {
                    return Err(ProviderError::Protocol {
                        message: "UNSAFE_REWIND_ANCHOR: the native Claude session changed after reservation".to_owned(),
                    });
                }
                let effective_resume_at = options
                    .resume_session_at
                    .clone()
                    .or_else(|| queued_rewind.as_ref().map(|r| r.resume_session_at.clone()));
                let effective_squash =
                    options.system_squash.clone().or_else(|| queued_rewind.and_then(|r| r.system_squash));

                let active_caps = &guard.process_selfcheck.as_ref().expect("live Claude selfcheck").capabilities;
                if (effective_resume_at.is_some() || options.use_safe_anchor) && !active_caps.rewind_available {
                    let reason = guard
                        .process_selfcheck
                        .as_ref()
                        .and_then(|r| r.error.clone())
                        .unwrap_or_else(|| "rewind_available=false (degraded to window-handoff only)".to_owned());
                    return Err(ProviderError::CapabilityUnsupported { capability: format!("rewind_to: {reason}") });
                }

                let effective_prompt = match effective_squash.filter(|s| !s.trim().is_empty()) {
                    Some(sq) => format!("[Rewind-Squash Summary]\n{sq}\n\n{user_prompt}"),
                    None => user_prompt.clone(),
                };

                let norm_model = normalize_claude_model(&guard.model_id);
                let (effort_opt, max_think_opt) = options
                    .effort_levels
                    .as_deref()
                    .and_then(|levels| crate::capabilities::advertised_upper_effort(levels, guard.thinking))
                    .map(bridge_effort_params)
                    .unwrap_or_else(|| thinking_level_to_bridge_params(&norm_model, guard.thinking));
                let mut turn_params = json!({
                    "prompt": effective_prompt,
                    "model": norm_model,
                    "streaming_input": options.streaming_input,
                    "poll_quota": options.poll_quota,
                });
                if runner.supports_hot_attach() {
                    turn_params["turn_id"] = json!(run_id);
                }
                if options.poll_quota {
                    turn_params["quota_run_id"] = json!(run_id);
                }
                let tail_strip_guard = *session_entry.tail_strip_guard.lock().expect("tail_strip_guard");
                if tail_strip_guard.strikes > 0 {
                    turn_params["tail_strip_guard"] = json!(tail_strip_guard);
                }
                if !options.image_content.is_empty() {
                    let mut content = vec![json!({"type":"text","text":effective_prompt})];
                    content.extend(options.image_content.clone());
                    turn_params["prompt"] = json!(content);
                    turn_params["streaming_input"] = json!(true);
                }
                if let Some(ttl) = options.cache_ttl_secs {
                    turn_params["env"] = json!({"CLAUDE_CODE_PROMPT_CACHE_TTL":if ttl==3600{"1h"}else{"5m"}});
                }
                if let Some(handoff) =
                    options.context_handoff.as_ref().filter(|_| channel != ClaudeChannel::InteractiveCli)
                {
                    turn_params["context_handoff"] = handoff.0.clone();
                }
                if let Some(endpoint) = &options.input_boundary_endpoint {
                    turn_params["input_boundary_endpoint"] = json!(endpoint);
                }
                if let Some(endpoint) = &options.team_updates_endpoint {
                    turn_params["team_updates_endpoint"] = json!(endpoint);
                }
                if options.team_resume {
                    turn_params["team_resume"] = json!(true);
                }
                if options.team_root {
                    turn_params["team_root"] = json!(true);
                }
                if let Some(eff) = effort_opt {
                    turn_params["effort"] = json!(eff);
                }
                if let Some(mt) = max_think_opt {
                    turn_params["max_thinking_tokens"] = json!(mt);
                }
                if let Some(ref csid) = guard.claude_session_id {
                    turn_params["session_id"] = json!(csid);
                }
                if let Some(ref anchor) = effective_resume_at {
                    turn_params["resume_session_at"] = json!(anchor);
                } else if options.use_safe_anchor {
                    turn_params["use_safe_anchor"] = json!(true);
                }
                if effective_resume_at.is_some() || options.use_safe_anchor {
                    if let Some(path) = guard.claude_session_id.as_deref().and_then(|id| {
                        resolve_claude_transcript_path(
                            id,
                            Path::new(&guard.workspace_root),
                            rewind_config_dir.as_deref(),
                        )
                    }) {
                        turn_params["transcript_path"] = json!(path);
                    }
                }
                let sys_prompt = guard.system_layers.join("\n\n");
                if !sys_prompt.trim().is_empty() {
                    turn_params["system_prompt"] = json!(sys_prompt);
                }
                if let Some(ref mb) = mcp_bundle {
                    turn_params["mcp_servers"] = mb.mcp_servers.clone();
                    turn_params["mcp_config_path"] = json!(mb.mcp_config_path.to_string_lossy());
                }

                let op_name =
                    if effective_resume_at.is_some() || options.use_safe_anchor { "rewind" } else { "send_turn" };

                if let Some(cb) = options.mcp_env.as_ref().and_then(|mcp| mcp.on_turn_tool_cancel.as_ref()) {
                    cb(turn_tool_cancel.clone());
                }
                let (channel_owner, frame_rx) = client.install_turn_channel()?;
                let starting_turn = StartingClaudeTurn {
                    client: Arc::clone(&client),
                    channel_owner,
                    tool_cancel: turn_tool_cancel.clone(),
                    armed: true,
                };
                drop(guard);
                let ack = client.call_rpc(op_name, turn_params, config.rpc_timeout).await;
                guard = session_entry.state.lock().await;
                if let Err(e) = ack {
                    client.clear_turn_channel(channel_owner);
                    guard.cleanup_process_and_files().await;
                    return Err(e);
                }

                let startup_warnings = if !guard.emitted_startup_warnings {
                    guard.emitted_startup_warnings = true;
                    guard.pending_warnings.clone()
                } else {
                    Vec::new()
                };
                let ws_root_for_strip = guard.workspace_root.clone();
                drop(guard);
                (
                    client,
                    channel_owner,
                    frame_rx,
                    ClaudeStreamParser::new().with_defer_finished(true),
                    Some(starting_turn),
                    startup_warnings,
                    ws_root_for_strip,
                )
            };

            let (ev_tx, ev_rx) = mpsc::unbounded_channel();
            for w in startup_warnings {
                let _ = ev_tx.send(Ok(BackendEvent::Warning { message: format!("[{}] {}", w.code, w.message) }));
            }

            let parked = Arc::new(tokio::sync::watch::channel(None).0);
            let (cancel_tx, mut cancel_rx) = mpsc::unbounded_channel();
            let cancel_started_flag = Arc::new(AtomicBool::new(false));
            let done_notify = Arc::new(Notify::new());
            let finished_flag = Arc::new(AtomicBool::new(false));
            let (settled_tx, settled) = tokio::sync::watch::channel(());
            {
                active_turns.lock().expect("active_turns").insert(
                    session_id.clone(),
                    ActiveClaudeTurnControl {
                        parked: parked.clone(),
                        run_id: run_id.clone(),
                        cancel_tx,
                        cancel_started: Arc::clone(&cancel_started_flag),
                        done: Arc::clone(&done_notify),
                        finished: Arc::clone(&finished_flag),
                        settled,
                        process: Some(Arc::clone(&client)),
                        tool_cancel: turn_tool_cancel.clone(),
                    },
                );
            }

            let session_entry_bg = Arc::clone(&session_entry);
            let capabilities_bg = Arc::clone(&capabilities_arc);
            let active_turns_bg = Arc::clone(&active_turns);
            let session_id_bg = session_id.clone();
            let activity = options.mcp_env.as_ref().map(|mcp| mcp.tool_activity.clone()).unwrap_or_default();

            tokio::spawn(async move {
                let _turn_tool_guard = turn_tool_guard;
                let _settled = settled_tx;
                let mut reached_idle = false;
                let mut terminal_fault = false;
                let mut parser = initial_parser;
                let mut was_cancelled = false;
                let mut cancel_count = 0usize;
                let mut terminal_announced = false;
                let mut cache_baseline_available = false;
                let mut turn_deadline = tokio::time::Instant::now() + config.turn_timeout;

                loop {
                    let frame = tokio::select! {
                        biased;
                        _ = cancel.cancelled(), if !was_cancelled => {
                            was_cancelled = true;
                            cancel_started_flag.store(true, Ordering::Release);
                            cancel_count += 1;
                            turn_deadline = turn_deadline.min(tokio::time::Instant::now() + config.shutdown_timeout + Duration::from_secs(2));
                            client.interrupt("cancellation_token", config.rpc_timeout);
                            continue;
                        }
                        Some(_) = cancel_rx.recv() => {
                            was_cancelled = true;
                            cancel_started_flag.store(true, Ordering::Release);
                            cancel_count += 1;
                            if cancel_count >= 2 {
                                turn_tool_cancel.cancel();
                                client.kill().await;
                                let _ = ev_tx.send(Err(ProviderError::Cancelled));
                                break;
                            } else {
                                turn_deadline = turn_deadline.min(tokio::time::Instant::now() + config.shutdown_timeout + Duration::from_secs(2));
                                client.interrupt("signal_cancel", config.rpc_timeout);
                                continue;
                            }
                        }
                        _ = async {
                            if was_cancelled || terminal_fault {
                                tokio::time::sleep_until(turn_deadline).await;
                            } else {
                                activity.idle_until(turn_deadline, config.turn_timeout).await;
                            }
                        } => {
                            turn_tool_cancel.cancel();
                            client.kill().await;
                            let error = if was_cancelled {
                                ProviderError::Cancelled
                            } else {
                                ProviderError::Transport {
                                    message: if terminal_fault {
                                        "claude-bridge entered terminal fault state without a fatal error diagnostic".to_owned()
                                    } else {
                                        format!("claude-bridge turn timed out after {:?}", config.turn_timeout)
                                    },
                                    retryable: true,
                                }
                            };
                            let _ = ev_tx.send(Err(error));
                            break;
                        }
                        maybe_frame = frame_rx.recv() => match maybe_frame {
                            Some(f) => {
                                // 超时按空闲计：桥还在出帧（模型在跑多步工具）就顺延，避免长任务在第 10 分钟被硬杀。
                                // Idle-based turn timeout: any bridge frame extends the deadline unless cancelling or faulted.
                                if !was_cancelled && !terminal_fault {
                                    turn_deadline = tokio::time::Instant::now() + config.turn_timeout;
                                }
                                f
                            }
                            None => BridgeOutputFrame::StdoutClosed(None),
                        }
                    };

                    match frame {
                        BridgeOutputFrame::StdoutClosed(detail) => {
                            if was_cancelled {
                                let _ = ev_tx.send(Err(ProviderError::Cancelled));
                            } else {
                                for ev in parser.finish_on_eof(detail.as_deref()) {
                                    let _ = ev_tx.send(ev);
                                }
                            }
                            break;
                        }
                        BridgeOutputFrame::Event(val) => {
                            let ev_name = val.get("event").and_then(Value::as_str).unwrap_or("");
                            if ev_name == "hot_parked" {
                                parked.send_replace(val["data"]["deploy_id"].as_u64());
                                continue;
                            }
                            if ev_name == "hot_fence" {
                                let Some(deploy_id) = val["data"]["deploy_id"].as_u64() else { continue };
                                // No half terminal, pending RPC, or rewind may cross the cut.
                                let guard = session_entry_bg.state.lock().await;
                                if *parked.borrow() == Some(deploy_id)
                                    && !was_cancelled
                                    && !terminal_fault
                                    && !parser.has_finished()
                                    && !terminal_announced
                                    && parser.pending_finished.is_none()
                                    && parser.claude_session_id.is_some()
                                    && guard.pending_rewind.is_none()
                                    && client.pending_rpcs.lock().unwrap().is_empty()
                                {
                                    let batch = ClaudeRunningBatch {
                                        session_id: session_id_bg.clone(),
                                        run_id: run_id.clone(),
                                        channel,
                                        model_id: guard.model_id.clone(),
                                        workspace_root: guard.workspace_root.clone(),
                                        thinking: guard.thinking,
                                        system_layers: guard.system_layers.clone(),
                                        safe_rewind_anchors: guard.safe_rewind_anchors.clone(),
                                        last_safe_rewind_anchor: guard.last_safe_rewind_anchor.clone(),
                                        last_assistant_uuid: guard.last_assistant_uuid.clone(),
                                        selfcheck: guard.process_selfcheck.clone().expect("initialized active bridge"),
                                        mcp_file: guard.mcp_config_file.clone(),
                                        parser: parser.clone(),
                                        tail_guard: *session_entry_bg.tail_strip_guard.lock().unwrap(),
                                        next_rpc: client.req_seq.load(Ordering::Relaxed),
                                        capture_cache_baseline: options.capture_cache_baseline,
                                        strip_for_turn,
                                    };
                                    let _ = ev_tx.send(Ok(BackendEvent::Model(ModelEvent::NativeItemCaptured {
                                        item: NativeItem {
                                            backend: "claude-bridge".into(),
                                            kind: "keeper_fence".into(),
                                            payload: json!({"deploy_id":deploy_id,"provider":batch}),
                                        },
                                    })));
                                }
                                continue;
                            }
                            let is_idle_transition = ev_name == "state_changed"
                                && val.get("data").and_then(|d| d.get("to")).and_then(Value::as_str) == Some("Idle");
                            let is_terminal_fault_transition = ev_name == "state_changed"
                                && matches!(
                                    val.get("data").and_then(|d| d.get("to")).and_then(Value::as_str),
                                    Some("Failed" | "Uncertain" | "Closed")
                                );

                            if ev_name == "turn_completed" {
                                terminal_announced = true;
                                cache_baseline_available =
                                    val["data"]["cache_baseline_available"].as_bool() == Some(true);
                            }
                            let parsed = parser.feed_value(&val);
                            if let Some(guard) = parser.tail_strip_guard {
                                *session_entry_bg.tail_strip_guard.lock().expect("tail_strip_guard") = guard;
                            }
                            {
                                let mut g = session_entry_bg.state.lock().await;
                                if let Some(adopted) = g.adopted_bridge.as_mut() {
                                    adopted.observe(&val);
                                }
                                if ev_name == "window_handoff" {
                                    g.last_assistant_uuid = None;
                                    g.last_safe_rewind_anchor = None;
                                    g.safe_rewind_anchors.clear();
                                }
                                if let Some(csid) = parser.claude_session_id() {
                                    g.claude_session_id = Some(csid.to_owned());
                                }
                                if let Some(luuid) = parser.last_assistant_uuid() {
                                    g.last_assistant_uuid = Some(luuid.to_owned());
                                }
                                if let Some(anchor) = parser.safe_rewind_anchor() {
                                    g.last_safe_rewind_anchor = Some(anchor.to_owned());
                                }
                                for anchor in parser.observed_safe_anchors() {
                                    if !g.safe_rewind_anchors.contains(anchor) {
                                        g.safe_rewind_anchors.push(anchor.clone());
                                    }
                                }
                            }

                            let mut saw_fatal_err = false;
                            for item in parsed {
                                if item.is_err() {
                                    saw_fatal_err = true;
                                }
                                let _ = ev_tx.send(item);
                            }

                            if saw_fatal_err {
                                if was_cancelled {
                                    let _ = ev_tx.send(Err(ProviderError::Cancelled));
                                }
                                break;
                            }

                            if is_idle_transition && !terminal_fault {
                                reached_idle = true;
                                let live_caps = capabilities_bg.lock().expect("capabilities").clone();
                                // Do not create another process-local strip/cache
                                // comparison on a bridge waiting to be retired.
                                let (adopted, anchors) = {
                                    let state = session_entry_bg.state.lock().await;
                                    (
                                        state.adopted_bridge.is_some(),
                                        runner.supports_hot_attach().then(|| state.safe_rewind_anchors.clone()),
                                    )
                                };
                                let can_strip = !adopted
                                    && channel != ClaudeChannel::InteractiveCli
                                    && config.enable_thinking_tail_strip
                                    && strip_for_turn
                                    && config.auto_strip_tail_on_idle
                                    && !matches!(&parser.pending_finished, Some(ModelEvent::Finished { native_finish_reason: Some(reason), .. }) if reason == "harness_batch_boundary_end")
                                    && session_entry_bg.apply_capabilities(live_caps).can_tail_strip_thinking;
                                if can_strip && !was_cancelled {
                                    if let Some(csid) = parser.claude_session_id() {
                                        if let Some(tpath) = resolve_claude_transcript_path(
                                            csid,
                                            Path::new(&ws_root_for_strip),
                                            rewind_config_dir.as_deref(),
                                        ) {
                                            if tpath.is_file() {
                                                let mut strip_params = json!({
                                                    "transcript_path": tpath.to_string_lossy(),
                                                    "dry_run": false,
                                                    "drain_timeout_ms": 2500,
                                                });
                                                if let Some(anchors) = &anchors {
                                                    strip_params["protected_uuids"] = json!(anchors);
                                                }
                                                match client
                                                    .call_rpc("strip_tail", strip_params, config.rpc_timeout)
                                                    .await
                                                {
                                                    Ok(res) => {
                                                        if res.get("changed").and_then(Value::as_bool) == Some(false)
                                                            && res.get("reason").and_then(Value::as_str)
                                                                == Some("quota_query_draining")
                                                        {
                                                            let _ = ev_tx.send(Ok(BackendEvent::Warning {
                                                                message: "[TAIL_STRIP_SKIPPED] quota_query_draining"
                                                                    .to_owned(),
                                                            }));
                                                        }
                                                    }
                                                    Err(err) => {
                                                        let _ = ev_tx.send(Ok(BackendEvent::Warning {
                                                            message: format!("[TAIL_STRIP_SKIPPED] {err}"),
                                                        }));
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }

                                // Node queues strip diagnostics before its RPC response. Deliver them before Finished.
                                while let Ok(frame) = frame_rx.try_recv() {
                                    if let BridgeOutputFrame::Event(value) = frame {
                                        for item in parser.feed_value(&value) {
                                            let _ = ev_tx.send(item);
                                        }
                                    }
                                }
                                if !was_cancelled && cache_baseline_available && options.capture_cache_baseline {
                                    if let Some(id) = parser.claude_session_id() {
                                        if let Some(path) = resolve_claude_transcript_path(
                                            id,
                                            Path::new(&ws_root_for_strip),
                                            rewind_config_dir.as_deref(),
                                        ) {
                                            match client
                                                .call_rpc(
                                                    "cache_baseline",
                                                    json!({"transcript_path":path}),
                                                    config.rpc_timeout,
                                                )
                                                .await
                                            {
                                                Ok(value) => {
                                                    if let Ok(recipe) = serde_json::from_value(value) {
                                                        *session_entry_bg
                                                            .cache_baseline
                                                            .lock()
                                                            .expect("cache baseline") = Some(ClaudeCacheBaseline {
                                                            native_id: id.to_owned(),
                                                            channel,
                                                            recipe,
                                                        });
                                                    }
                                                }
                                                // 失败时保活不会跨重启，必须留下线索。/ Without this the baseline is silently never persisted.
                                                Err(error) => eprintln!("claude cache baseline {id}: {error}"),
                                            }
                                        }
                                    }
                                }
                                if was_cancelled {
                                    let _ = ev_tx.send(Err(ProviderError::Cancelled));
                                } else if let Some(fin_item) = parser.flush_on_idle() {
                                    reached_idle = fin_item.is_ok();
                                    let _ = ev_tx.send(fin_item);
                                } else if !parser.has_finished() {
                                    reached_idle = false;
                                    // Idle without result/turn_completed must fail explicitly, never end as a silent empty turn.
                                    let _ = ev_tx.send(Err(ProviderError::Transport {
                                        message: "claude-bridge reached Idle without a result/turn_completed (refusing silent truncation)".to_owned(),
                                        retryable: true,
                                    }));
                                }
                                break;
                            }

                            if is_terminal_fault_transition {
                                // Fatal error follows state_changed. Consume it, but invalidate immediately.
                                terminal_fault = true;
                                client.closed.store(true, Ordering::Release);
                                turn_deadline = turn_deadline.min(tokio::time::Instant::now() + config.rpc_timeout);
                            }
                        }
                    }
                }

                turn_tool_cancel.cancel();
                if !reached_idle || client.is_closed() {
                    client.kill().await;
                    let mut g = session_entry_bg.state.lock().await;
                    if g.process.as_ref().is_some_and(|p| Arc::ptr_eq(p, &client)) {
                        g.cleanup_process_and_files().await;
                    }
                }
                client.clear_turn_channel(channel_owner);
                {
                    let mut turns = active_turns_bg.lock().expect("active_turns");
                    if turns.get(&session_id_bg).is_some_and(|c| c.run_id == run_id) {
                        turns.remove(&session_id_bg);
                    }
                }
                finished_flag.store(true, Ordering::Release);
                done_notify.notify_one();
            });

            // No await between spawn and disarm: ownership transfers atomically with
            // respect to cancellation of this future by an outer tokio::select!.
            if let Some(ref mut start) = starting_turn {
                start.armed = false;
            }
            Ok(Box::pin(ChannelBackendStream { rx: ev_rx }) as BackendStream)
        })
    }
}

impl SessionBackendFactory for ClaudeBridge {
    fn open(&self, spec: OpenSession) -> BoxFuture<Result<OpenedBackend, ProviderError>> {
        let sid = spec.session_id.as_str().to_owned();
        let entry = self.ensure_session_entry(&sid, &spec.model_id, &spec.workspace_root, &spec.system_layers);
        let selfcheck_fut = self.startup_self_check();
        let resume_ref = spec.resume_checkpoint_ref.clone();
        let thinking = spec.thinking;
        Box::pin(async move {
            let report = selfcheck_fut.await;
            {
                let mut g = entry.state.lock().await;
                g.thinking = thinking;
                if let Some(ref cp) = resume_ref {
                    g.claude_session_id = Some(cp.clone());
                }
                g.pending_warnings = report.warnings.clone();
            }
            if !report.available {
                return Err(ProviderError::CapabilityUnsupported {
                    capability: format!("claude_bridge: {}", report.error.as_deref().unwrap_or("unavailable")),
                });
            }
            Ok(OpenedBackend {
                session_id: spec.session_id,
                provider_id: spec.provider_id,
                capabilities: entry.apply_capabilities(report.capabilities),
                backend_session_ref: resume_ref,
            })
        })
    }
}

impl BackendControl for ClaudeBridge {
    fn command(&self, cmd: BackendCommand) -> BoxFuture<Result<BackendAck, ProviderError>> {
        match cmd {
            BackendCommand::CancelStep { run_id, .. } => {
                let matched = {
                    let turns = self.active_turns.lock().expect("active_turns");
                    turns
                        .iter()
                        .find(|(_, c)| c.run_id == run_id.as_str())
                        .map(|(sid, c)| (sid.clone(), c.cancel_tx.clone()))
                };
                if let Some((sid, tx)) = matched {
                    let _ = tx.send(());
                    Box::pin(async move {
                        Ok(BackendAck {
                            accepted: true,
                            ack_ref: Some(sid),
                            detail: Some("cancel signaled".to_owned()),
                        })
                    })
                } else {
                    Box::pin(async move {
                        Ok(BackendAck {
                            accepted: false,
                            ack_ref: None,
                            detail: Some("no active turn for run_id".to_owned()),
                        })
                    })
                }
            }
            BackendCommand::Steer { run_id, text } => {
                let matched_sid = {
                    let turns = self.active_turns.lock().expect("active_turns");
                    turns.iter().find(|(_, c)| c.run_id == run_id.as_str()).map(|(sid, _)| sid.clone())
                };
                if let Some(sid) = matched_sid {
                    let steer_fut = self.signal_session_steer(&sid, text);
                    Box::pin(async move {
                        let ok = steer_fut.await?;
                        Ok(BackendAck {
                            accepted: ok,
                            ack_ref: Some(sid),
                            detail: Some(if ok { "steered" } else { "steer ignored" }.to_owned()),
                        })
                    })
                } else {
                    Box::pin(async move {
                        Ok(BackendAck {
                            accepted: false,
                            ack_ref: None,
                            detail: Some("no active turn to steer".to_owned()),
                        })
                    })
                }
            }
            BackendCommand::RewindTo { checkpoint_id: _, backend_checkpoint_ref, system_squash } => {
                let caps = self.capabilities();
                if !caps.rewind_available {
                    let reason = self
                        .cached_self_check()
                        .and_then(|r| r.error)
                        .unwrap_or_else(|| "rewind_available=false (degraded to window-handoff only)".to_owned());
                    return Box::pin(async move {
                        Err(ProviderError::CapabilityUnsupported { capability: format!("rewind_to: {reason}") })
                    });
                }

                // BackendControl has no caller session or checkpoint->session mapping. Never guess.
                let Some(anchor) = backend_checkpoint_ref.as_deref() else {
                    return Box::pin(async move {
                        Err(ProviderError::Protocol {
                        message: "AMBIGUOUS_REWIND_TARGET: checkpoint_id cannot identify a Claude session; provide backend_checkpoint_ref or call prepare_rewind(session_id, ...)".to_owned(),
                    })
                    });
                };
                let candidates: Option<Vec<String>> = self
                    .sessions
                    .lock()
                    .expect("sessions")
                    .iter()
                    .map(|(sid, entry)| {
                        entry
                            .state
                            .try_lock()
                            .ok()
                            .map(|g| g.safe_rewind_anchors.iter().any(|a| a == anchor).then(|| sid.clone()))
                    })
                    .collect::<Option<Vec<_>>>()
                    .map(|items| items.into_iter().flatten().collect());
                let sid = match candidates.as_deref() {
                    Some([sid]) => sid.clone(),
                    _ => {
                        return Box::pin(async move {
                            Err(ProviderError::Protocol {
                        message: "AMBIGUOUS_REWIND_TARGET: cannot uniquely identify an idle Claude session for anchor".to_owned(),
                    })
                        })
                    }
                };
                let res = self.prepare_rewind(&sid, Some(anchor), &system_squash);
                Box::pin(async move {
                    let uuid = res?;
                    Ok(BackendAck {
                        accepted: true,
                        ack_ref: Some(uuid),
                        detail: Some(format!("scheduled resumeSessionAt for session {sid}")),
                    })
                })
            }
            BackendCommand::UpdateThinking { thinking } => {
                let entries: Vec<_> = self.sessions.lock().expect("sessions").values().cloned().collect();
                for entry in entries {
                    if let Ok(mut g) = entry.state.try_lock() {
                        g.thinking = thinking;
                    }
                }
                Box::pin(async move { Ok(BackendAck { accepted: true, ack_ref: None, detail: None }) })
            }
            BackendCommand::Shutdown => {
                let sids: Vec<String> = self.sessions.lock().expect("sessions").keys().cloned().collect();
                for sid in &sids {
                    self.close_session(sid);
                }
                Box::pin(async move {
                    Ok(BackendAck {
                        accepted: true,
                        ack_ref: None,
                        detail: Some(format!("closed {} session(s)", sids.len())),
                    })
                })
            }
        }
    }
}
